//! The desktop microphone's way from the device to packets: [`Processor`], and since when you've
//! allowed sending (or recording), to be matched with when the device captured each chunk.

use std::time::{Duration, Instant};

use crate::capture::{Controls, Output, Processor, Takes};

pub struct Microphone {
    pub processor: Processor,
    /// Since when what's captured has been going there, unless that's nowhere.
    since: Option<Instant>,
    takes: Takes,
    /// Nothing captured before then goes to a call.
    quiet_until: Option<Instant>,
}

impl Microphone {
    pub fn new(processor: Processor) -> Self {
        Self { processor, since: None, takes: Takes::Nothing, quiet_until: None }
    }

    /// The controls changed at `at`. If nothing may be sent any more, that goes for whatever is
    /// on its way too, and a talk burst ends right away.
    pub fn changed(&mut self, controls: &Controls, at: Instant, out: &mut impl FnMut(Output)) {
        let takes = controls.takes();
        if takes != self.takes || takes == Takes::Nothing {
            self.since = None;
            self.processor.close(out);
        }
        self.takes = takes;
        let from = self.quiet_until.filter(|_| takes == Takes::Call).map_or(at, |quiet| quiet.max(at));
        if takes != Takes::Nothing {
            self.since.get_or_insert(from);
        }
    }

    /// Whatever is allowed from now on, nothing captured before `until` goes to a call.
    pub fn quiet_until(&mut self, until: Instant) {
        self.quiet_until = Some(until);
    }

    /// Sound the device handed over at `now`, its first sample captured `age` before that.
    pub fn captured(
        &mut self,
        (now, age): (Instant, Duration),
        (rate, channels): (u32, usize),
        samples: &[f32],
        controls: &Controls,
        out: &mut impl FnMut(Output),
    ) {
        let len = samples.len() / channels;
        let refused = self.since.map_or(len, |since| {
            // Quiet for a while yet, or since a while ago.
            let ahead = since.saturating_duration_since(now);
            let before = (age + ahead).saturating_sub(now.saturating_duration_since(since));
            ((before.as_secs_f64() * f64::from(rate)).ceil() as usize).min(len)
        });
        self.processor.push_captured((rate, channels), samples, refused, controls, out);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use cpal::{InputStreamTimestamp, StreamInstant};
    use fireside_proto::{VoiceSettings, voice};

    use super::*;
    use crate::capture::Record;
    use crate::codec::Decoder;
    use crate::device::captured_ago;
    use crate::enhance::Enhancer;
    use crate::mixer::Mixer;
    use crate::voice_message::{MAX_BYTES, QUIET_AFTER, Recorder};
    use crate::{NoiseSuppression, SAMPLE_RATE, TransmitMode};
    use crate::{strong, support};

    const HELD: Controls = Controls {
        mode: TransmitMode::PushToTalk,
        threshold_db: -120.0,
        push_to_talk: true,
        transmit: true,
        monitor: false,
        hear: false,
        record: Record::Off,
        echo_cancellation: false,
        noise_suppression: NoiseSuppression::Off,
        codec: VoiceSettings { codec: fireside_proto::VoiceCodec::OpusVoice, bitrate: 64_000 },
        input_gain: 1.0,
    };
    const RELEASED: Controls = Controls { push_to_talk: false, ..HELD };

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn microphone(channels: usize) -> Microphone {
        let mixer = Mixer::new();
        let mut processor = Processor::new(HELD.codec, HELD.threshold_db, &mixer);
        ready(&mut processor, channels);
        Microphone::new(processor)
    }

    /// Everything a stream starts with.
    fn ready(processor: &mut Processor, channels: usize) {
        processor.set_enhancer(Enhancer::new(channels, Mixer::new().played()));
        assert!(processor.set_strong(strong::tests::ready(channels)).is_none());
    }

    /// How long [`voice_at`] takes to go round, in samples at 48 kHz.
    const ROUND: usize = 6 * 48_000;

    /// Someone talking without a pause, going round: this is at sample `i` of a microphone at
    /// `rate`.
    fn voice_at(i: u64, rate: u32) -> f32 {
        static SAID: LazyLock<Vec<f32>> = LazyLock::new(|| support::babble(1, 115.0, 6.0));
        let at = i as f64 * 48_000.0 / f64::from(rate);
        let (a, b) = (SAID[at as usize % SAID.len()], SAID[(at as usize + 1) % SAID.len()]);
        a + (b - a) * at.fract() as f32
    }

    /// `samples` without what's below about 300 Hz.
    fn speech_band(samples: &mut [f32]) {
        for _ in 0..4 {
            let (mut last, mut kept) = (0.0, 0.0);
            for s in &mut *samples {
                kept = 0.962 * (kept + *s - last);
                last = std::mem::replace(s, kept);
            }
        }
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0, |peak, s| peak.max(s.abs()))
    }

