//! The strong level of noise suppression: DeepFilterNet3 ([`deep_filter_rt`]), a neural network
//! many times the size of RNNoise. It takes out keyboards and other sudden noise, not just steady
//! ones, for about 30 ms of delay and far more work, so [`Pace`] watches whether the computer
//! keeps up.
//!
//! Loading it takes a good part of a second and tens of megabytes, so that happens on a thread of
//! its own (see `engine`). One is kept that never hears anything, and every microphone stream gets
//! a copy of it, which takes next to no time ([`Strong::for_stream`]). Running it allocates a couple of hundred
//! times a block, inside `tract`; see [`crate::enhance`] for why that's put up with.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use deep_filter_rt::tract::{DfParams, DfTract, ReduceMask, RuntimeParams};
use ndarray::{ArrayView2, ArrayViewMut2};

use crate::enhance::BLOCK;

/// The most it turns anything down, in dB. With no limit what it isn't sure is a voice would be
/// gone altogether. This leaves a keyboard or a hiss about as quiet as a quiet room; allowing
/// less makes speech hardly any clearer, and allowing more takes hardly any more of a fan out.
const LIMIT_DB: f32 = 30.0;
/// How far back the sound that comes out can have gone in, in samples: 70 ms, less one.
///
/// Its spectra are of two blocks each, a new one every block. Each block that comes out overlaps
/// two filtered spectra, and the filter mixes five (`df_order`): the one it's for, two before and
/// two after. So the newest is of this block, the oldest that counts five before it, and that one
/// starts another block earlier: six blocks before this one, and the last sample of this one is
/// 479 after its first. What it remembers for longer (its recurrent layers, and averages of how
/// loud each band is) only decides how much of that comes out.
pub(crate) const REACH: u64 = 7 * BLOCK as u64 - 1;
/// How clean a voice has to be, in dB over the noise, to be left as it is. The model works in two
/// stages, and by default skips the second, the filter for what's below 5 kHz, from 20 dB on. But
/// what the first makes of those frequencies is never used otherwise, and it isn't any good: over
/// a faint hiss it took 10 dB off half of what was said. So both stop at the same point.
const CLEAN_DB: f32 = 30.0;
/// How sure it has to be that there's no voice at all, to take out everything: the default.
const NO_VOICE_DB: f32 = -10.0;
/// How late sound comes out, in blocks.
const DELAY: usize = 3;
/// The model takes a quiet voice for noise, all of it, from about 40 dB below full scale down. So
/// it's given a quiet one louder: with peaks around here, which few go over...
const LOUD: f32 = 0.12;
/// ...but raised by this much at most (18 dB). What comes out is turned down again as much. A loud
/// one stays as it is: turned down, it would get lost in a loud fan.
const MOST_RAISED: f32 = 8.0;
/// In 10 ms, how much louder the microphone is taken to be if it was louder than that, and how much
/// quieter if not, in dB. So it settles where one block in six is louder, which a voice moves and
/// the clicks of a keyboard, loud but short, hardly do.
const LOUDER_DB: f32 = 0.5;
const QUIETER_DB: f32 = 0.1;
/// What it's taken to be at first.
const USUAL: f32 = 0.03;
/// The mean square below which a block is as good as silent: -70 dBFS. Just over the model's own
/// idea of that, see [`Voice::process`].
const QUIET: f32 = 1.1e-7;
/// Blocks of that before the model rests.
const REST_AFTER: u32 = 5;
/// The loudest it's given. From 0.9999 on the model logs every block, which has no place in the
/// audio callback.
const LOUDEST: f32 = 0.9999;

/// Whether the computer keeps up with something that has to be done every 10 ms, from how long it
/// took each time.
///
/// Other programs get in the way now and then, and the device's buffer covers for that. What it
/// can't cover for is taking too long most of the time, or more than real time again and again.
#[derive(Debug, Clone, Default)]
pub struct Pace {
    /// The average of about the last second, in ms.
    average: f32,
    /// Grows with every block that took longer than it lasts, and shrinks with every other.
    late: u32,
}

