//! What microphone processing does to noise, speech and echo, measured on made-up sound in a
//! made-up room (see `support`). Every threshold is one that unprocessed audio misses.
//!
//! `cargo test -p fireside-audio --test mic_processing -- --nocapture` prints the figures, and
//! `cargo test --release -p fireside-audio --test mic_processing -- --ignored --nocapture` what it costs.
#![cfg(not(target_arch = "wasm32"))]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use fireside_audio::NoiseSuppression::{Off, Standard, Strong};
use fireside_audio::capture::{Controls, Output, Processor};
use fireside_audio::codec::Decoder;
use fireside_audio::enhance::Enhancer;
use fireside_audio::mixer::{Mixer, TICK_LEN};
use fireside_audio::resample::Resampler;
use fireside_audio::ring::Ring;
use fireside_audio::strong;
use fireside_audio::{FRAME_SAMPLES, NoiseSuppression, TransmitMode};
use fireside_proto::{VoiceSettings, voice};
use support::*;

const SECOND: usize = RATE;

/// How long strong noise suppression runs unheard at first.
const STRONG_WARM_UP: usize = SECOND;

/// An enhancer that's ready for every level.
fn enhancer(channels: usize, played: Arc<Ring>) -> Enhancer {
    // A few to copy from: copies of the same one run in turns, and tests would wait for each other.
    static LOADED: [LazyLock<Mutex<Box<strong::Strong>>>; 8] =
        [const { LazyLock::new(|| Mutex::new(strong::Strong::load(1).unwrap().offline())) }; 8];
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let loaded = LOADED[NEXT.fetch_add(1, Ordering::Relaxed) % LOADED.len()].lock().unwrap();
    let mut enhancer = Enhancer::new(channels, played);
    assert!(enhancer.set_strong(loaded.for_stream(channels, strong::Pace::default())).is_none());
    enhancer
}

/// Mono audio through both stages, or whichever are on, with nothing playing.
fn clean_up(audio: &[f32], echo_cancellation: bool, noise_suppression: NoiseSuppression) -> Vec<f32> {
    let mut enhancer = enhancer(1, Mixer::new().played());
    let mut out = audio.to_vec();
    enhancer.process(&mut out, echo_cancellation, noise_suppression);
    out
}

/// What a microphone in a [`Room`] picked up, and what became of it, all at 48 kHz.
#[derive(Default)]
struct Heard {
    mic: Vec<f32>,
    /// The part of `mic` that was the speakers.
    echo: Vec<f32>,
    out: Vec<f32>,
}

impl Heard {
    /// How much quieter `out` is than `mic` over these seconds, in dB.
    fn reduction(&self, from: usize, to: usize) -> f64 {
        let range = from * SECOND..(to * SECOND).min(self.out.len());
        db(power(&self.mic[range.clone()]) / power(&self.out[range]))
    }

    /// `mic` without the echo.
    fn near(&self) -> Vec<f32> {
        self.mic.iter().zip(&self.echo).map(|(m, e)| m - e).collect()
    }
}

/// Runs the room through one enhancer, continuing `heard`.
fn listen(
    room: &mut Room,
    enhancer: &mut Enhancer,
    seconds: f64,
    near: &[f32],
    on: (bool, NoiseSuppression),
    heard: &mut Heard,
) {
    let mut to_48k = Resampler::new(room.mic.rate, RATE as u32);
    let mut echo_to_48k = to_48k.clone();
    let Heard { mic, echo, out } = heard;
    room.run(seconds, near, |samples, echoes| {
        to_48k.process(samples, mic);
        echo_to_48k.process(echoes, echo);
        while mic.len() - out.len() >= FRAME_SAMPLES {
            let from = out.len();
            out.extend_from_slice(&mic[from..from + FRAME_SAMPLES]);
            enhancer.process(&mut out[from..], on.0, on.1);
        }
    });
}

/// Someone else talking, as the mixer would have it: the same on both sides.
fn far_voice(seconds: f32) -> Vec<f32> {
    speech(7, 190.0, seconds).into_iter().flat_map(|s| [s, s]).collect()
}

/// A stereo sound effect with nothing in common between its sides.
fn stereo_sound(seconds: f32) -> Vec<f32> {
    let (left, right) = (speech(21, 240.0, seconds), speech(22, 95.0, seconds));
    left.into_iter().zip(right).flat_map(|(l, r)| [l * 0.8, r * 0.8]).collect()
}

fn in_parallel<T: Sync>(cases: &[T], check: impl Fn(&T) + Sync) {
    std::thread::scope(|scope| {
        for case in cases {
            scope.spawn(|| check(case));
        }
    });
}

#[test]
fn steady_noise_is_quieter_with_noise_suppression() {
    let cases: Vec<(u64, f32, bool)> =
        (0..3).flat_map(|seed| [(seed, 0.003, true), (seed, 0.02, false), (seed, 0.02, true)]).collect();
    in_parallel(&cases, |&(seed, rms, echo_cancellation)| {
        let noise = fan(seed, rms, 8.0);
        let settled = 3 * SECOND..;
        let left = |suppress| {
            let out = clean_up(&noise, echo_cancellation, suppress);
            db(power(&noise[settled.clone()]) / power(&out[settled.clone()]))
        };
        let (strong, on, off) = (left(Strong), left(Standard), left(Off));
        println!(
            "fan {seed} at {rms}, echo cancellation {echo_cancellation}: {on:.1} dB quieter, {strong:.1} dB on strong, {off:.1} dB when off"
        );
        assert!(on > 12.0, "fan {seed} at {rms}: only {on:.1} dB quieter");
        assert!(strong > 20.0, "fan {seed} at {rms}: only {strong:.1} dB quieter on strong");
        assert!(off < 3.0, "fan {seed} at {rms}: {off:.1} dB quieter with suppression off");
    });
}

