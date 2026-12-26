//! Headless scenes of voice messages, with made-up sound (see `SCENES`). Its tests use them too.

use fireside_core::Event;
use fireside_core::files::{FileEvent, Source};
use fireside_core::voice_message::{MAX_BYTES, MEDIA_TYPE, Recorder, Recording, file_name};
use fireside_core::voice_messages::VoiceMessageEvent;
use fireside_proto::AttachmentId;
use fireside_proto::dm::DmAttachment;

use crate::attach::Spot;
use crate::state::State;
use crate::{chat_message, demo, demo_attachment, dms};

/// 20 ms at 48 kHz.
const FRAME: usize = 960;
/// The voice channel you're in.
const LOUNGE: fireside_proto::ChannelId = 3;

/// Something that rises and falls like talking does.
pub fn made_up(run: u64, ms: u32) -> Recording {
    let mut recorder = Recorder::new(run, MAX_BYTES);
    let mut turns = 0.0f32;
    for frame in 0..ms as usize / 20 {
        let at = frame as f32 * 0.02;
        let words = (at * 2.6).sin().abs() * (0.35 + 0.65 * (at * 0.7 + 0.4).sin().abs());
        let sound: Vec<f32> = (0..FRAME)
            .map(|_| {
                turns = (turns + (140.0 + 30.0 * (at * 1.7).sin()) / 48_000.0).fract();
                let voice: f32 = (1..6).map(|k| (std::f32::consts::TAU * turns * k as f32).sin() / k as f32).sum();
                voice * 0.25 * words
            })
            .collect();
        recorder.push(&sound, 1, -20.0);
    }
    recorder.finish()
}

pub fn made_up_file(ms: u32) -> Vec<u8> {
    made_up(0, ms).into_file(1).expect("there's sound in it")
}

/// Says how a recording goes, as the microphone would.
pub fn hear(s: &mut State, ms: u32, silent: bool) {
    let run = s.voice_messages.recording.as_ref().expect("it's recording").run;
    for at in (1..=ms / 60).map(|n| n * 60) {
        let t = at as f32 / 1000.0;
        let db =
            if silent { -100.0 } else { -48.0 + 40.0 * (t * 2.6).sin().abs() * (0.4 + 0.6 * (t * 0.9).sin().abs()) };
        let progress = fireside_core::voice_message::Progress { run, ms: at, db, raw_db: db };
        s.apply(Event::VoiceMessage(VoiceMessageEvent::Recording(progress)));
    }
}

/// Records `ms` in the message box on screen and stops.
pub fn record(s: &mut State, ms: u32) {
    s.record_voice();
    let run = s.voice_messages.recording.as_ref().expect("it's recording").run;
    hear(s, ms, false);
    s.stop_recording(None);
    s.apply(Event::VoiceMessage(VoiceMessageEvent::Recorded(made_up(run, ms))));
}

pub fn source(n: u8, size: usize) -> Source {
    Source::Channel { server: 1, id: AttachmentId([n; 16]), size: size as u64 }
}

/// Presses play, and has the file arrive.
pub fn fetch(s: &mut State, source: &Source, result: Result<Vec<u8>, String>) {
    s.toggle_message(source);
    let result = result.map(Into::into);
    s.apply(Event::File(FileEvent::Fetched { key: source.key(), result }));
}

pub fn play_until(s: &mut State, ms: u32) {
    let run = s.voice_messages.playing.as_ref().expect("it's playing").run;
    s.apply(Event::VoiceMessage(VoiceMessageEvent::Playing { run, ms }));
}

fn outside_a_call(s: &mut State) {
    s.servers[0].users.iter_mut().for_each(|u| u.voice_channel = None);
}

/// Puts `count` voice messages in the first channel, 7 seconds longer each.
fn history(s: &mut State, count: u8) -> Vec<(Source, u32)> {
    demo(s);
    s.select_text_channel(1);
    let nicks = ["Juniper", "kestrel", "Moss"];
    let (mut history, mut sources) = (Vec::new(), Vec::new());
    for n in 1..=count {
        let ms = 4_000 + 7_000 * u32::from(n - 1);
        let size = 1_200 + ms as usize * 4;
        let body = if n == 2 { "listen to this one first" } else { "" };
        let mut m = chat_message(i64::from(n), nicks[usize::from(n) % 3], i64::from(n) * 400, body, None);
        m.attachments = vec![demo_attachment(n, &file_name(ms), MEDIA_TYPE, size as u64)];
        history.push(m);
        sources.push((source(n, size), ms));
    }
    s.servers[0].messages.insert(1, history);
    sources
}

/// On messages: one played and stopped partway, one damaged, one that's gone, one playing and one
/// nobody pressed yet.
pub fn voice_messages(s: &mut State) {
    let on = history(s, 5);
    let load = |s: &mut State, n: usize| fetch(s, &on[n].0, Ok(made_up_file(on[n].1)));
    fetch(s, &on[0].0, Ok(vec![0x4f; 900]));
    fetch(s, &on[1].0, Err("this file isn't on the server any more".into()));
    load(s, 2);
    load(s, 3);
    play_until(s, 9_400);
}

pub fn voice_messages_loading(s: &mut State) {
    let on = history(s, 3);
    s.toggle_message(&on[1].0);
}

