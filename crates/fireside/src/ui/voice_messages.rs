//! Voice messages on screen: the microphone in a message box, the bar over it for recording and
//! listening to one, and the player on messages. State is in `voice_messages.rs`.

use fireside_core::voice_message::{LOUDEST, MAX_MS};
use fireside_proto::attachment::size_label;
use rune::{Color, Drag, El, LineCap, Phase, Shape, Tx, col, el, icon, row, text};

use super::embeds::MAX_W;
use super::widgets::{Kind, button, icon_button};
use crate::attach::{Item, Spot};
use crate::icons;
use crate::state::State;
use crate::theme::{self, Palette};
use crate::voice_messages::{Kept, RECENT, Recording, Stage, What, clock, length};

/// The buttons the keyboard moves on to.
pub const STOP: &str = "voice/stop";
pub const LISTEN: &str = "voice/listen";

const BAR: &str = "voice/bar";
/// The waveform in the bar.
const WAVE: &str = "voice/wave";
const RADIUS: f32 = 8.0;
const WAVE_H: f32 = 24.0;
/// From one bar of a waveform to the next, and how wide one is.
const BAR_STEP: f32 = 2.75;
const BAR_W: f32 = 1.75;
/// A voice message on a message, with all of its waveform and the buttons beside it.
const CARD_W: f32 = 280.0;
/// Seconds an arrow key moves.
const STEP_S: i32 = 5;
/// Bytes a second of recording takes, for saying how long one can be. A little more than it does.
const BYTES_A_SECOND: u64 = 4300;

/// The microphone in a message box, beside the paperclip and shown where that is.
pub fn record_button(s: &State, spot: &Spot, enabled: bool, p: &Palette) -> El {
    let limit = s.voice_limit(spot);
    let on = enabled && limit.is_ok();
    let help = match limit {
        Ok(max) => {
            let secs = (max / BYTES_A_SECOND).min(u64::from(MAX_MS / 1000));
            let longest = if secs >= 60 { format!("{} min", secs / 60) } else { format!("{secs} seconds") };
            format!("Record a voice message (up to {longest})")
        }
        Err(why) => why,
    };
    let b = el()
        .key("voice/record")
        .role("button")
        .label("Record a voice message")
        .help(help)
        .size(34.0, 34.0)
        .center()
        .radius(8.0)
        .hover_fill(p.hover)
        .layer_opacity(if on { 1.0 } else { 0.4 })
        .child(icon(&icons::MIC, 21.0).color(p.muted));
    if on { b.focusable(true).on_press(|s: &mut State, tx: &mut Tx| s.record_pressed(tx)) } else { b.disabled(true) }
}

/// The bar over a message box: recording, or what was recorded, or why there's nothing.
pub fn bar(s: &State, spot: &Spot, p: &Palette) -> Option<El> {
    let v = &s.voice_messages;
    let in_call = s.voice_server().is_some();
    if let Some(r) = v.recording_for(spot) {
        return Some(recording(r, spot, in_call, p));
    }
    if let Some(kept) = v.kept(spot) {
        return Some(preview(s, kept, spot, in_call, p));
    }
    let why = v.problem(spot)?;
    let close = spot.clone();
    let muted = in_call && v.waits(Some(spot));
    let mut line = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(icon(&icons::INFO, 16.0).color(p.warn))
        .child(text(why.to_owned()).font(theme::LABEL).color(p.text).grow(1.0).shrink().wrap().py(4.0));
    // Once you can talk again. Until then the way there mustn't go with it.
    if !muted {
        line = line.child(
            icon_button("voice/problem/close", &icons::CLOSE, "Dismiss", p.muted, p)
                .size(26.0, 26.0)
                .focusable(true)
                .on_press(move |s: &mut State| s.dismiss_voice_problem(&close)),
        );
    }
    let notes = muted.then(|| still_muted("You're still muted in your call.", p)).into_iter().collect();
    Some(frame("Voice message problem", line, notes, p))
}