/// What strong is for. Standard hardly touches it.
#[test]
fn typing_is_quieter_on_strong() {
    in_parallel(&[(4, 0.15), (5, 0.4), (6, 0.03)], |&(seed, loud)| {
        let clicks = typing(seed, loud, 8.0);
        let left = |level| {
            let out = clean_up(&clicks, true, level);
            let clicks_of = |audio: &[f32]| power(&band(&audio[3 * SECOND..], 1000.0, 8000.0));
            db(clicks_of(&clicks) / clicks_of(&out))
        };
        let (standard, strong) = (left(Standard), left(Strong));
        println!("typing {seed} at {loud}: {standard:.1} dB quieter, {strong:.1} dB on strong");
        assert!(strong > 25.0 && strong > standard + 10.0, "typing {seed}: {standard:.1} dB, {strong:.1} dB on strong");
    });
}

#[test]
fn speech_survives_and_stands_out_more() {
    let voices = [(1, 115.0), (2, 210.0)];
    let levels = [(true, Standard), (false, Strong), (true, Strong)];
    let cases: Vec<_> = voices.into_iter().flat_map(|(s, p)| levels.map(|level| (s, p, level))).collect();
    in_parallel(&cases, |&(seed, pitch, (echo, on))| {
        let said = speech(seed, pitch, 10.0);
        // From where all of it is heard.
        let settled = 2 * SECOND..9 * SECOND;
        let clean = clean_up(&said, echo, on);
        let late = delay(&said, &clean);
        let after = settled.start + late..settled.end + late;
        let level = db(power(&clean[after.clone()]) / power(&said[settled.clone()]));
        println!(
            "{pitch} Hz voice, echo cancellation {echo}, {on:?}: {level:+.1} dB, {:.1} ms late",
            late as f64 / 48.0
        );
        assert!(level.abs() < 3.0, "{pitch} Hz voice, {on:?}, came out {level:+.1} dB");
        // Every part of the voice's range, not just the loudest.
        for (low, high) in [(100.0, 500.0), (500.0, 2000.0), (2000.0, 5000.0)] {
            let change =
                db(power(&band(&clean, low, high)[after.clone()]) / power(&band(&said, low, high)[settled.clone()]));
            println!("  {low}-{high} Hz: {change:+.1} dB");
            assert!(change.abs() < 5.0, "{pitch} Hz voice's {low}-{high} Hz, {on:?}, came out {change:+.1} dB");
        }
        // Over a fan and over typing.
        for (what, noise) in [("fan", fan(3, 0.03, 10.0)), ("typing", typing(4, 0.15, 10.0))] {
            let noisy = add(&said, &noise);
            let out = clean_up(&noisy, echo, on);
            let before = clarity(&said[settled.clone()], &noisy[settled.clone()]);
            let after = clarity(&clean[after.clone()], &out[after.clone()]);
            println!(
                "  {pitch} Hz, echo cancellation {echo}, {on:?}, over {what}: speech {before:.1} dB above the noise, then {after:.1}"
            );
            if what == "fan" {
                assert!(after > before + 3.0, "{pitch} Hz voice over {what}, {on:?}: {before:.1} dB, then {after:.1}");
            }
        }
    });
}

/// How much of a voice is taken for noise, in tenths of a second, whatever the microphone's
/// volume and with a little noise. The model by itself takes all of a quiet voice, and turns half
/// of a loud one down over a faint hiss.
#[test]
fn quiet_voices_arent_swallowed() {
    let volumes = [1.0f32, 0.25, 0.06, 0.03];
    let cases: Vec<_> = [(1, 115.0), (2, 210.0)].into_iter().flat_map(|v| volumes.map(|volume| (v, volume))).collect();
    in_parallel(&cases, |&((seed, pitch), volume)| {
        let said: Vec<f32> = speech(seed, pitch, 8.0).iter().map(|s| s * volume).collect();
        let mut noise = Noise::new(9);
        let hiss: Vec<f32> = said.iter().map(|_| 0.003 * volume * noise.next()).collect();
        // Far louder than the quietest voices, but only in clicks.
        let keys = typing(5, 0.4, 8.0);
        for (what, mic, most) in [
            ("alone", said.clone(), [-3.0, -6.0]),
            ("over a hiss", add(&said, &hiss), [-3.0, -6.0]),
            ("over typing", add(&said, &keys), [-3.0, -12.0]),
        ] {
            let out = clean_up(&mic, false, Strong);
            let step = SECOND / 10;
            let talking = |at: &usize| power(&said[*at..at + step]).sqrt() > 0.03 * f64::from(volume);
            let mut kept: Vec<f64> = (2 * SECOND..7 * SECOND)
                .step_by(step)
                .filter(talking)
                // How much of the voice is in there, so that what's left of the typing doesn't count.
                .map(|at| {
                    let (out, said) = (&out[at + 1440..at + 1440 + step], &said[at..at + step]);
                    let both: f64 = out.iter().zip(said).map(|(o, s)| f64::from(*o) * f64::from(*s)).sum();
                    2.0 * db((both / step as f64 / power(said)).max(1e-6))
                })
                .collect();
            kept.sort_by(f64::total_cmp);
            let (tenth, half) = (kept[kept.len() / 10], kept[kept.len() / 2]);
            println!("{pitch} Hz voice at {volume} {what}: {half:+.1} dB, a tenth below {tenth:+.1} dB");
            assert!(half > most[0] && tenth > most[1], "{pitch} Hz at {volume} {what}: {half:+.1} dB, {tenth:+.1} dB");
        }
    });
}

/// Two people, one on each side; one microphone in a two-input interface; and both sides alike.
#[test]
fn strong_keeps_stereo_microphones_apart() {
    let (left, right) = (speech(1, 115.0, 8.0), speech(2, 210.0, 8.0));
    let silence = vec![0.0; left.len()];
    let faint: Vec<f32> = fan(3, 0.0001, 8.0);
    for (what, sides) in [
        ("two voices", [&left, &right]),
        ("nothing on the left", [&silence, &right]),
        ("nothing on the right", [&left, &silence]),
        ("only noise on the left", [&faint, &right]),
        ("one voice on both", [&left, &left]),
    ] {
        let mut both: Vec<f32> = sides[0].iter().zip(sides[1]).flat_map(|(l, r)| [*l, *r]).collect();
        enhancer(2, Mixer::new().played()).process(&mut both, false, Strong);
        for (side, alone) in sides.iter().enumerate() {
            let out: Vec<f32> = both.iter().skip(side).step_by(2).copied().collect();
            // Standard's second half goes by both sides together, but that's no longer heard.
            let settled = STRONG_WARM_UP + 2 * FRAME_SAMPLES..;
            let expected = clean_up(alone, false, Strong);
            let apart = out[settled.clone()].iter().zip(&expected[settled]).map(|(a, b)| (a - b).abs());
            assert!(apart.fold(0.0, f32::max) < 1e-6, "{what}, side {side}");
        }
    }
}

