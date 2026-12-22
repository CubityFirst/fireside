//! Voice messages around a voice call: in its chat, and what they do to the call's microphone.

use fireside_core::ServerEvent;
use fireside_proto::{AttachmentLimits, ChannelId, ChannelKind, ClientMsg};
use rune::Tx;

use super::*;
use crate::reads::tests::{apply, reconnect_on};

const LOUNGE: ChannelId = 3;
const PARTY: ChannelId = 4;
const IN_LOUNGE: Spot = Spot::Channel(1, LOUNGE);

/// In Lounge's call with its chat beside it, or with #general on screen.
fn call(beside: bool) -> (State, Told) {
    let (mut s, mut rx) = chat(true);
    s.servers[0].protocol = fireside_proto::PROTOCOL_VERSION;
    if beside {
        s.open_call();
        s.toggle_call_chat();
        assert!(s.call_chat_open());
    }
    told(&mut rx);
    (s, rx)
}

fn moved(s: &mut State, channel: Option<ChannelId>) {
    let mut me = s.servers[0].me().expect("you").clone();
    me.voice_channel = channel;
    apply(s, ServerMsg::UserUpdated(me));
}

fn without(s: &mut State, channel: ChannelId) {
    let channels = s.servers[0].channels.iter().filter(|c| c.id != channel).cloned().collect();
    apply(s, ServerMsg::ChannelsUpdated(channels));
}

fn attachments(s: &mut State, limits: Option<AttachmentLimits>) {
    let info = s.servers[0].info.clone().unwrap();
    apply(s, ServerMsg::ServerUpdated(fireside_proto::ServerInfo { attachments: limits, ..info }));
}

/// Nothing gave the microphone back to the call.
fn still_held(s: &State, told: &[String]) -> bool {
    s.voice_messages.mutes() && !told.iter().any(|t| t == "unmute" || t == "release")
}

#[test]
fn a_voice_channels_chat_takes_them_like_any_other() {
    for beside in [true, false] {
        let (mut s, mut rx) = call(beside);
        if !beside {
            // From its row, without its call on screen.
            s.select_text_channel(LOUNGE);
        }
        assert_eq!((s.call_visible(), s.visible_spot()), (beside, Some(IN_LOUNGE)));
        let mut rt = app(s);
        rt.click("voice/record");
        assert_eq!(told(&mut rx), ["record", "mute"], "in the chat of the very call you're in");
        hear(&mut rt.state, 2_000, false);
        assert!(!rt.state.voice_left());
        draw(&mut rt, 0.1);
        rt.click("voice/stop");
        let run = rt.state.voice_messages.run;
        recorded(&mut rt.state, run, 2_000);
        draw(&mut rt, 0.2);
        told(&mut rx);
        rt.click("voice/listen");
        assert_eq!(told(&mut rx), ["mute", "hold", "play 0"]);
        draw(&mut rt, 0.3);
        rt.click("voice/send");
        assert_eq!(told(&mut rx), ["stop", "unmute", "release", "post"]);
        assert_eq!(rt.state.attach.outgoing[0].spot, IN_LOUNGE);
        fetch(&mut rt.state, &source(1, 9_000), Ok(made_up_file(2_000)));
        assert_eq!(told(&mut rx), ["fetch", "play 0"]);
        assert!(!rt.state.voice_left() && rt.state.voice_messages.playing.is_some());
    }
}

#[test]
fn leaving_the_chat_beside_a_call_ends_it_there() {
    let leave: [fn(&mut State); 7] = [
        |s| s.toggle_call_chat(),
        |s| s.back_from_call(),
        |s| s.select_text_channel(1),
        |s| s.select_text_channel(PARTY),
        |s| s.video.theater = true,
        |s| s.toggle_search(&mut Tx::default()),
        |s| s.open_user_settings(crate::state::UserTab::Voice),
    ];
    for (i, leave) in leave.into_iter().enumerate() {
        let (mut s, mut rx) = call(true);
        s.record_voice();
        hear(&mut s, 2_000, false);
        let run = s.voice_messages.run;
        told(&mut rx);
        leave(&mut s);
        assert!(s.voice_left(), "way {i}");
        assert_eq!(told(&mut rx), ["unmute", "finish", "release"], "way {i}: you left it yourself");
        recorded(&mut s, run, 2_000);
        assert!(s.voice_messages.kept(&IN_LOUNGE).is_some() && s.visible_spot() != Some(IN_LOUNGE), "way {i}");
    }
}