impl Pace {
    /// How long a block lasts, in ms.
    const REAL_TIME: f32 = 10.0;
    /// The most it may take on average. The rest is for everything else there is to do in that
    /// time, and for bad luck.
    const BUSY: f32 = 5.0;
    /// A single one counts as at most this long: it's just as bad for the sound if it's longer.
    const LONGEST: f32 = 20.0;
    const SMOOTHING: f32 = 0.01;
    /// Late blocks make up for this many in time...
    const FORGIVEN_AFTER: u32 = 100;
    /// ...and there may be this many more of them than that.
    const LATE: u32 = 5;

    /// Notes that a block `took` this long. Returns whether it still keeps up.
    pub fn took(&mut self, took: Duration) -> bool {
        let ms = took.as_secs_f32() * 1000.0;
        self.average += (ms.min(Self::LONGEST) - self.average) * Self::SMOOTHING;
        if ms > Self::REAL_TIME {
            self.late += Self::FORGIVEN_AFTER;
        } else {
            self.late = self.late.saturating_sub(1);
        }
        self.keeps_up()
    }

    fn keeps_up(&self) -> bool {
        self.average <= Self::BUSY && self.late <= Self::LATE * Self::FORGIVEN_AFTER
    }
}

/// The model for one channel, and what it's in the middle of.
#[derive(Clone)]
struct Voice {
    model: DfTract,
    /// Quiet blocks in a row.
    quiet: u32,
    /// How loud the microphone is, up to [`LOUD`]: what most blocks peak below.
    loudness: f32,
    /// By how much the blocks still inside were raised, the latest first.
    raised: [f32; DELAY + 1],
}

/// The model for a microphone of one or two channels.
#[derive(Clone)]
pub struct Strong {
    /// One per channel. A single one for both would go by how noisy the left one is for both,
    /// which goes wrong if nothing is plugged in there, and be hardly any faster. And one that's
    /// silent costs next to nothing.
    voices: Vec<Voice>,
    pace: Option<Pace>,
    /// Held while it runs, by it and every copy of it. Copies of a [`DfTract`] go on sharing the
    /// buffers its features are put in, without knowing it, so two at once on different threads
    /// would get in each other's way. In turns they don't: each block fills them anew. There's
    /// only ever one microphone, so nobody waits for this.
    turn: Arc<Mutex<()>>,
}

impl Strong {
    /// Takes up to a second or so.
    pub fn load(channels: usize) -> Result<Box<Self>, String> {
        let params = RuntimeParams::default_with_ch(1)
            .with_mask_reduce(ReduceMask::NONE)
            .with_thresholds(NO_VOICE_DB, CLEAN_DB, CLEAN_DB)
            .with_atten_lim(LIMIT_DB);
        let model = DfTract::new(DfParams::default(), &params).map_err(|e| format!("{e:#}"))?;
        if (model.sr, model.hop_size) != (crate::SAMPLE_RATE as usize, BLOCK) {
            return Err(format!("made for {} Hz in blocks of {}", model.sr, model.hop_size));
        }
        if model.delay() != DELAY * BLOCK {
            return Err(format!("{} samples late", model.delay()));
        }
        // They share what doesn't change.
        let voice = Voice { model, quiet: 0, loudness: USUAL, raised: [1.0; DELAY + 1] };
        Ok(Box::new(Self { voices: vec![voice; channels], pace: Some(Pace::default()), turn: Arc::default() }))
    }

    /// A copy for a stream of one or two channels, going on from what's known about how this
    /// computer keeps up. Of one that hasn't heard anything, or the stream would start with that.
    pub fn for_stream(&self, channels: usize, pace: Pace) -> Box<Self> {
        debug_assert!(self.voices[0].loudness == USUAL, "it has heard something");
        Box::new(Self {
            voices: vec![self.voices[0].clone(); channels],
            pace: self.pace.as_ref().map(|_| pace),
            turn: self.turn.clone(),
        })
    }