#[test]
fn echo_is_cancelled_whatever_the_devices() {
    let device = DeviceSpec::default();
    let cases = [
        ("48 kHz both ways", device, device),
        (
            "44.1 kHz speakers, 16 kHz microphone",
            DeviceSpec { rate: 44_100, period: 441, ..device },
            DeviceSpec { rate: 16_000, period: 160, ..device },
        ),
        (
            "96 kHz speakers, 44.1 kHz microphone",
            DeviceSpec { rate: 96_000, period: 960, ..device },
            DeviceSpec { rate: 44_100, period: 441, ..device },
        ),
        ("speakers' clock 300 ppm fast", DeviceSpec { ppm: 300.0, ..device }, device),
        ("microphone's clock 300 ppm fast", device, DeviceSpec { ppm: 300.0, ..device }),
        ("250 ms late (Bluetooth)", DeviceSpec { latency_ms: 250.0, ..device }, device),
        (
            "large buffers",
            DeviceSpec { period: 2048, latency_ms: 43.0, ..device },
            DeviceSpec { period: 1024, latency_ms: 22.0, ..device },
        ),
    ];
    in_parallel(&cases, |(name, speakers, mic)| {
        const SECONDS: usize = 16;
        let mut room = Room::new(*speakers, *mic);
        room.mixer.play_sound(&far_voice(SECONDS as f32), None);
        let mut enhancer = Enhancer::new(1, room.mixer.played());
        let mut heard = Heard::default();
        listen(&mut room, &mut enhancer, SECONDS as f64, &[], (true, Off), &mut heard);
        let each: Vec<f64> = (0..SECONDS / 2).map(|i| heard.reduction(i * 2, i * 2 + 2)).collect();
        println!("{name}: echo reduced by {each:.0?} dB, every 2 s from the start");
        assert!(each[0] > 12.0, "{name}: {:.1} dB in the first 2 s", each[0]);
        let settled = heard.reduction(4, SECONDS);
        let least = if speakers.ppm == mic.ppm { 35.0 } else { 20.0 };
        println!("  {name}: {settled:.1} dB once settled");
        assert!(settled > least, "{name}: {settled:.1} dB once settled");
    });
}

#[test]
fn nothing_is_cancelled_when_its_off() {
    let mut room = Room::new(DeviceSpec::default(), DeviceSpec::default());
    room.mixer.play_sound(&far_voice(4.0), None);
    let mut enhancer = Enhancer::new(1, room.mixer.played());
    let mut heard = Heard::default();
    listen(&mut room, &mut enhancer, 4.0, &[], (false, Off), &mut heard);
    assert_eq!(heard.mic[..heard.out.len()], heard.out[..]);
    assert!(power(&heard.out).sqrt() > 0.005, "the room has an echo to cancel");
}

/// The strong level hears the lowest frequencies of the echo, but doesn't let any of it out.
#[test]
fn strong_leaves_no_more_of_an_echo() {
    let left = [Off, Strong].map(|level| {
        let mut room = Room::new(DeviceSpec::default(), DeviceSpec::default());
        room.mixer.play_sound(&far_voice(10.0), None);
        let mut enhancer = enhancer(1, room.mixer.played());
        let mut heard = Heard::default();
        listen(&mut room, &mut enhancer, 10.0, &[], (true, level), &mut heard);
        [(0, 2), (2, 4), (4, 10)].map(|(from, to)| heard.reduction(from, to))
    });
    println!("echo reduced by {:.0?} dB, {:.0?} on strong", left[0], left[1]);
    for (off, strong) in left[0].iter().zip(left[1]) {
        assert!(strong > off - 1.0, "{off:.1} dB, {strong:.1} on strong");
    }
}

/// Talking over someone who's on the speakers: the echo goes and you don't.
#[test]
fn talking_over_an_echo_leaves_your_voice() {
    in_parallel(&[(1, 115.0), (2, 210.0)], |&(seed, pitch)| {
        const SECONDS: f32 = 16.0;
        let mut room = Room::new(DeviceSpec::default(), DeviceSpec::default());
        room.mixer.play_sound(&far_voice(SECONDS), None);
        let mut enhancer = Enhancer::new(1, room.mixer.played());
        let mut heard = Heard::default();
        listen(&mut room, &mut enhancer, f64::from(SECONDS), &speech(seed, pitch, SECONDS), (true, Off), &mut heard);

        // What the same stage makes of the voice alone, so only the echo can differ.
        let alone = clean_up(&heard.near()[..heard.out.len()], true, Off);
        let settled = 4 * SECOND..heard.out.len();
        let before = clarity(&heard.near()[settled.clone()], &heard.mic[settled.clone()]);
        let after = clarity(&alone[settled.clone()], &heard.out[settled.clone()]);
        let level = db(power(&heard.out[settled.clone()]) / power(&alone[settled]));
        println!("{pitch} Hz voice over an echo: {before:.1} dB above it, then {after:.1}, at {level:+.1} dB");
        assert!(after > before + 4.0, "{pitch} Hz: {before:.1} dB, then {after:.1}");
        assert!(level.abs() < 4.0, "{pitch} Hz: your voice came out {level:+.1} dB");
    });
}