/// A stream over the chat of the channel you're in, from the chat on its own.
#[test]
fn the_call_opening_over_a_chat_leaves_it_unless_it_comes_along() {
    for channel in [1, LOUNGE] {
        let (mut s, _rx) = call(false);
        s.select_text_channel(channel);
        s.record_voice();
        s.open_call();
        assert_eq!(s.voice_left(), channel != LOUNGE, "{channel}");
    }
}

/// You didn't ask for it to end, so you may go on talking to it.
#[test]
fn however_it_ends_unasked_the_call_waits_for_you() {
    type End = fn(&mut State);
    let ends: [(&str, End); 6] = [
        ("permission", deny),
        ("no files", |s| attachments(s, None)),
        ("microphone gone", |s| s.apply(Event::MicError("microphone stopped: unplugged".into()))),
        ("full", |s| recorded(s, s.voice_messages.run, 2_000)),
        ("reconnected without permission", |s| {
            let mut roles = crate::demo_roles();
            roles[0].permissions = Permissions::DEFAULT_EVERYONE.difference(Permissions::ATTACH_FILES);
            let mut me = s.servers[0].me().unwrap().clone();
            me.roles = vec![crate::MEMBER];
            apply(s, ServerMsg::UserUpdated(me));
            s.servers[0].roles = roles;
            reconnect_on(s, fireside_proto::PROTOCOL_VERSION);
        }),
        ("reconnected to an older server", |s| reconnect_on(s, fireside_proto::attachment::SINCE - 1)),
    ];
    for (why, end) in ends {
        for started in [true, false] {
            let (mut s, mut rx) = call(false);
            s.record_voice();
            if started {
                hear(&mut s, 2_000, false);
            }
            let run = s.voice_messages.run;
            told(&mut rx);
            end(&mut s);
            s.voice_left();
            assert!(s.voice_messages.recording.is_none(), "{why} {started}");
            recorded(&mut s, run, if started { 2_000 } else { 0 });
            s.voice_left();
            let words = told(&mut rx);
            assert!(still_held(&s, &words), "{why} {started}: {words:?}");
            assert!(words.contains(&"hold".into()) || words.contains(&"finish".into()), "{why} {started}: {words:?}");
            assert!(s.voice_messages.waits(Some(&HERE)), "{why} {started}");
            // It says so, with the way back into the call.
            let mut rt = app(s);
            rt.click("voice/talk");
            assert_eq!(told(&mut rx), ["unmute", "release"], "{why} {started}");
            draw(&mut rt, 0.1);
            assert!(rt.find("voice/talk").is_none() && rt.find("voice/bar").is_some(), "{why} {started}");
        }
    }
}

#[test]
fn smaller_files_dont_end_it() {
    let (mut s, mut rx) = call(false);
    s.record_voice();
    hear(&mut s, 2_000, false);
    told(&mut rx);
    attachments(&mut s, Some(AttachmentLimits { max_bytes: 1_000 }));
    assert!(!s.voice_left() && s.voice_messages.recording.is_some() && told(&mut rx).is_empty());
    s.stop_recording(None);
    let run = s.voice_messages.run;
    recorded(&mut s, run, 2_000);
    s.send_voice(&HERE);
    assert!(s.attach.outgoing.is_empty() && s.voice_messages.kept(&HERE).unwrap().note.is_some());
}

/// The server puts another chat on screen, or the call over it. You may not have noticed.
#[test]
fn a_chat_thats_taken_away_leaves_the_call_waiting_too() {
    type Take = fn(&mut State);
    let taken: [(&str, bool, Take); 4] = [
        ("moved to another call", true, |s| moved(s, Some(PARTY))),
        ("its channel is gone", false, |s| without(s, 1)),
        ("so are all of them", false, |s| {
            let voice = s.servers[0].channels.iter().filter(|c| c.kind == ChannelKind::Voice).cloned().collect();
            apply(s, ServerMsg::ChannelsUpdated(voice));
        }),
        ("the call comes up", false, |s| {
            moved(s, None);
            s.video.call_open = Some(1);
            moved(s, Some(LOUNGE));
        }),
    ];
    for (why, beside, take) in taken {
        for ended in [false, true] {
            let (mut s, mut rx) = call(beside);
            let spot = s.visible_spot().unwrap();
            s.record_voice();
            hear(&mut s, 2_000, false);
            let run = s.voice_messages.run;
            if ended {
                recorded(&mut s, run, 2_000);
                assert!(s.voice_messages.waits(Some(&spot)));
            }
            told(&mut rx);
            take(&mut s);
            s.voice_left();
            assert_ne!(s.visible_spot().as_ref(), Some(&spot), "{why}");
            recorded(&mut s, run, 2_000);
            let words = told(&mut rx);
            assert!(still_held(&s, &words), "{why} {ended}: {words:?}");
            assert_eq!(words, if ended { vec![] } else { vec!["finish".to_owned()] }, "{why}");
            assert_eq!(s.voice_messages.kept(&spot).is_some(), !s.servers[0].lost_chat(spot_channel(&spot)), "{why}");
            // Said with the call, wherever you go.
            s.select(0);
            assert!(!s.voice_left());
            let mut rt = app(s);
            rt.click("voice/talk");
            assert_eq!(told(&mut rx), ["unmute", "release"], "{why}");
        }
    }
}