    /// How the computer has kept up with it, for the next one. That starts over if it didn't:
    /// another one is only made if it's asked for again.
    pub fn pace(&self) -> Pace {
        self.pace.clone().filter(Pace::keeps_up).unwrap_or_default()
    }

    /// Never gives up for taking too long, for when nobody is waiting: tests and measurements.
    pub fn offline(mut self: Box<Self>) -> Box<Self> {
        self.pace = None;
        self
    }

    pub(crate) fn channels(&self) -> usize {
        self.voices.len()
    }

    /// Whether the clock matters, see [`Self::offline`].
    pub(crate) fn is_timed(&self) -> bool {
        self.pace.is_some()
    }

    /// Notes how long a block took. Returns whether the computer keeps up.
    pub(crate) fn took(&mut self, time: Duration) -> bool {
        self.pace.get_or_insert_default().took(time)
    }

    /// Runs one block, by channel, into `out`. `lost` is what echo cancellation took out of it
    /// that the model should know of: it goes by that too, but none of it comes out. An error
    /// means that it's broken for good.
    pub(crate) fn process(
        &mut self,
        audio: &[[f32; BLOCK]],
        lost: &[[f32; BLOCK]],
        out: &mut [[f32; BLOCK]],
    ) -> Result<(), String> {
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        let voices = AssertUnwindSafe(self.voices.iter_mut().zip(audio.iter().zip(lost)).zip(out));
        // It's a lot of someone else's code, and a panic would take the microphone with it. The
        // model isn't used again after one.
        std::panic::catch_unwind(|| {
            let AssertUnwindSafe(voices) = { voices };
            voices.into_iter().try_for_each(|((voice, (heard, lost)), out)| voice.process(heard, lost, out))
        })
        .unwrap_or_else(|_| Err("it panicked".into()))
    }
}