    /// Hands over 20 ms captured `age` before `now` and returns the packets with sound in them.
    fn hand_over(m: &mut Microphone, now: Instant, age: Duration, controls: &Controls) -> usize {
        let sound: Vec<f32> = (0..960).map(|i| voice_at(i, 48_000)).collect();
        let mut packets = 0;
        m.captured((now, age), (48_000, 1), &sound, controls, &mut |output| {
            if let Output::Datagram(d) = output {
                packets += usize::from(voice::decode_outgoing(&d).is_some_and(|(_, opus)| !opus.is_empty()));
            }
        });
        packets
    }

    /// Chunks can come very late. What counts is when they were captured.
    #[test]
    fn a_late_chunk_from_before_the_press_is_refused() {
        let start = Instant::now();
        let mut m = microphone(1);
        m.changed(&RELEASED, start, &mut |_| {});
        m.changed(&HELD, start + ms(1000), &mut |_| {});
        // Handed over 550 ms after the press.
        let now = start + ms(1550);
        assert_eq!(hand_over(&mut m, now, ms(600), &HELD), 0);
        assert_eq!(hand_over(&mut m, now, ms(570), &HELD), 0, "up to the press exactly");
        assert_eq!(hand_over(&mut m, now, ms(560), &HELD), 1, "half of it is from after");
        assert_eq!(hand_over(&mut m, now, ms(540), &HELD), 1);
    }

    /// The system stalls while a chunk is handed over, and the key is pressed meanwhile.
    #[test]
    fn a_press_during_a_stall_lets_nothing_older_through() {
        let start = Instant::now();
        let at = StreamInstant::from_millis;
        // Captured from 0 to 20 ms, and stuck after it was stamped, for a bit or for long, or before.
        for (stamped, pressed, taken) in [(20, 25, 50), (20, 100, 2500), (2500, 100, 2500)] {
            let mut m = microphone(1);
            m.changed(&HELD, start + ms(pressed), &mut |_| {});
            let stamp = InputStreamTimestamp { capture: at(0), callback: at(stamped) };
            let age = captured_ago(stamp, Some(at(taken)), 960, 48_000);
            assert_eq!(hand_over(&mut m, start + ms(taken), age, &HELD), 0, "stamped at {stamped}");
        }
    }

    /// With no telling how old sound is, it waits until it's surely from after the press.
    #[test]
    fn a_device_that_hides_its_delay_isnt_silenced_for_good() {
        let start = Instant::now();
        let mut m = microphone(1);
        m.changed(&HELD, start, &mut |_| {});
        let sent: Vec<usize> = (0..150)
            .map(|i| {
                let now = StreamInstant::from_millis(1_000_000 + 20 * i);
                let stamp = InputStreamTimestamp { capture: StreamInstant::ZERO, callback: now };
                hand_over(&mut m, start + ms(20 * i), captured_ago(stamp, Some(now), 960, 48_000), &HELD)
            })
            .collect();
        assert!(sent[..=100].iter().all(|&n| n == 0) && sent[103..].iter().all(|&n| n == 1), "{sent:?}");
    }