fn spot_channel(spot: &Spot) -> ChannelId {
    match spot {
        Spot::Channel(_, channel) => *channel,
        Spot::Dm(_) => unreachable!(),
    }
}

/// Waiting for you after a recording that got too long.
fn waiting() -> (State, Told) {
    let (mut s, mut rx) = call(false);
    s.record_voice();
    hear(&mut s, 2_000, false);
    let run = s.voice_messages.run;
    recorded(&mut s, run, 2_000);
    assert!(s.voice_messages.waits(Some(&HERE)) && !s.voice_left());
    told(&mut rx);
    (s, rx)
}

#[test]
fn the_next_call_doesnt_start_muted() {
    // You leave it, or are taken out.
    let (mut s, mut rx) = waiting();
    moved(&mut s, None);
    assert!(s.voice_left());
    assert_eq!(told(&mut rx), ["unmute", "release"]);
    assert!(app(s).find("voice/talk").is_none());

    // Its server is out of reach: you're in none. Back online, where it takes joining again.
    let (mut s, mut rx) = waiting();
    let users = s.servers[0].users.clone();
    let lost = ServerEvent::Disconnected { reason: "lost".into() };
    s.apply(Event::Server { server: 1, event: lost });
    assert!(s.voice_server().is_none());
    let mut rt = app(s);
    assert!(rt.find("voice/talk").is_none(), "there's no call to be muted in");
    rt.state.servers[0].users = users;
    rt.state.servers[0].users.iter_mut().for_each(|u| u.voice_channel = None);
    rt.state.servers[0].session = Some(1);
    reconnect_on(&mut rt.state, fireside_proto::PROTOCOL_VERSION);
    assert!(rt.state.voice_left());
    assert_eq!(told(&mut rx), ["unmute", "release"]);
    moved(&mut rt.state, Some(LOUNGE));
    assert!(!rt.state.voice_messages.mutes());

    // Or you join one somewhere else meanwhile.
    let (mut s, mut rx) = waiting();
    s.apply(Event::Server { server: 1, event: ServerEvent::Disconnected { reason: "lost".into() } });
    assert!(!s.voice_left());
    let mut other = crate::offline_state();
    crate::demo(&mut other);
    let mut there = other.servers.remove(0);
    there.bookmark.id = 9;
    s.servers.push(there);
    assert_eq!(s.voice_server().map(|s| s.bookmark.id), Some(9));
    assert!(s.voice_left());
    assert_eq!(told(&mut rx), ["unmute", "release"]);
}

/// Servers don't put you back in a call by themselves. One that did wouldn't get to hear you.
#[test]
fn being_back_in_the_same_call_after_a_reconnect_still_waits() {
    for frame_between in [false, true] {
        let (mut s, mut rx) = waiting();
        let sv = &s.servers[0];
        let back = ServerEvent::Connected {
            version: sv.protocol,
            session: sv.session.unwrap(),
            info: sv.info.clone().unwrap(),
            roles: sv.roles.clone(),
            channels: sv.channels.clone(),
            users: sv.users.clone(),
            categories: sv.categories.clone(),
        };
        s.apply(Event::Server { server: 1, event: ServerEvent::Disconnected { reason: "lost".into() } });
        assert!(s.voice_server().is_none());
        if frame_between {
            assert!(!s.voice_left());
            s.apply(Event::Server { server: 1, event: ServerEvent::Connecting });
            assert!(!s.voice_left());
        }
        s.apply(Event::Server { server: 1, event: back });
        assert!(s.voice_server().is_some() && !s.voice_left());
        let words = told(&mut rx);
        assert!(still_held(&s, &words) && s.voice_messages.waits(Some(&HERE)), "{words:?}");
        let mut rt = app(s);
        rt.click("voice/talk");
        assert_eq!(told(&mut rx), ["unmute", "release"]);
    }
}