/// On headphones there's sound but no echo, and your voice shouldn't suffer for it.
#[test]
fn headphones_leave_your_voice_alone() {
    let mut room = Room::new(DeviceSpec::default(), DeviceSpec::default());
    room.echo = 0.0;
    room.mixer.play_sound(&far_voice(12.0), None);
    let mut enhancer = Enhancer::new(1, room.mixer.played());
    let mut heard = Heard::default();
    listen(&mut room, &mut enhancer, 12.0, &speech(1, 115.0, 12.0), (true, Off), &mut heard);
    let alone = clean_up(&heard.mic[..heard.out.len()], true, Off);
    let settled = 3 * SECOND..heard.out.len();
    let clarity = clarity(&alone[settled.clone()], &heard.out[settled.clone()]);
    let level = db(power(&heard.out[settled.clone()]) / power(&alone[settled]));
    println!("on headphones: {clarity:.1} dB like the voice alone, at {level:+.1} dB");
    assert!(level.abs() < 2.0 && clarity > 5.0);
}

/// A soundboard clip in stereo, with the volume turned down partway: the reference is what was
/// really played.
#[test]
fn stereo_sounds_and_volume_changes_are_followed() {
    let mut room = Room::new(DeviceSpec::default(), DeviceSpec::default());
    room.mixer.play_sound(&stereo_sound(20.0), None);
    let mut enhancer = Enhancer::new(1, room.mixer.played());
    let mut heard = Heard::default();
    listen(&mut room, &mut enhancer, 10.0, &[], (true, Off), &mut heard);
    room.mixer.set_volume(0.3);
    listen(&mut room, &mut enhancer, 10.0, &[], (true, Off), &mut heard);
    let each: Vec<f64> = (0..10).map(|i| heard.reduction(i * 2, i * 2 + 2)).collect();
    println!("stereo sound, turned down at 10 s: echo reduced by {each:.0?} dB, every 2 s");
    assert!(heard.reduction(4, 10) > 30.0 && heard.reduction(10, 19) > 30.0);
}

/// Playback stops (deafened, or the speakers unplugged) and starts again.
#[test]
fn playback_can_stop_and_start_again() {
    let mut room = Room::new(DeviceSpec::default(), DeviceSpec::default());
    room.mixer.play_sound(&far_voice(20.0), None);
    let said = speech(1, 115.0, 20.0);
    let mut enhancer = Enhancer::new(1, room.mixer.played());
    let mut heard = Heard::default();
    let on = (true, Off);
    listen(&mut room, &mut enhancer, 6.0, &[], on, &mut heard);
    room.playing = false;
    listen(&mut room, &mut enhancer, 6.0, &said, on, &mut heard);
    room.playing = true;
    listen(&mut room, &mut enhancer, 6.0, &[], on, &mut heard);
    let quiet = 7 * SECOND..11 * SECOND;
    let level = db(power(&heard.out[quiet.clone()]) / power(&heard.mic[quiet]));
    let again = heard.reduction(13, 18);
    println!("with nothing playing, your voice at {level:+.1} dB; then the echo {again:.1} dB down again");
    assert!(level.abs() < 2.0, "your voice came out {level:+.1} dB with nothing playing");
    assert!(again > 20.0, "echo only {again:.1} dB down after playback came back");
}

/// Switching either one mid-call: as much audio out as in, and no click.
#[test]
fn switching_mid_call_neither_drops_nor_clicks() {
    let said = speech(1, 115.0, 36.0);
    let sharpest = |audio: &[f32]| audio.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
    let steady = [Off, Standard, Strong].map(|level| sharpest(&clean_up(&said, level.is_on(), level)));
    let steady = steady.into_iter().fold(0.0, f32::max);
    let mut enhancer = enhancer(1, Mixer::new().played());
    let mut out = said.clone();
    for (i, frame) in out.as_chunks_mut::<FRAME_SAMPLES>().0.iter_mut().enumerate() {
        // Changes every three seconds, to every combination, each long enough to be heard.
        enhancer.process(frame, i / 150 % 2 == 1, [Off, Standard, Strong, Off, Strong, Standard][i / 300 % 6]);
    }
    println!("sharpest step {:.4} switching, {steady:.4} not", sharpest(&out));
    assert!(sharpest(&out) < steady * 1.5, "clicked: {} against {steady}", sharpest(&out));
    // Never a hole: wherever there's speech there's sound.
    for (i, (said, out)) in
        said.as_chunks::<{ 4 * FRAME_SAMPLES }>().0.iter().zip(out.as_chunks::<{ 4 * FRAME_SAMPLES }>().0).enumerate()
    {
        if power(said).sqrt() > 0.05 {
            assert!(db(power(out) / power(said)) > -12.0, "nothing at {} ms", i * 80);
        }
    }
}

/// Switching noise suppression on while you talk. New to it, your voice is all it has heard, and
/// some of that it takes for noise, so it learns unheard first.
#[test]
fn switching_on_while_you_talk_doesnt_muffle_you() {
    let said = speech(1, 115.0, 8.0);
    let part = |audio: &[f32], frame: usize| power(&audio[frame * FRAME_SAMPLES..(frame + 10) * FRAME_SAMPLES]);
    for level in [Standard, Strong] {
        let always = clean_up(&said, false, level);
        let mut dips: Vec<f64> = Vec::new();
        // From every loud moment, the next three seconds in steps of 200 ms, against having had it
        // on all along. Strong is late by more, so what's heard first can't be compared.
        for at in (60..240).step_by(5).filter(|&at| part(&said, at).sqrt() > 0.05) {
            let mut enhancer = enhancer(1, Mixer::new().played());
            let mut out = said.clone();
            for (i, frame) in out.as_chunks_mut::<FRAME_SAMPLES>().0.iter_mut().enumerate().take(at + 160) {
                enhancer.process(frame, false, if i >= at { level } else { Off });
            }
            let loud = (at..at + 150).step_by(10).filter(|&from| part(&always, from).sqrt() > 0.05);
            dips.extend(loud.map(|from| db(part(&out, from) / part(&always, from))));
        }
        dips.sort_by(f64::total_cmp);
        let (worst, tenth) = (dips[0], dips[dips.len() / 10]);
        println!("{level:?} switched on while talking: {worst:+.1} dB at worst, a tenth below {tenth:+.1} dB");
        assert!(worst > -6.0 && tenth > -2.0, "{level:?}: your voice dipped {worst:+.1} dB, a tenth {tenth:+.1} dB");
    }
}