    #[test]
    fn letting_go_stops_everything_at_once() {
        let start = Instant::now();
        let cleaned = |noise_suppression| Controls { echo_cancellation: true, noise_suppression, ..HELD };
        for held in [HELD, cleaned(NoiseSuppression::Standard), cleaned(NoiseSuppression::Strong)] {
            let released = Controls { push_to_talk: false, ..held };
            let mut m = microphone(1);
            // It has been open for a while.
            (0..80).for_each(|i| assert_eq!(hand_over(&mut m, start, ms(2000 - 20 * i), &released), 0));
            m.changed(&held, start, &mut |_| {});
            // What it's made from goes back up to this far.
            let least = match held.noise_suppression {
                NoiseSuppression::Off => 10,
                NoiseSuppression::Standard => 7,
                NoiseSuppression::Strong => 6,
            };
            let sent: usize = (0..10).map(|i| hand_over(&mut m, start + ms(20 * i + 20), ms(20), &held)).sum();
            assert_eq!(sent, least, "{held:?}");
            let mut ended = Vec::new();
            m.changed(&released, start + ms(200), &mut |output| ended.push(output));
            assert_eq!(ended.len(), 2, "the end of the burst: {ended:?}");
            // Captured well before that, but handed over after.
            assert_eq!(hand_over(&mut m, start + ms(210), ms(150), &released), 0);
            // Pressed again before anything else arrives: still from before.
            m.changed(&held, start + ms(220), &mut |_| {});
            assert_eq!(hand_over(&mut m, start + ms(230), ms(60), &held), 0);
            assert_eq!(hand_over(&mut m, start + ms(230), ms(30), &held), 0, "{held:?}");
        }
    }