/// A long list, the last one paused.
pub fn voice_messages_many(s: &mut State) {
    let on = history(s, 24);
    let (last, ms) = &on[23];
    fetch(s, last, Ok(made_up_file(*ms)));
    play_until(s, ms / 3);
    s.toggle_message(last);
}

pub fn voice_recording(s: &mut State) {
    history(s, 2);
    outside_a_call(s);
    s.record_voice();
    hear(s, 12_600, false);
}

/// Recording during a call, with an unfinished message in the box and nothing coming from the
/// microphone.
pub fn voice_recording_silent(s: &mut State) {
    history(s, 2);
    s.draft = rune::TextEdit::new("I'll just say it");
    s.record_voice();
    hear(s, 4_000, true);
}

pub fn voice_preview(s: &mut State) {
    history(s, 2);
    outside_a_call(s);
    record(s, 17_000);
    s.toggle_play(crate::voice_messages::What::Kept(Spot::Channel(1, 1)));
    play_until(s, 6_200);
}

/// It ended by itself during a call: you're still muted.
pub fn voice_preview_full(s: &mut State) {
    history(s, 2);
    s.record_voice();
    let run = s.voice_messages.recording.as_ref().expect("it's recording").run;
    hear(s, 21_000, false);
    s.apply(Event::VoiceMessage(VoiceMessageEvent::Recorded(made_up(run, 21_000))));
}

pub fn voice_no_microphone(s: &mut State) {
    history(s, 2);
    s.record_voice();
    s.apply(Event::MicError("no microphone found".into()));
}

/// In Lounge with its chat beside the call, where two voice messages are.
fn beside_call(s: &mut State) -> Vec<(Source, u32)> {
    crate::voice_chat::scenes::beside_call(s);
    let mut sources = Vec::new();
    let messages = s.servers[0].messages.get_mut(&LOUNGE).expect("the scene has some");
    let at = messages.len() - 2;
    for (n, m) in (1..).zip(&mut messages[at..]) {
        let ms = 9_000 * u32::from(n);
        let size = 1_200 + ms as usize * 4;
        m.body.clear();
        m.attachments = vec![demo_attachment(n, &file_name(ms), MEDIA_TYPE, size as u64)];
        sources.push((source(n, size), ms));
    }
    sources
}

pub fn call_recording(s: &mut State) {
    beside_call(s);
    s.record_voice();
    hear(s, 12_600, false);
}

/// It ended by itself, so you're still muted.
pub fn call_preview(s: &mut State) {
    beside_call(s);
    s.record_voice();
    let run = s.voice_messages.recording.as_ref().expect("it's recording").run;
    hear(s, 21_000, false);
    s.apply(Event::VoiceMessage(VoiceMessageEvent::Recorded(made_up(run, 21_000))));
}

/// One on a message is playing, over one that was recorded.
pub fn call_playing(s: &mut State) {
    let on = beside_call(s);
    record(s, 17_000);
    fetch(s, &on[1].0, Ok(made_up_file(on[1].1)));
    play_until(s, 6_200);
}

/// Moved to another call while recording in this one's chat.
pub fn call_taken(s: &mut State) {
    call_recording(s);
    let mut me = s.servers[0].me().expect("you").clone();
    me.voice_channel = Some(4);
    let event = fireside_core::ServerEvent::Message(fireside_proto::ServerMsg::UserUpdated(me));
    s.apply(Event::Server { server: 1, event });
}

/// Picking a command to run while recording.
pub fn voice_commands(s: &mut State) {
    crate::command_list(s);
    s.record_voice();
    hear(s, 12_600, false);
}

/// One on its way, one that couldn't be sent, and another recorded meanwhile.
pub fn voice_sending(s: &mut State) {
    history(s, 2);
    outside_a_call(s);
    let spot = Spot::Channel(1, 1);
    let send = |s: &mut State, ms| {
        record(s, ms);
        s.send_voice(&spot);
        s.attach.outgoing.last().expect("it's on its way").job
    };
    let sending = send(s, 34_000);
    s.apply(Event::File(FileEvent::Sending { job: sending, sent: 60_000, total: 137_000 }));
    let failed = send(s, 8_000);
    let why = "Voice message 0m08s.ogg: there's no room for more files on this server".to_owned();
    s.apply(Event::File(FileEvent::Failed { job: failed, why }));
    record(s, 5_000);
}

/// In a conversation: one received and playing, and one recorded.
pub fn dms_voice(s: &mut State) {
    dms(s);
    outside_a_call(s);
    let mut c = s.dms.current().cloned().expect("Juniper's conversation");
    let bytes = made_up_file(9_000);
    let file = DmAttachment {
        id: AttachmentId([1; 16]),
        key: [1; 32],
        name: file_name(9_000),
        media_type: MEDIA_TYPE.into(),
        size: bytes.len() as u64,
        preview: None,
    };
    let peer = c.contact.uid.clone();
    let last = c.messages.len() - 1;
    c.messages[last].attachments = vec![file.clone()];
    c.messages[last].files_on = vec![1];
    s.apply(Event::Dm(fireside_core::dm::DmEvent::Conversation(Box::new(c))));
    record(s, 6_000);
    fetch(s, &Source::Dm { peer, file }, Ok(bytes));
    play_until(s, 4_100);
}