/// After a recording that ended by itself.
fn still_muted(words: &str, p: &Palette) -> El {
    row().w_full().gap(8.0).center_y().child(note(words, p.muted).grow(1.0).shrink()).child(
        button("voice/talk", "Talk again", Kind::Secondary, p).focusable(true).on_press(|s: &mut State| s.talk_again()),
    )
}

/// The same with the call in the sidebar, when the message box you recorded in was taken away.
pub fn still_muted_row(s: &State, p: &Palette) -> Option<El> {
    s.voice_messages.waits(None).then(|| still_muted("Your recording stopped. You're still muted.", p))
}

/// What lists for the message box of the channel on screen open above: the message box, or this
/// bar while it's there. They'd hide that you're recording, and Stop with it.
pub fn lists_above(s: &State) -> &'static str {
    let v = &s.voice_messages;
    let bar = |spot| v.recording_for(&spot).is_some() || v.kept(&spot).is_some() || v.problem(&spot).is_some();
    if s.channel_spot().is_some_and(bar) { BAR } else { super::emoji_picker::COMPOSER_BOX }
}

fn frame(label: &str, line: El, notes: Vec<El>, p: &Palette) -> El {
    col()
        .key(BAR)
        .role("group")
        .label(label.to_owned())
        .w_full()
        .gap(4.0)
        .px(8.0)
        .py(6.0)
        .radius(RADIUS)
        .fill(p.surface)
        .child(line)
        .children(notes)
}

fn note(words: impl Into<String>, color: Color) -> El {
    text(words.into()).font(theme::LABEL).color(color).w_full().px(4.0).wrap()
}

fn discard(spot: &Spot, p: &Palette) -> El {
    let spot = spot.clone();
    icon_button("voice/discard", &icons::TRASH, "Discard the recording", p.muted, p).focusable(true).on_press(
        move |s: &mut State, tx: &mut Tx| {
            s.discard_voice(&spot);
            write_on(&spot, tx);
        },
    )
}

/// The keyboard goes back to the message box once the bar is gone.
fn write_on(spot: &Spot, tx: &mut Tx) {
    let composer = if matches!(spot, Spot::Dm(_)) { super::dms::COMPOSER } else { super::emoji_picker::COMPOSER };
    tx.focus_when_shown(composer, false);
}

fn recording(r: &Recording, spot: &Spot, in_call: bool, p: &Palette) -> El {
    let dot = el().size(10.0, 10.0).radius(5.0).fill(if r.started() { p.danger } else { p.faint });
    let missing = RECENT.saturating_sub(r.bars.len());
    let bars: Vec<u8> = std::iter::repeat_n(0, missing).chain(r.bars.iter().copied()).collect();
    let wave = wave(&bars, 1.0, p.danger, p.faint).key(WAVE).role("img").label("How loud you are");
    let line = row()
        .w_full()
        .gap(8.0)
        .pl(6.0)
        .center_y()
        .child(dot)
        .child(text(clock(r.ms)).font(theme::BODY).color(p.text).single_line().min_w(36.0))
        .child(row().grow(1.0).shrink().child(wave))
        .child(discard(spot, p))
        .child(
            button(STOP, "Stop", Kind::Secondary, p)
                .help("Stop, and listen to it before you send it")
                .focusable(true)
                .on_press(|s: &mut State, tx: &mut Tx| s.stop_pressed(tx)),
        );
    let mut notes = Vec::new();
    if !r.started() {
        notes.push(note("Opening your microphone…", p.muted));
    } else if r.is_silent() {
        notes.push(note("Nothing is coming from your microphone. Check that it isn't muted.", p.warn));
    } else if MAX_MS.saturating_sub(r.ms) <= 30_000 {
        notes.push(note(format!("{} left", clock(MAX_MS.saturating_sub(r.ms))), p.muted));
    }
    if in_call {
        notes.push(note("Nobody in your call hears you while you record.", p.muted));
    }
    frame("Recording a voice message", line, notes, p)
}