/// Unmuting opens the microphone anew, and what's said first is said to a model that has heard
/// nothing yet. It's heard at once all the same: that's still far better than a standard that
/// has heard nothing.
#[test]
fn strong_is_good_from_the_first_word() {
    const LEN: usize = SECOND / 2;
    // How loud each 10 ms is, in each part of a voice's range.
    let shape = |audio: &[f32]| -> Vec<f64> {
        let part = |(low, high)| band(audio, low, high);
        let parts = [(100.0, 500.0), (500.0, 2000.0), (2000.0, 5000.0), (5000.0, 12_000.0)].map(part);
        parts.iter().flat_map(|part| part.as_chunks::<480>().0).map(|b| power(b).sqrt()).collect()
    };
    let likeness = |said: &[f32], out: &[f32]| {
        let (said, out) = (shape(said), shape(out));
        let apart: f64 = said.iter().zip(&out).map(|(a, b)| (a - b).powi(2)).sum();
        db(said.iter().map(|a| a * a).sum::<f64>() / apart)
    };
    in_parallel(&["fan", "typing"], |&what| {
        let noise = if what == "fan" { fan(3, 0.02, 8.0) } else { typing(4, 0.15, 8.0) };
        let mut found = [Vec::new(), Vec::new(), Vec::new()];
        for said in [speech(1, 115.0, 8.0), speech(2, 210.0, 8.0)] {
            let mic = add(&said, &noise);
            let starts = (2 * SECOND..7 * SECOND).step_by(37 * 480);
            for at in starts.filter(|&at| power(&said[at..at + LEN]).sqrt() > 0.03) {
                // Opened this much earlier.
                let cases = [(Standard, 0, 810), (Strong, 0, 1440), (Strong, 3 * SECOND / 2, 1440)];
                for (found, (level, before, late)) in found.iter_mut().zip(cases) {
                    let out = clean_up(&mic[at - before..at + LEN + late], false, level);
                    found.push(likeness(&said[at..at + LEN], &out[before + late..]));
                }
            }
        }
        let [standard, strong, warm] = found.map(|mut found| {
            found.sort_by(f64::total_cmp);
            found[found.len() / 2]
        });
        println!(
            "first half second over {what}: {standard:.1} dB like the voice, strong {strong:.1}, or {warm:.1} warm"
        );
        assert!(strong > standard + 3.0, "over {what}: {standard:.1} dB, strong {strong:.1} dB");
    });
}

/// How long processing holds audio back, by finding a voice in what comes out.
#[test]
fn processing_adds_little_delay() {
    let said = speech(1, 115.0, 6.0);
    for (echo_cancellation, noise_suppression, most) in [
        (false, Off, 0.0),
        (true, Off, 10.0),
        (false, Standard, 18.0),
        (true, Standard, 28.0),
        (false, Strong, 30.0),
        (true, Strong, 40.0),
    ] {
        let late = delay(&said, &clean_up(&said, echo_cancellation, noise_suppression)) as f64 / 48.0;
        println!("echo cancellation {echo_cancellation}, noise suppression {noise_suppression:?}: {late:.1} ms");
        assert!(late <= most, "{late:.1} ms late, more than {most}");
    }
}

/// Everything a processor sent, decoded to one side's samples.
fn decode(sent: &[Output]) -> Vec<f32> {
    let mut decoder = Decoder::new();
    let mut pcm = Vec::new();
    for output in sent {
        if let Output::Datagram(datagram) = output
            && let Some((_, opus)) = voice::decode_outgoing(datagram)
            && !opus.is_empty()
        {
            pcm.extend(decoder.decode(opus).iter().step_by(2));
        }
    }
    pcm
}

fn sending() -> Controls {
    Controls { transmit: true, echo_cancellation: true, noise_suppression: Standard, ..Controls::default() }
}

/// The whole way: someone else on the speakers doesn't open voice activity, and you do.
#[test]
fn echo_and_noise_dont_open_voice_activity() {
    let packets = |controls: Controls, near: &[f32]| {
        let mut room = Room::new(DeviceSpec::default(), DeviceSpec { rate: 44_100, period: 441, ..Default::default() });
        room.mixer.play_sound(&far_voice(10.0), None);
        let mut processor = Processor::new(VoiceSettings::default(), controls.threshold_db, &room.mixer);
        let mut sent = Vec::new();
        room.run(10.0, near, |samples, _| processor.push(44_100, 1, samples, &controls, &mut |o| sent.push(o)));
        sent.iter().filter(|o| matches!(o, Output::Datagram(_))).count()
    };
    let noise = fan(3, 0.006, 10.0);
    let raw = Controls { echo_cancellation: false, noise_suppression: Off, ..sending() };
    let (off, on) = (packets(raw, &noise), packets(sending(), &noise));
    let talking = packets(sending(), &add(&noise, &speech(1, 115.0, 10.0)));
    println!("packets in 10 s: {off} unprocessed, {on} processed, {talking} when you talk too");
    assert!(off > 400, "the echo and noise should open it unprocessed, but sent {off}");
    assert!(on < 60, "{on} packets of echo and noise sent");
    assert!(talking > 300, "only {talking} packets of speech sent");
}

/// The loudest there is of a voice, and where: the first sample of a frame, after a second or so.
fn loudest(said: &[f32]) -> usize {
    let loud = |frame: &usize| power(&said[(frame - 2) * FRAME_SAMPLES..(frame + 1) * FRAME_SAMPLES]);
    (60..said.len() / FRAME_SAMPLES - 1).max_by(|a, b| loud(a).total_cmp(&loud(b))).unwrap() * FRAME_SAMPLES
}

fn peak(samples: &[f32]) -> f64 {
    samples.iter().fold(0.0f32, |most, s| most.max(s.abs())).into()
}