impl Voice {
    fn process(&mut self, heard: &[f32; BLOCK], lost: &[f32; BLOCK], out: &mut [f32; BLOCK]) -> Result<(), String> {
        let sound = |s: f32| if s.is_finite() { s.clamp(-LOUDEST, LOUDEST) } else { 0.0 };
        let heard = heard.map(sound);
        // As every block is turned down by exactly what it was raised by, that isn't heard.
        let peak = heard.iter().fold(0.0f32, |most, s| most.max(s.abs()));
        let change = if peak > self.loudness { LOUDER_DB } else { -QUIETER_DB };
        self.loudness = (self.loudness * 10f32.powf(change / 20.0)).clamp(LOUD / MOST_RAISED, LOUD);
        self.raised.rotate_right(1);
        // What it goes by, which isn't what comes out. A voice is hardly ever louder down there than
        // elsewhere: what is would be a hum or a knock on the desk, and drown it out.
        let most = lost.iter().fold(0.0f32, |most, s| most.max(s.abs()));
        let share = (peak.max(self.loudness) / most.max(f32::MIN_POSITIVE)).min(1.0);
        let whole: [f32; BLOCK] = std::array::from_fn(|i| sound(heard[i] + lost[i] * share));
        // Never so far that either clips.
        let peak = whole.iter().fold(peak, |most, s| most.max(s.abs()));
        self.raised[0] = (LOUD / self.loudness).min(LOUDEST / peak.max(LOUDEST / MOST_RAISED));
        let heard = heard.map(|s| s * self.raised[0]);
        let whole = whole.map(|s| sound(s * self.raised[0]));
        let limit = 10f32.powf(-LIMIT_DB / 20.0);
        // Once it's been quiet for a while the model stops altogether, with the last it heard
        // still inside, and that would come out whenever it goes on: long after it was said, and
        // maybe after you muted and unmuted. With no attenuation asked for it doesn't stop.
        // Everything goes through it as ever, only the network rests, which is most of the work.
        let power = whole.iter().map(|s| s * s).sum::<f32>() / BLOCK as f32;
        self.quiet = if power < QUIET { self.quiet.saturating_add(1) } else { 0 };
        let rests = self.quiet > REST_AFTER;
        self.model.atten_lim = Some(if rests { 1.0 } else { limit });
        let heard = ArrayView2::from_shape((1, BLOCK), &heard).map_err(|e| e.to_string())?;
        let whole = ArrayView2::from_shape((1, BLOCK), &whole).map_err(|e| e.to_string())?;
        let cleaned = ArrayViewMut2::from_shape((1, BLOCK), &mut out[..]).map_err(|e| e.to_string())?;
        self.model.process_with(whole, Some(heard), true, cleaned).map_err(|e| format!("{e:#}"))?;
        let volume = if rests { limit } else { 1.0 } / self.raised[DELAY];
        out.iter_mut().for_each(|s| *s *= volume);
        if out.iter().all(|s| s.is_finite()) { Ok(()) } else { Err("it came out as no sound at all".into()) }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::LazyLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::support;

    /// One for a stream of this many channels that never gives up. There are a few to copy from,
    /// as copies of the same one run in turns, and tests would wait for each other.
    pub(crate) fn ready(channels: usize) -> Box<Strong> {
        static LOADED: [LazyLock<Mutex<Box<Strong>>>; 8] =
            [const { LazyLock::new(|| Mutex::new(Strong::load(1).unwrap().offline())) }; 8];
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let loaded = &LOADED[NEXT.fetch_add(1, Ordering::Relaxed) % LOADED.len()];
        loaded.lock().unwrap().for_stream(channels, Pace::default())
    }

    fn ms(ms: f32) -> Duration {
        Duration::from_secs_f32(ms / 1000.0)
    }

    /// After how many blocks it no longer keeps up, if that's within a minute.
    fn gives_up(took: impl Fn(usize) -> f32) -> Option<usize> {
        let mut pace = Pace::default();
        (0..6000).find(|&i| !pace.took(ms(took(i))))
    }

    #[test]
    fn a_fast_computer_keeps_up_whatever_gets_in_the_way_now_and_then() {
        assert_eq!(gives_up(|_| 1.0), None);
        assert_eq!(gives_up(|_| 4.5), None, "busy, but in time");
        assert_eq!(gives_up(|i| if i == 500 { 2000.0 } else { 1.0 }), None, "stuck once");
        assert_eq!(gives_up(|i| if i % 200 == 0 { 40.0 } else { 1.0 }), None, "late every two seconds");
        assert_eq!(gives_up(|i| if (300..305).contains(&i) { 15.0 } else { 1.0 }), None, "late for a moment");
        assert_eq!(gives_up(|i| if i % 10 == 0 { 9.0 } else { 2.0 }), None, "slow now and then");
    }

    #[test]
    fn a_slow_computer_gives_up() {
        let within = |blocks: std::ops::Range<usize>, took: &dyn Fn(usize) -> f32| {
            let after = gives_up(took).expect("never gave up");
            assert!(blocks.contains(&after), "after {after} blocks");
        };
        within(3..10, &|_| 12.0);
        within(50..300, &|_| 7.0);
        within(500..800, &|i| if i < 500 { 1.0 } else { 7.0 });
        // Mostly fast, but late five times a second.
        within(50..300, &|i| if i % 20 == 0 { 11.0 } else { 1.0 });
    }

    /// Muting closes the microphone, and each time it's opened there's another copy. With half a
    /// second in between, none of them would ever get as far as giving up by itself.
    #[test]
    fn a_slow_computer_gives_up_however_often_you_mute() {
        let loaded = Strong::load(1).unwrap();
        let mut pace = Pace::default();
        let streams = (1..20).find(|_| {
            let mut strong = loaded.for_stream(1, pace.clone());
            let gave_up = (0..50).any(|_| !strong.took(ms(7.0)));
            pace = strong.pace();
            gave_up
        });
        assert_eq!(streams, Some(3));
        assert_eq!(pace.late, 0, "asked for again, it gets another chance");
        assert_eq!(pace.average, 0.0);
    }

    /// Echo cancellation is off.
    const NOTHING: [[f32; BLOCK]; 2] = [[0.0; BLOCK]; 2];

    /// Runs blocks through one channel.
    fn run(strong: &mut Strong, blocks: impl IntoIterator<Item = [f32; BLOCK]>) -> Vec<f32> {
        let mut out = Vec::new();
        for block in blocks {
            let mut cleaned = [[0.0; BLOCK]];
            strong.process(&[block], &NOTHING, &mut cleaned).unwrap();
            out.extend(cleaned[0]);
        }
        out
    }

    /// Someone talking without a pause, block by block.
    fn sound(block: usize) -> [f32; BLOCK] {
        static SAID: LazyLock<Vec<f32>> = LazyLock::new(|| support::babble(1, 115.0, 8.0));
        let said = SAID.as_chunks::<BLOCK>().0;
        said[block % said.len()]
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0, |peak, s| peak.max(s.abs()))
    }