/// While the server is out of reach there's no call to talk in again, only this to dismiss.
#[test]
fn dismissing_what_went_wrong_ends_the_wait_too() {
    let (mut s, mut rx) = call(false);
    s.record_voice();
    s.apply(Event::MicError("microphone stopped: unplugged".into()));
    s.apply(Event::Server { server: 1, event: ServerEvent::Disconnected { reason: "lost".into() } });
    assert!(!s.voice_left() && s.voice_messages.waits(Some(&HERE)));
    told(&mut rx);
    let mut rt = app(s);
    rt.click("voice/problem/close");
    assert_eq!(told(&mut rx).last().map(String::as_str), Some("release"));
}

/// The engine keeps the microphone open for this order (see its tests), and lets go of it for
/// anything that mutes first.
#[test]
fn muting_comes_after_recording_starts_and_ends_before_it_does() {
    let (mut s, mut rx) = waiting();
    // Again, before you said you'd talk: you're still muted.
    s.discard_voice(&HERE);
    s.record_voice();
    let run = s.voice_messages.run;
    recorded(&mut s, run, 2_000);
    told(&mut rx);
    s.voice_messages.kept.clear();
    s.record_voice();
    assert_eq!(told(&mut rx), ["record"]);
    s.stop_recording(None);
    assert_eq!(told(&mut rx), ["unmute", "finish", "release"]);

    // Muted by yourself, before and after.
    let (mut s, mut rx) = call(false);
    s.settings.self_mute = true;
    s.record_voice();
    s.stop_recording(None);
    assert_eq!(told(&mut rx), ["record", "mute", "mute", "finish", "release"]);
}

#[test]
fn nothing_is_left_loading() {
    let (a, b) = (source(1, 9_000), source(2, 9_000));
    let arrives = |s: &mut State, of: &Source| {
        let result = Ok(made_up_file(2_000).into());
        s.apply(Event::File(FileEvent::Fetched { key: of.key(), result }));
    };
    // Play does nothing during a recording.
    let (mut s, mut rx) = call(false);
    s.record_voice();
    told(&mut rx);
    s.toggle_message(&a);
    arrives(&mut s, &a);
    assert!(s.voice_messages.playing.is_none() && told(&mut rx).is_empty());
    assert!(s.voice_messages.recording.is_some());
    s.discard_voice(&HERE);

    // A recording starts while one is on its way.
    s.toggle_message(&b);
    told(&mut rx);
    s.record_voice();
    assert_eq!(told(&mut rx), ["cancel", "record", "mute"]);
    assert!(s.voice_messages.playing.is_none());
    arrives(&mut s, &b);
    assert!(s.voice_messages.playing.is_none() && told(&mut rx).is_empty());
    s.discard_voice(&HERE);

    // It arrives when it can't be played: a message box that isn't on screen.
    s.toggle_message(&a);
    s.page = crate::state::Page::Add;
    arrives(&mut s, &a);
    assert!(s.voice_messages.playing.is_none());
}

/// The panel beside a call is narrow: everything has a place of its own in it.
#[test]
fn waveforms_leave_room_for_the_buttons_beside_a_call() {
    use crate::demo_voice_messages::{call_playing, call_preview, call_recording};
    let bar = ["voice/wave", "voice/discard", "voice/send"];
    let message = ["msg-1105/file-0/play", "msg-1105/file-0/wave", "msg-1105/file-0/save"];
    type Scene = fn(&mut State);
    let scenes: [(Scene, &str, [&str; 3]); 3] = [
        (call_recording, "voice/bar", ["voice/wave", "voice/discard", "voice/stop"]),
        (call_preview, "voice/bar", bar),
        (call_playing, "msg-1105/file-0", message),
    ];
    for (window, least) in [((940.0, 560.0), 90.0), ((1240.0, 780.0), 130.0)] {
        for (scene, around, inside) in &scenes {
            let mut s = crate::offline_state();
            crate::ensure_image_cache(&mut s);
            scene(&mut s);
            let mut rt = Runtime::new(s, crate::ui::view, window, Env::new(true, 1.0));
            rt.frame(0.0);
            let rect = |key: &str| rt.presented(key).unwrap_or_else(|| panic!("{window:?}: no {key}")).0;
            let mut from = rect(around)[0];
            for key in inside {
                let [x, _, w, _] = rect(key);
                assert!(x >= from, "{window:?}: {key} is under the one before");
                assert!(!key.ends_with("wave") || w >= least, "{window:?}: {key} is {w} wide");
                from = x + w;
            }
            let [x, _, w, _] = rect(around);
            assert!(from <= x + w && x + w <= window.0, "{window:?}: {around} is too narrow");
        }
    }
}