/// Feeds `audio` (at 48 kHz) to a microphone of another rate, in pieces of up to 10 ms, starting
/// under `before` and going on under `after` from sample `change`, with everything let go of in
/// between if `gap`. It's cleaned up this much, or not at all. Returns what's sent before it and after it.
fn across(
    (rate, level): (u32, NoiseSuppression),
    audio: &[f32],
    change: usize,
    before: Controls,
    gap: bool,
    after: Controls,
) -> (Vec<Output>, Vec<Output>) {
    let step = f64::from(rate) / 48_000.0;
    let heard: Vec<f32> = (0..(audio.len() as f64 * step) as usize)
        .map(|i| {
            let at = i as f64 / step;
            let (a, b) = (audio[at as usize], audio[(at as usize + 1).min(audio.len() - 1)]);
            a + (b - a) * at.fract() as f32
        })
        .collect();
    // The last sample from before it is the last one that's made from anything before it.
    let change = ((change as f64 * step).ceil() as usize).min(heard.len());
    let mixer = Mixer::new();
    let mut processor = Processor::new(VoiceSettings::default(), -80.0, &mixer);
    // There from the start, on or off, as when a device opens.
    processor.set_enhancer(enhancer(1, mixer.played()));
    let mut send = |audio: &[f32], controls: Controls| {
        let cleaned = Controls { echo_cancellation: level.is_on(), noise_suppression: level, ..controls };
        let controls = Controls { threshold_db: -80.0, ..cleaned };
        let mut sent = Vec::new();
        for piece in audio.chunks(rate as usize / 100) {
            processor.push(rate, 1, piece, &controls, &mut |o| sent.push(o));
        }
        if gap {
            processor.close(&mut |o| sent.push(o));
        }
        sent
    };
    let before = send(&heard[..change], before);
    (before, send(&heard[change..], after))
}

/// Every device rate, without cleaning up and with either level of it.
fn microphones() -> impl Iterator<Item = (u32, NoiseSuppression)> {
    [48_000, 44_100, 16_000, 96_000].into_iter().flat_map(|rate| [Off, Standard, Strong].map(|level| (rate, level)))
}

/// Unmuting, ending a test or pressing push-to-talk while the microphone was already open sends
/// nothing from before: not from the frame it happens in, nor from what's still being processed.
#[test]
fn nothing_from_before_is_sent() {
    let said = speech(1, 115.0, 3.0);
    let on = Controls { push_to_talk: true, ..sending() };
    let ptt = Controls { mode: TransmitMode::PushToTalk, ..on };
    let changes = [
        ("unmuting", Controls { transmit: false, ..on }, false, on),
        ("unmuting, push-to-talk held", Controls { transmit: false, ..ptt }, false, ptt),
        ("ending a test", Controls { monitor: true, ..on }, false, on),
        ("pressing push-to-talk", Controls { push_to_talk: false, ..ptt }, false, ptt),
        ("letting go of it for a moment", ptt, true, ptt),
        ("muting for a moment", on, true, on),
    ];
    in_parallel(&changes, |&(what, before, gap, after)| {
        for microphone in microphones() {
            let mut worst = f64::MIN;
            // At the start of a frame, and part of the way into one. From the loudest moment, and
            // after no more than a piece of a frame since the microphone opened.
            for into in [0, 100, 480, 959] {
                let change = loudest(&said) + into;
                for from in [change - 60 * FRAME_SAMPLES, change - into.max(480)] {
                    let mut audio = said[from..change].to_vec();
                    audio.resize(audio.len() + 25 * FRAME_SAMPLES, 0.0);
                    let (early, late) = across(microphone, &audio, change - from, before, gap, after);
                    assert!(gap || decode(&early).is_empty(), "sent before {what}");
                    worst = worst.max(2.0 * db(peak(&decode(&late)).max(1e-6) / peak(&said)));
                    // And talking afterwards does go out.
                    audio.truncate(change - from);
                    audio.extend(&said[change - SECOND / 2..change]);
                    let (_, late) = across(microphone, &audio, change - from, before, gap, after);
                    assert!(power(&decode(&late)) > 1e-4, "{what}, {microphone:?}: nothing sent after");
                }
            }
            println!("{what}, {microphone:?}: what was said before is {worst:.0} dB");
            // Without cleaning up there's nothing to ring on.
            let most = if microphone.1.is_on() { -38.0 } else { -70.0 };
            assert!(worst < most, "{what}, {microphone:?}: what was said before is sent at {worst:.0} dB");
        }
    });
}

/// Muting, starting a test or letting go of push-to-talk stops everything at once, wherever it is.
#[test]
fn nothing_more_is_sent_after_letting_go() {
    let on = Controls { push_to_talk: true, ..sending() };
    let ptt = Controls { mode: TransmitMode::PushToTalk, ..on };
    let said = speech(1, 115.0, 3.0);
    for (on, off) in [
        (ptt, Controls { push_to_talk: false, ..ptt }),
        (on, Controls { transmit: false, ..on }),
        (on, Controls { monitor: true, ..on }),
    ] {
        for microphone in microphones() {
            for into in [0, 100, 959] {
                let (before, after) = across(microphone, &said, loudest(&said) + into, on, false, off);
                assert!(before.len() > 30, "{microphone:?}: only {} before", before.len());
                let sent: Vec<_> = after.iter().filter(|o| !matches!(o, Output::Level { .. })).collect();
                let [Output::Datagram(end), Output::Speaking(false)] = sent[..] else {
                    panic!("{microphone:?}: {sent:?}");
                };
                assert!(voice::decode_outgoing(end).unwrap().1.is_empty(), "{microphone:?}: sound after");
            }
        }
    }
}

/// Each press starts the encoder afresh, but whoever listens goes on with the same decoder. Said
/// quietly after something loud, it's still heard quietly.
#[test]
fn a_quiet_start_after_a_loud_end_is_heard_quietly() {
    let held = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, ..sending() };
    let said = speech(1, 115.0, 3.0);
    let quiet: Vec<f32> = speech(2, 210.0, 3.0).iter().map(|s| s * 0.05).collect();
    let mut worst = f64::MIN;
    for end in 60..100 {
        let change = end * FRAME_SAMPLES;
        let audio = [&said[..change], &quiet[change - 20 * FRAME_SAMPLES..change]].concat();
        let (before, after) = across((48_000, Off), &audio, change, held, true, held);
        // Their decoder finishes the last packet first.
        let starts = decode(&before).len() + 480;
        let heard = decode(&[before, after].concat());
        worst = worst.max(2.0 * db(peak(&heard[starts..]) / peak(&quiet)));
    }
    println!("at most {worst:.1} dB louder than it was said");
    assert!(worst < 4.0, "{worst:.1} dB louder than it was said");
}