    /// What comes out is a sum of what went in, weighed by what the network makes of it. So with
    /// the network hearing the same both times, and only what's weighed different in one block,
    /// what differs in the output is what that block reaches.
    #[test]
    fn reaches_as_far_back_as_it_says() {
        const CHANGED: usize = 150;
        // Both loaded here, as this goes around taking turns with copies.
        let mut model = Strong::load(1).unwrap().voices.remove(0).model;
        let mut other = Strong::load(1).unwrap().voices.remove(0).model;
        let mut noise = 1u32;
        let (mut first, mut last) = (None, 0);
        for block in 0..CHANGED + 20 {
            // Noisy enough for both stages of the model to have something to do.
            let heard = sound(block).map(|s| {
                noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                s + 0.05 * ((noise >> 8) as f32 / (1 << 24) as f32 - 0.5)
            });
            let changed = if block == CHANGED { heard.map(|s| -s) } else { heard };
            let mut outs = [[0.0; BLOCK]; 2];
            for ((model, apply), out) in [(&mut model, &heard), (&mut other, &changed)].into_iter().zip(&mut outs) {
                let view = |s| ArrayView2::from_shape((1, BLOCK), s).unwrap();
                let out = ArrayViewMut2::from_shape((1, BLOCK), &mut out[..]).unwrap();
                model.process_with(view(heard.as_slice()), Some(view(apply.as_slice())), true, out).unwrap();
            }
            for i in (0..BLOCK).filter(|&i| outs[0][i] != outs[1][i]) {
                let at = block * BLOCK + i;
                first.get_or_insert(at);
                last = at;
            }
        }
        let since = last - CHANGED * BLOCK;
        println!("one block makes a difference from {:?} to {since} samples on", first.map(|f| f - CHANGED * BLOCK));
        assert!(since <= REACH as usize, "{since}");
        // The window fades to nothing at the ends.
        assert!(since > REACH as usize - BLOCK / 4, "{since}: it could be less");
    }

    /// And the whole of it: in digital silence nothing is left by then.
    #[test]
    fn nothing_is_left_after_that() {
        for warm in [20, 21, 100] {
            let mut strong = ready(1);
            run(&mut strong, (0..warm).map(sound));
            let out = run(&mut strong, std::iter::repeat_n([0.0; BLOCK], 60));
            // The end of what was said is still on its way.
            assert!(peak(&out[..DELAY * BLOCK]) > 0.005);
            assert_eq!(peak(&out[REACH as usize + 1 - BLOCK..]), 0.0);
        }
    }

    /// The model stops after five quiet blocks. Whatever it had inside then mustn't wait there
    /// for the next sound, however long that takes.
    #[test]
    fn nothing_old_comes_out_after_silence() {
        for quiet in (1..14).chain([50, 500]) {
            let mut strong = ready(1);
            run(&mut strong, (0..100).map(sound));
            run(&mut strong, std::iter::repeat_n([0.0; BLOCK], quiet));
            // Barely more than silence.
            let faint = std::array::from_fn(|i| if i % 48 < 24 { 0.001 } else { -0.001 });
            let out = run(&mut strong, std::iter::repeat_n(faint, 10));
            let gone = (REACH as usize + 1).saturating_sub((quiet + 1) * BLOCK);
            let left = peak(&out[gone..]);
            assert!(left < 0.005, "{left} left after {quiet} quiet blocks");
        }
    }