/// Slash commands work in #general, with one in its message box.
fn with_command(draft: &str) -> (State, Told) {
    let mut s = crate::offline_state();
    crate::ensure_image_cache(&mut s);
    crate::command_list(&mut s);
    s.draft = TextEdit::new(draft);
    s.draft.set_caret(draft.len());
    s.draft.focused = true;
    let rx = listen(&mut s);
    (s, rx)
}

/// What was posted or run.
fn went(rx: &mut Told) -> Vec<&'static str> {
    let what = |command: Command| match command {
        Command::Send { msg: ClientMsg::RunCommand { .. }, .. } => Some("run"),
        Command::Send { msg: ClientMsg::SendText { .. }, .. } => Some("text"),
        Command::File(FileCommand::Post { post, files, .. }) => {
            assert_eq!((post.body.as_str(), files.len()), ("", 1));
            Some("voice")
        }
        _ => None,
    };
    rx().into_iter().filter_map(what).collect()
}

#[test]
fn sending_one_leaves_a_command_in_the_message_box_alone() {
    // One that works, one being picked, and one whose app is gone, which mustn't become a message.
    for (draft, gone) in [("/roll 2d6", false), ("/", false), ("/roll 2d6", true)] {
        let (mut s, mut rx) = with_command(draft);
        if gone {
            s.hold_command();
            apply(&mut s, ServerMsg::Available(Default::default()));
        }
        let mut rt = app(s);
        rt.click("voice/record");
        hear(&mut rt.state, 1_000, false);
        draw(&mut rt, 0.1);
        rt.click("voice/stop");
        let run = rt.state.voice_messages.run;
        recorded(&mut rt.state, run, 1_000);
        draw(&mut rt, 0.2);
        rt.click("voice/listen");
        draw(&mut rt, 0.3);
        assert_eq!(went(&mut rx), [""; 0], "{draft} {gone}");
        rt.click("voice/send");
        assert_eq!(went(&mut rx), ["voice"], "{draft} {gone}");
        assert_eq!(rt.state.draft.text, draft);
        assert_eq!(rt.state.integrations.held.is_some(), gone);
        // Its message taken back doesn't touch it either.
        let job = rt.state.attach.outgoing[0].job;
        rt.state.take_back_job(job);
        rt.state.apply(Event::File(FileEvent::Stopped(job)));
        assert!(rt.state.voice_messages.kept(&HERE).is_some());
        assert_eq!((went(&mut rx), rt.state.draft.text.as_str()), (vec![], draft));
        if draft == "/" {
            continue;
        }
        // Enter does what it always does, and leaves the recording that waits there.
        rt.state.send_draft();
        assert_eq!(went(&mut rx), if gone { vec![] } else { vec!["run"] });
        assert_eq!(rt.state.draft.text, if gone { draft } else { "" });
        assert!(rt.state.voice_messages.kept(&HERE).is_some());
    }
}

/// Lists for the message box open above the recorder, not over it.
#[test]
fn lists_leave_the_recorder_in_sight() {
    for (draft, list) in [("/", "chat/commands"), ("@", "chat/suggestions"), (":fir", "emoji-suggest")] {
        for window in [(1240.0, 780.0), (940.0, 560.0)] {
            for kept in [false, true] {
                let (mut s, _rx) = with_command(draft);
                s.record_voice();
                if kept {
                    let run = s.voice_messages.run;
                    recorded(&mut s, run, 2_000);
                }
                let mut rt = Runtime::new(s, crate::ui::view, window, Env::new(true, 1.0));
                rt.frame(0.0);
                rt.frame(1.0);
                let rect = |key: &str| rt.presented(key).unwrap_or_else(|| panic!("{draft} {window:?}: no {key}")).0;
                let (list, bar) = (rect(list), rect("voice/bar"));
                assert!(list[1] + list[3] <= bar[1], "{draft} {window:?} {kept}: {list:?} over {bar:?}");
                assert!(list[1] >= 0.0, "{draft} {window:?} {kept}: {list:?} is cut off");
            }
        }
    }
}