/// How much of what's said is lost around a press and a release, with each combination of
/// switches. What the device itself holds comes on top.
#[test]
fn little_is_lost_at_a_press_and_a_release() {
    let held = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, ..sending() };
    let up = Controls { push_to_talk: false, ..held };
    let said = speech(2, 210.0, 3.0);
    let ms = |samples: usize| samples as f64 / 48.0;
    for (echo, noise, most) in [
        (false, Off, 3.0),
        (true, Off, 20.0),
        (false, Standard, 22.0),
        (true, Standard, 37.0),
        (false, Strong, 44.0),
        (true, Strong, 60.0),
    ] {
        // How late sound comes out, the encoder's own delay included.
        let late = delay(&said, &clean_up(&said, echo, noise)) + 312;
        let mut worst = (0, 0);
        for into in [0, 100, 480, 959] {
            let (press, release) = (60 * FRAME_SAMPLES + into, 100 * FRAME_SAMPLES + into);
            let run = |before: Controls, after: Controls| {
                let mixer = Mixer::new();
                let mut p = Processor::new(VoiceSettings::default(), -80.0, &mixer);
                p.set_enhancer(enhancer(1, mixer.played()));
                let mut sent = Vec::new();
                let mut packets = Vec::new();
                for (audio, controls) in
                    [(&said[..press], before), (&said[press..release], held), (&said[release..], after)]
                {
                    let controls = Controls { echo_cancellation: echo, noise_suppression: noise, ..controls };
                    for piece in audio.chunks(480) {
                        p.push(48_000, 1, piece, &controls, &mut |o| sent.push(o));
                    }
                    packets.push(decode(&sent).len());
                }
                (decode(&sent), packets)
            };
            let (all, _) = run(held, held);
            let (sent, packets) = run(up, up);
            assert_eq!(packets[0], 0);
            // It ends with the last whole frame before the release.
            let end = 100 * FRAME_SAMPLES;
            let start = end - sent.len();
            let same = |i: usize| {
                let (a, b) = (&all[start + i..start + i + 96], &sent[i..i + 96]);
                db(power(b) / power(a).max(1e-9)) > -3.0
            };
            // As loud as when it's held all along.
            let whole = (0..sent.len() - 960).find(|&i| (0..480).step_by(48).all(|on| same(i + on))).unwrap();
            worst.0 = worst.0.max((start + whole).saturating_sub(press + late));
            worst.1 = worst.1.max(release - (end - late));
        }
        let (press, release) = (ms(worst.0), ms(worst.1));
        println!("echo {echo}, noise {noise:?}: up to {press:.1} ms lost at a press, {release:.1} ms at a release");
        assert!(press < most, "echo {echo}, noise {noise:?}: {press:.1} ms lost at a press");
    }
}

/// Echo cancellation going on or off changes how old the sound is that noise suppression is still
/// holding. Whenever it does around a press, nothing from before the press is left.
#[test]
fn switching_around_a_press_lets_nothing_through() {
    let said = speech(1, 115.0, 3.0);
    let press = loudest(&said);
    let blocks = 480;
    // Echo cancellation runs unheard for 30 blocks first, and strong for 100.
    let mut cases = Vec::new();
    for at in -7..=7 {
        for level in [Standard, Strong] {
            cases.extend([("echo off", level, at), ("echo on", level, at - 30), ("noise off", level, at)]);
        }
        cases.extend([("strong off", Strong, at), ("strong on", Strong, at - 100)]);
    }
    in_parallel(&cases.chunks(12).collect::<Vec<_>>(), |cases| {
        for &(what, level, at) in *cases {
            let mut enhancer = enhancer(1, Mixer::new().played());
            for block in -118i64..20 {
                let switched = block >= at;
                let (echo, noise) = match what {
                    "echo off" => (!switched, level),
                    "echo on" => (switched, level),
                    "strong off" => (true, if switched { Standard } else { Strong }),
                    "strong on" => (true, if switched { Strong } else { Standard }),
                    _ => (true, if switched { Off } else { level }),
                };
                let from = (press as i64 + block * blocks) as usize;
                let mut audio = if block < 0 { said[from..from + 480].to_vec() } else { vec![0.0; 480] };
                let reach = enhancer.process(&mut audio, echo, noise) as i64;
                // The part of it that's all from after the press.
                let whole = (reach - block * blocks).clamp(0, blocks) as usize;
                let left = 2.0 * db(peak(&audio[whole..]).max(1e-6) / peak(&said));
                assert!(
                    left < -38.0,
                    "{what} {at} blocks after the press, {level:?}: {left:.0} dB left in block {block}"
                );
            }
        }
    });
}

/// Without clean-up, what's said the moment you press the key goes out at once.
#[test]
fn push_to_talk_adds_no_delay_of_its_own() {
    let held = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, ..sending() };
    let up = Controls { push_to_talk: false, ..held };
    let tone: Vec<f32> = (0..3 * SECOND).map(|i| 0.3 * (i as f32 * 0.06).sin()).collect();
    for into in [0, 100, 480, 900] {
        let press = 50 * FRAME_SAMPLES + into;
        let (_, sent) = across((48_000, Off), &tone, press, up, false, held);
        let sent = decode(&sent);
        assert_eq!(sent.len(), tone.len() - 50 * FRAME_SAMPLES, "from the frame it's pressed in");
        // The rest of the frame it's pressed in, less a fade, then all of it.
        let starts = into + 312 + 96;
        let level = db(power(&sent[starts..starts + 960]) / power(&tone));
        assert!(level.abs() < 1.5, "{into} samples into a frame: {level:.1} dB in the first 20 ms");
    }
}