    /// The other way round: a recording has nothing you said to a call.
    #[test]
    fn a_recording_has_nothing_from_a_call() {
        let start = Instant::now();
        let recording = Controls { record: Record::On, ..HELD };
        for say_more in [false, true] {
            let mut m = microphone(1);
            m.changed(&HELD, start, &mut |_| {});
            assert_eq!((0..10).map(|i| hand_over(&mut m, start + ms(20 * i + 20), ms(20), &HELD)).sum::<usize>(), 10);
            m.processor.record(Some(Recorder::new(1, MAX_BYTES)));
            m.changed(&recording, start + ms(200), &mut |_| {});
            // Still on its way, then silence.
            assert_eq!(hand_over(&mut m, start + ms(230), ms(50), &recording), 0);
            let sound = if say_more { voice_at } else { |_, _| 0.0 };
            let mut recorded = None;
            let mut out = |output| match output {
                Output::Recorded(recording) => recorded = Some(recording),
                Output::Recording(_) => {}
                other => panic!("{other:?}"),
            };
            for i in 0..20 {
                let chunk: Vec<f32> = (0..960).map(|s| sound(i * 960 + s, 48_000)).collect();
                let now = start + ms(20 * i + 250);
                m.captured((now, ms(20)), (48_000, 1), &chunk, &recording, &mut out);
            }
            m.processor.finish_recording(&mut out);
            let recorded = recorded.unwrap();
            assert!((380..=420).contains(&recorded.ms()), "{} ms", recorded.ms());
            assert_eq!(recorded.loudest_db() > -30.0, say_more, "{} dB", recorded.loudest_db());
        }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) % n
        }

        fn one_in(&mut self, n: u64) -> bool {
            self.below(n) == 0
        }
    }

    /// The controls from a moment on, in microseconds, and how many times sending has been allowed.
    struct Act {
        at: u64,
        controls: Controls,
        times: usize,
    }

    fn acts(random: &mut Random, until: u64, recordings: bool) -> Vec<Act> {
        let mut acts = vec![Act { at: 0, controls: RELEASED, times: 0 }];
        while let Some(&Act { at, mut controls, times }) = acts.last().filter(|act| act.at < until) {
            let was = controls.may_capture();
            match random.below(if recordings { 18 } else { 16 }) {
                // Mutes, tests and recordings don't last, or there'd be little to see.
                _ if (!was && random.one_in(2))
                    && (!controls.transmit || controls.monitor || controls.record != Record::Off) =>
                {
                    (controls.transmit, controls.monitor, controls.record) = (true, false, Record::Off);
                }
                16 | 17 => {
                    controls.record = match controls.record {
                        Record::Off => Record::On,
                        Record::On => Record::Held,
                        Record::Held => Record::Off,
                    }
                }
                0..8 => controls.push_to_talk ^= true,
                8 | 9 => controls.transmit ^= true,
                10 => controls.monitor ^= true,
                11 => {
                    controls.mode = match controls.mode {
                        TransmitMode::PushToTalk => TransmitMode::VoiceActivity,
                        TransmitMode::VoiceActivity => TransmitMode::PushToTalk,
                    }
                }
                12 | 13 => controls.echo_cancellation ^= true,
                _ => {
                    controls.noise_suppression = match controls.noise_suppression {
                        NoiseSuppression::Off => NoiseSuppression::Standard,
                        _ => NoiseSuppression::Off,
                    }
                }
            }
            // Often close together, sometimes too far apart for anything to be left over.
            let gap = if random.one_in(3) { random.below(15_000) } else { random.below(200_000) };
            let times = times + usize::from(controls.may_capture() && !was);
            acts.push(Act { at: at + gap, controls, times });
        }
        acts
    }

    /// One microphone used at random for some seconds, with everything off or with cleaning it up
    /// this much, switched on and off as well. It hears
    /// `forbidden` whenever that may not be sent. What may is silent every other time, so that
    /// anything heard then is from before, and loud the rest, to see that something does get
    /// through. Returns what's sent, by how many times sending had been allowed.
    fn use_at_random(
        seed: u64,
        level: NoiseSuppression,
        recordings: bool,
        forbidden: fn(u64, u32) -> f32,
    ) -> Vec<Vec<Vec<u8>>> {
        const SECONDS: u64 = 4;
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let rate = [48_000, 44_100, 16_000, 96_000][random.below(4) as usize];
        let channels = 1 + random.below(2) as usize;
        let mut acts = acts(&mut random, SECONDS * 1_000_000, recordings);
        for Act { controls, .. } in &mut acts {
            controls.echo_cancellation &= level.is_on();
            // It takes a second for strong to be heard, so half the time it stays on.
            let stays = level == NoiseSuppression::Strong && seed.is_multiple_of(2);
            if controls.noise_suppression.is_on() || stays {
                controls.noise_suppression = level;
            }
        }
        let silent = |act: &Act| act.controls.may_capture() && act.times.is_multiple_of(2);

        let base = Instant::now();
        let mut m = microphone(channels);
        m.processor.record(Some(Recorder::new(1, MAX_BYTES)));
        let mut sent: Vec<Vec<Vec<u8>>> = vec![Vec::new(); acts.last().unwrap().times + 1];
        let (mut done, mut captured, mut handed_over, mut late) = (0, 0u64, 0, 10_000);
        let mut next = acts.iter().enumerate().peekable();
        let mut now = &acts[0];
        while handed_over < SECONDS * 1_000_000 {
            // The next chunk: 1 to 40 ms, some of them very late.
            let len = 1 + random.below(u64::from(rate) / 25);
            late = match random.below(400) {
                0 => 2_500_000,
                1..7 => 600_000,
                _ => (late * 7 + random.below(80_000)) / 8,
            };
            let micros = |samples: u64| samples * 1_000_000 / u64::from(rate);
            let first = micros(captured);
            let stamped = handed_over.max(micros(captured + len) + late);
            // The system may let the callback wait after that.
            handed_over = stamped
                + match random.below(400) {
                    0 => 2_500_000,
                    1..60 => random.below(100_000),
                    _ => random.below(300),
                };
            let mut chunk = Vec::with_capacity(len as usize * channels);
            for i in captured..captured + len {
                while acts.get(done + 1).is_some_and(|act| act.at * u64::from(rate) <= i * 1_000_000) {
                    done += 1;
                }
                let s = match &acts[done] {
                    act if !act.controls.may_capture() || act.controls.record != Record::Off => forbidden(i, rate),
                    act if silent(act) => 0.0,
                    _ => voice_at(i, rate),
                };
                chunk.extend(std::iter::repeat_n(s, channels));
            }
            captured += len;
            // What happened before it was handed over.
            while let Some((_, act)) = next.next_if(|(_, act)| act.at <= handed_over) {
                let was = now.times;
                now = act;
                m.changed(&act.controls, base + Duration::from_micros(act.at), &mut |output| {
                    if let Output::Datagram(d) = output {
                        assert!(voice::decode_outgoing(&d).unwrap().1.is_empty(), "only ends");
                        sent[was].push(Vec::new());
                    }
                });
            }
            if random.one_in(100) {
                // Another device.
                m.processor.stop(&mut |_| {});
                assert!(m.processor.take_idle_strong().is_some(), "kept to be dropped elsewhere");
                ready(&mut m.processor, channels);
            }
            // The device's clock started long before. Sometimes it makes up when it was captured.
            let clock = |at: u64| StreamInstant::from_micros(1_000_000_000 + at);
            let capture = if random.one_in(30) { StreamInstant::ZERO } else { clock(first) };
            let stamp = InputStreamTimestamp { capture, callback: clock(stamped) };
            let age = captured_ago(stamp, Some(clock(handed_over)), len as usize, rate);
            let at = base + Duration::from_micros(handed_over);
            m.captured((at, age), (rate, channels), &chunk, &now.controls, &mut |output| {
                if let Output::Datagram(d) = output {
                    let allowed = now.controls.may_capture() && now.controls.record == Record::Off;
                    assert!(allowed, "sent while it may not be");
                    sent[now.times].push(voice::decode_outgoing(&d).unwrap().1.to_vec());
                }
            });
        }

        sent
    }

    /// The loudest heard while it was silent, in all and of speech; and how many times it was loud,
    /// how many of those came through, and how many times it was silent.
    fn listen(sent: &[Vec<Vec<u8>>]) -> (f32, f32, [usize; 3]) {
        let (mut leaked, mut of_speech, mut counts) = (0.0f32, 0.0f32, [0; 3]);
        for (times, packets) in sent.iter().enumerate() {
            let mut decoder = Decoder::new();
            let mut heard: Vec<f32> = Vec::new();
            for opus in packets.iter().filter(|opus| !opus.is_empty()) {
                heard.extend(decoder.decode(opus).iter().step_by(2));
            }
            if times % 2 == 1 {
                // Long enough for it to have come through.
                if heard.len() > SAMPLE_RATE as usize / 5 {
                    counts[0] += 1;
                    counts[1] += usize::from(peak(&heard) > 0.05);
                }
            } else if !heard.is_empty() {
                counts[2] += 1;
                leaked = leaked.max(peak(&heard));
                speech_band(&mut heard);
                of_speech = of_speech.max(peak(&heard));
            }
        }
        (leaked, of_speech, counts)
    }

    /// The same with voice messages recorded in between: a call gets nothing of them.
    #[test]
    fn a_call_has_nothing_from_recordings() {
        let run = |thread: u64| {
            for seed in (1..=160).filter(|n| n % 4 == thread) {
                let other = |i, rate: u32| voice_at(i + u64::from(rate) / 3, rate);
                let sent = use_at_random(seed, NoiseSuppression::Off, true, voice_at);
                assert!(
                    sent == use_at_random(seed, NoiseSuppression::Off, true, other),
                    "seed {seed}: a recording makes a difference"
                );
            }
        };
        std::thread::scope(|s| (0..4).for_each(|thread| drop(s.spawn(move || run(thread)))));
    }

    /// With cleaning up, whose filters ring on for a while, the call waits until that's over.
    #[test]
    fn a_cleaned_recording_leaves_nothing_behind_for_a_call() {
        for level in [NoiseSuppression::Standard, NoiseSuppression::Strong] {
            let start = Instant::now();
            let held = Controls { echo_cancellation: true, noise_suppression: level, ..HELD };
            let recording = Controls { record: Record::On, ..held };
            let mut m = microphone(1);
            m.processor.record(Some(Recorder::new(1, MAX_BYTES)));
            m.changed(&recording, start, &mut |_| {});
            for i in 0..100 {
                assert_eq!(hand_over(&mut m, start + ms(20 * i + 20), ms(20), &recording), 0);
            }
            m.quiet_until(start + ms(2000) + QUIET_AFTER);
            m.changed(&held, start + ms(2000), &mut |_| {});
            let (mut decoder, mut heard) = (Decoder::new(), Vec::new());
            for i in 100..150 {
                m.captured((start + ms(20 * i + 20), ms(20)), (48_000, 1), &[0.0; 960], &held, &mut |output| {
                    if let Output::Datagram(d) = output {
                        heard.extend_from_slice(decoder.decode(voice::decode_outgoing(&d).unwrap().1));
                    }
                });
            }
            assert!(heard.len() > SAMPLE_RATE as usize, "{level:?}: the call goes on: {}", heard.len());
            assert!(peak(&heard) < 0.001, "{level:?}: {}", peak(&heard));
        }
    }

    /// The whole desktop path, however it's used. Without cleaning up, what's sent is the same to
    /// the last bit whatever was captured while it might not be sent. What was captured the last
    /// time it was allowed is listened for with cleaning up, which leaves a little of both: both
    /// stages have high-pass filters (strong has none), which ring below 150 Hz after a loud sound stops. (Echo
    /// cancellation can't do without: with a microphone that hums it would leave far more echo.)
    /// Cut short, that clicks, which is the most there is of anything higher.
    #[test]
    fn nothing_that_may_not_be_sent_is() {
        let use_and_listen = |seed: u64| {
            let other = |i, rate: u32| voice_at(i + u64::from(rate) / 3, rate);
            assert!(
                use_at_random(seed, NoiseSuppression::Off, false, voice_at)
                    == use_at_random(seed, NoiseSuppression::Off, false, other),
                "seed {seed}: what may not be sent makes a difference"
            );
            [NoiseSuppression::Standard, NoiseSuppression::Strong]
                .map(|level| (seed, level, listen(&use_at_random(seed, level, false, voice_at))))
        };
        let run = |thread: u64| -> Vec<_> { (1..=160).filter(|n| n % 4 == thread).flat_map(use_and_listen).collect() };
        let results: Vec<_> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..4).map(|thread| s.spawn(move || run(thread))).collect();
            threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
        });
        let mut voice: Vec<f32> = (0..ROUND as u64).map(|i| voice_at(i, 48_000)).collect();
        let loudest = peak(&voice);
        speech_band(&mut voice);
        let loudest_speech = peak(&voice[1000..]);
        let mut all = [[0; 3]; 2];
        for (seed, level, (leaked, of_speech, counts)) in results {
            let db = |ratio: f32| 20.0 * ratio.max(1e-6).log10();
            let (leaked, of_speech) = (db(leaked / loudest), db(of_speech / loudest_speech));
            println!("seed {seed}, {level:?}: {leaked:.0} dB heard, {of_speech:.0} dB of speech; {counts:?}");
            assert!(leaked < -24.0 && of_speech < -28.0, "seed {seed}, {level:?}: {leaked:.0} dB, {of_speech:.0} dB");
            let all = &mut all[usize::from(level == NoiseSuppression::Strong)];
            all.iter_mut().zip(counts).for_each(|(all, n)| *all += n);
        }
        for [loud, through, silent] in all {
            println!("{through} of {loud} came through, {silent} silent");
            assert!(loud > 40 && through == loud && silent > 100, "{through} of {loud} came through, {silent} silent");
        }
    }
}