fn preview(s: &State, kept: &Kept, spot: &Spot, in_call: bool, p: &Palette) -> El {
    let v = &s.voice_messages;
    let what = What::Kept(spot.clone());
    let playing = v.playing(&what);
    let toggle = what.clone();
    let play = play_button(LISTEN, playing.map(|p| p.stage), "your recording", p)
        .on_press(move |s: &mut State| s.toggle_play(toggle.clone()));
    let (total, at) = (kept.message.ms(), playing.map(|p| p.ms));
    let size = size_label(kept.file.bytes.len() as u64);
    let times = text(format!("{} \u{b7} {size}", times(at, total))).font(theme::LABEL).color(p.faint).single_line();
    let send = spot.clone();
    let line = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(play)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(seekable(WAVE, what, kept.message.waveform, at, total, p))
                .child(times),
        )
        .child(discard(spot, p))
        .child(
            button("voice/send", "Send", Kind::Primary, p).label("Send the voice message").focusable(true).on_press(
                move |s: &mut State, tx: &mut Tx| {
                    s.send_voice(&send);
                    if s.voice_messages.kept(&send).is_none() {
                        write_on(&send, tx);
                    }
                },
            ),
        );
    let mut notes: Vec<El> = kept.note.iter().map(|why| note(why.clone(), p.warn)).collect();
    if in_call && v.waits(Some(spot)) {
        notes.push(still_muted("You're still muted in your call.", p));
    } else if in_call && playing.is_some_and(|p| p.stage == Stage::Playing) {
        notes.push(note("You're muted in your call while you listen.", p.muted));
    }
    frame("Your voice message, not sent yet", line, notes, p)
}

/// A voice message on a message. `claimed` is how long its sender says it is.
pub fn card(s: &State, key: String, item: Item, claimed: u32, p: &Palette) -> El {
    let v = &s.voice_messages;
    let file = item.source.key();
    let what = What::Message(file.clone());
    let playing = v.playing(&what);
    let (loaded, failed) = match v.loaded(&file) {
        Some(Ok(message)) => (Some(message), None),
        Some(Err(why)) => (None, Some(why.to_owned())),
        None => (None, None),
    };
    let (total, at) = (loaded.map_or(claimed, |m| m.ms()), playing.map(|p| p.ms));
    let source = item.source.clone();
    let play = play_button(&format!("{key}/play"), playing.map(|p| p.stage), "voice message", p)
        .on_press(move |s: &mut State| s.toggle_message(&source));
    let wave = match loaded {
        Some(message) => seekable(&format!("{key}/wave"), what, message.waveform, at, total, p),
        // Its loudness isn't known before it's fetched.
        None => wave(&[0; 64], 0.0, p.accent, p.faint),
    };
    let mut words = match playing.map(|p| p.stage) {
        Some(Stage::Loading) => "Loading…".to_owned(),
        _ => times(at, total),
    };
    let saving = s.attach.saving(&file);
    if let Some(received) = saving {
        words = format!("Downloading: {} of {}", size_label(received), size_label(item.source.size()));
    } else if s.attach.is_saved(&file) {
        words.push_str(" \u{b7} Saved");
    }
    // Why it can't be played gets more room.
    let max_w = if failed.is_some() { MAX_W } else { CARD_W };
    let mut lines = col().grow(1.0).shrink().gap(2.0).child(wave);
    lines = match failed {
        Some(why) if playing.is_none() => {
            lines.child(text(format!("{why}.")).font(theme::LABEL).color(p.warn).w_full().wrap())
        }
        _ => lines.child(text(words).font(theme::LABEL).color(p.faint).single_line()),
    };
    row()
        .key(key.clone())
        .role("group")
        .label(format!("Voice message, {}", length(total)))
        .w_full()
        .max_w(max_w)
        .shrink()
        .min_h(56.0)
        .pl(10.0)
        .pr(8.0)
        .py(8.0)
        .gap(10.0)
        .center_y()
        .radius(RADIUS)
        .fill(p.surface)
        .border(1.0, p.separator)
        .child(play)
        .child(lines)
        .child(super::attachments::save_or_cancel(&key, item, file, saving.is_some(), p))
}