    /// Copies share some of their insides. A new one is as good as one just loaded, to the last
    /// bit, even with another having heard things before it and in between.
    #[test]
    fn a_copy_has_heard_nothing() {
        let fresh = run(&mut Strong::load(1).unwrap(), (0..80).map(sound));
        let loaded = Strong::load(1).unwrap();
        let mut last = loaded.for_stream(2, Pace::default());
        let loud = |i| [sound(1000 + i), sound(3000 + i).map(|s| -2.0 * s)];
        let mut unused = [[0.0; BLOCK]; 2];
        (0..100).for_each(|i| last.process(&loud(i), &NOTHING, &mut unused).unwrap());
        let mut next = loaded.for_stream(1, last.pace());
        let mut heard = Vec::new();
        for block in 0..80 {
            heard.extend(run(&mut next, [sound(block)]));
            last.process(&loud(block + 100), &NOTHING, &mut unused).unwrap();
        }
        assert!(peak(&fresh) > 0.1 && heard == fresh);
    }

    /// The model goes by what echo cancellation took out, but that's gone for good.
    #[test]
    fn nothing_that_was_lost_comes_out() {
        let mut strong = ready(1);
        for block in 0..200 {
            let mut out = [[1.0; BLOCK]];
            strong.process(&[[0.0; BLOCK]], &[sound(block)], &mut out).unwrap();
            assert_eq!(peak(&out[0]), 0.0, "block {block}");
        }
    }

    /// Hum and knocks that echo cancellation took out don't take a quiet voice with them.
    #[test]
    fn a_loud_rumble_leaves_a_quiet_voice() {
        let mut strong = ready(1);
        let (mut said, mut out) = (Vec::new(), Vec::new());
        for block in 0..500 {
            let quiet = sound(block).map(|s| s * 0.04);
            let rumble = std::array::from_fn(|i| {
                0.2 * (std::f32::consts::TAU * 50.0 * (block * BLOCK + i) as f32 / crate::SAMPLE_RATE as f32).sin()
            });
            let mut cleaned = [[0.0; BLOCK]];
            strong.process(&[quiet], &[rumble], &mut cleaned).unwrap();
            said.extend(quiet);
            out.extend(cleaned[0]);
        }
        let power = |audio: &[f32]| audio.iter().map(|s| s * s).sum::<f32>();
        let kept = 10.0 * (power(&out[200 * BLOCK..]) / power(&said[200 * BLOCK..])).log10();
        println!("{kept:+.1} dB");
        assert!(kept.abs() < 3.0, "{kept:+.1} dB");
    }

    /// Whatever a device delivers.
    #[test]
    fn it_always_comes_out_as_sound() {
        let mut strong = ready(1);
        let square = |i: usize, by: f32| if (i / 50).is_multiple_of(2) { by } else { -by };
        let kinds: [&dyn Fn(usize) -> f32; 7] = [
            &|_| 0.0,
            &|i| square(i, 1.0),
            &|i| square(i, 50.0),
            &|_| f32::NAN,
            &|i| square(i, f32::INFINITY),
            &|i| square(i, 1e-30),
            &|i| square(i, f32::MAX),
        ];
        for kind in kinds {
            let out = run(&mut strong, std::iter::repeat_n(std::array::from_fn(kind), 30));
            assert!(out.iter().all(|s| s.is_finite() && s.abs() < 4.0), "{}", peak(&out));
        }
        // And it still works.
        let after = peak(&run(&mut strong, (0..200).map(sound))[100 * BLOCK..]);
        assert!(after > 0.1, "{after}");
    }
}