/// Hearing yourself in the microphone test: on the speakers, and nowhere else.
#[test]
fn hearing_yourself_stays_here() {
    let mut mixer = Mixer::new();
    let mut processor = Processor::new(VoiceSettings::default(), -50.0, &mixer);
    let mut controls = Controls { transmit: false, monitor: true, hear: true, ..sending() };
    let said = speech(1, 115.0, 6.0);
    let (mut out, mut played) = (Vec::new(), Vec::new());
    let mut tick = vec![0.0; TICK_LEN];
    for frame in said.as_chunks::<FRAME_SAMPLES>().0 {
        processor.push(48_000, 1, frame, &controls, &mut |o| out.push(o));
        mixer.render(&mut tick);
        played.extend(tick.iter().step_by(2));
    }
    assert!(out.iter().all(|o| matches!(o, Output::Level { .. })), "only levels, nothing to send");
    let level = db(power(&played) / power(&said));
    assert!(level > -6.0, "you should hear yourself, but at {level:.1} dB");

    controls.hear = false;
    mixer.clear_heard();
    for frame in said.as_chunks::<FRAME_SAMPLES>().0.iter().take(50) {
        processor.push(48_000, 1, frame, &controls, &mut |_| {});
        mixer.render(&mut tick);
        assert!(tick.iter().all(|&s| s == 0.0), "still hearing yourself");
    }
}

/// Hearing yourself through speakers makes a loop. With echo cancellation it doesn't howl.
#[test]
fn hearing_yourself_on_speakers_doesnt_howl() {
    let run = |echo_cancellation| {
        let mut room = Room::new(DeviceSpec::default(), DeviceSpec::default());
        room.echo = 1.6;
        let mut processor = Processor::new(VoiceSettings::default(), -50.0, &room.mixer);
        let controls = Controls { transmit: false, monitor: true, hear: true, echo_cancellation, ..sending() };
        // Said for the first five seconds, then silence.
        let said = speech(1, 115.0, 5.0);
        let mut mic = Vec::new();
        room.run(12.0, &said, |samples, _| {
            mic.extend_from_slice(samples);
            processor.push(48_000, 1, samples, &controls, &mut |_| {});
        });
        db(power(&mic[9 * SECOND..]))
    };
    let (on, off) = (run(true), run(false));
    println!("four seconds after you stop: {on:.0} dBFS with echo cancellation, {off:.0} without");
    assert!(on < -60.0, "still {on:.0} dBFS");
}

/// Moving to another microphone, of another rate and shape, mid-call.
#[test]
fn a_new_microphone_starts_clean() {
    let mixer = Mixer::new();
    let mut processor = Processor::new(VoiceSettings::default(), -50.0, &mixer);
    processor.set_enhancer(enhancer(1, mixer.played()));
    let controls =
        Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, noise_suppression: Strong, ..sending() };
    let said = speech(1, 115.0, 4.0);
    let mut sent = Vec::new();
    processor.push(48_000, 1, &said, &controls, &mut |o| sent.push(o));
    let before = sent.len();
    let mut slower = Vec::new();
    Resampler::new(48_000, 44_100).process(&said, &mut slower);
    let stereo: Vec<f32> = slower.iter().flat_map(|&s| [s, s]).collect();
    // Standard, until strong has been loaded for this one.
    let (first, rest) = stereo.split_at(stereo.len() / 8 * 2);
    processor.push(44_100, 2, first, &controls, &mut |o| sent.push(o));
    assert!(processor.take_idle_strong().is_some(), "the last one's is kept, to be dropped elsewhere");
    assert!(processor.take_idle_strong().is_none());
    assert!(processor.set_strong(strong::Strong::load(2).unwrap().offline()).is_none());
    processor.push(44_100, 2, rest, &controls, &mut |o| sent.push(o));
    let after = decode(&sent[before..]);
    let level = db(power(&after) / power(&said));
    assert!(level.abs() < 3.0, "the new microphone came out {level:+.1} dB");
}

/// What it costs, per 20 ms frame. Run on its own, optimised, with nothing else busy.
#[test]
#[ignore = "a measurement, not a check"]
fn cost() {
    let noisy = add(&speech(1, 115.0, 20.0), &fan(3, 0.01, 20.0));
    let played = far_voice(20.0);
    for channels in [1, 2] {
        let mic: Vec<f32> = noisy.iter().flat_map(|&s| std::iter::repeat_n(s, channels)).collect();
        for (what, on) in [
            ("neither", (false, Off)),
            ("echo", (true, Off)),
            ("standard", (false, Standard)),
            ("echo and standard", (true, Standard)),
            ("strong", (false, Strong)),
            ("echo and strong", (true, Strong)),
        ] {
            let ring = Mixer::new().played();
            let started = std::time::Instant::now();
            let mut enhancer = Enhancer::new(channels, ring.clone());
            let made = started.elapsed();
            let started = std::time::Instant::now();
            if on.1 == Strong {
                assert!(enhancer.set_strong(strong::Strong::load(channels).unwrap().offline()).is_none());
            }
            let loaded = started.elapsed();
            let mut times: Vec<f64> = Vec::new();
            let mut frame = Vec::new();
            for (mic, played) in mic.chunks_exact(FRAME_SAMPLES * channels).zip(played.as_chunks::<TICK_LEN>().0) {
                ring.push(played);
                frame.clear();
                frame.extend_from_slice(mic);
                let started = std::time::Instant::now();
                enhancer.process(&mut frame, on.0, on.1);
                times.push(started.elapsed().as_secs_f64() * 1e6);
            }
            let first = times[0];
            times.sort_by(f64::total_cmp);
            println!(
                "{channels} ch, {what}: median {:.0} us, 99% {:.0} us, most {:.0} us per 20 ms ({:.2}% of a core); first frame {first:.0} us, made in {made:.1?}, strong loaded in {loaded:.1?}",
                times[times.len() / 2],
                times[times.len() * 99 / 100],
                times[times.len() - 1],
                times.iter().sum::<f64>() / times.len() as f64 / 200.0,
            );
        }
    }
}