fn play_button(key: &str, stage: Option<Stage>, name: &str, p: &Palette) -> El {
    let (glyph, words) = match stage {
        Some(Stage::Playing) => (&icons::PAUSE, format!("Pause {name}")),
        Some(Stage::Loading) => (&icons::CLOSE, format!("Stop loading {name}")),
        Some(Stage::Paused) | None => (&icons::PLAY, format!("Play {name}")),
    };
    icon_button(key, glyph, &words, p.on_accent, p)
        .size(34.0, 34.0)
        .radius(17.0)
        .focusable(true)
        .fill(p.accent)
        .hover_fill(p.accent_hover)
}

fn times(at: Option<u32>, total: u32) -> String {
    match at {
        Some(at) => format!("{} / {}", clock(at), length(total)),
        None => length(total),
    }
}

/// A waveform that's also the slider for the position.
fn seekable(key: &str, what: What, bars: Option<[u8; 64]>, at: Option<u32>, total: u32, p: &Palette) -> El {
    let done = at.unwrap_or(0) as f32 / total.max(1) as f32;
    let (drag, step, set, ends) = (what.clone(), what.clone(), what.clone(), what);
    wave(&bars.unwrap_or([0; 64]), done, p.accent, p.faint)
        .key(key)
        .role("slider")
        .label("Position")
        .a11y_value(format!("{} of {}", clock(at.unwrap_or(0)), length(total)))
        .range_value(f64::from(at.unwrap_or(0)) / 1000.0, 0.0, f64::from(total) / 1000.0)
        .range_step(f64::from(STEP_S))
        .on_drag(move |s: &mut State, d: &mut Drag, _: &mut Tx| {
            let to = (d.x / d.w.max(1.0)).clamp(0.0, 1.0) * total as f32;
            s.seek(&drag, to as u32, d.phase == Phase::Up);
        })
        .on_step(move |s: &mut State, steps, _: &mut Tx| s.seek_by(&step, steps.saturating_mul(STEP_S)))
        .on_step_limit(move |s: &mut State, end, _: &mut Tx| s.seek(&ends, if end { total } else { 0 }, true))
        .on_set_value(move |s: &mut State, secs: f64, _: &mut Tx| s.seek(&set, (secs * 1000.0) as u32, true))
}

/// [`waveform`], narrower where there isn't room for all of it, as beside a call.
fn wave(bars: &[u8], done: f32, played: Color, rest: Color) -> El {
    let width = bars.len() as f32 * BAR_STEP;
    el().w_full().max_w(width).h(WAVE_H).shape(waveform(bars, done, played, rest).view_box(width, WAVE_H))
}

/// Loudness as bars, those before `done` (0 to 1) in the first color.
fn waveform(bars: &[u8], done: f32, played: Color, rest: Color) -> Shape {
    let mut shape = Shape::with_capacity(bars.len());
    for (i, bar) in bars.iter().enumerate() {
        let x = (i as f32 + 0.5) * BAR_STEP;
        let half = (1.0 + f32::from((*bar).min(LOUDEST)) / f32::from(LOUDEST) * (WAVE_H - 4.0)) / 2.0;
        let color = if (i as f32 + 0.5) < done * bars.len() as f32 { played } else { rest };
        shape = shape.line([x, WAVE_H / 2.0 - half], [x, WAVE_H / 2.0 + half], BAR_W, LineCap::Round, color);
    }
    shape
}
