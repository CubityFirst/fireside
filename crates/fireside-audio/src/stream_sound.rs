//! Plays the sound of the screen shares you watch, in step with their pictures.
//!
//! - **Off the audio callback:** whoever receives a packet decodes it (see [`StreamSound::push`])
//!   into a ring of 20 ms blocks, each marked with when it was captured. The callback only copies
//!   samples out of that ring: it never allocates, decodes or waits for a packet.
//! - **In step:** voice plays as soon as it can, but this waits for the picture. Pictures and
//!   sound carry the same sharer's clock, so playing each block as long after its capture as the
//!   pictures are being shown ([`StreamSound::picture_shown`]) lines them up, whatever the two
//!   clocks say. If the sound itself takes longer than that to arrive, it plays as early as it
//!   safely can and the pictures wait for it, up to [`MAX_HOLD_US`] ([`StreamSound::hold`]).
//!   Small errors are made up by playing up to 1% faster or slower, big ones by skipping.
//! - **Apart from voice:** each stream has a volume and mute of its own. All of it is silent while
//!   voice playback is off (deafened, or out of voice).
//!
//! It's mixed into the same output as voice, before anything looks at what the speakers play.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fireside_proto::voice::packet_samples;

use crate::codec::{Decoder, OUT_CHANNELS};
use crate::mixer::TICK_LEN;
use crate::{FRAME_MS, FRAME_SAMPLES, LocalUser};

/// Length of a block: one packet.
const BLOCK_US: i64 = FRAME_MS as i64 * 1000;
/// Blocks kept, 1.28 seconds: more than [`MAX_WAIT_US`] and the delays around it.
const BLOCKS: u64 = 64;
/// How long after arriving the slowest recent packet may still be due: covers waiting for a
/// block's end and the odd late wake-up.
const MARGIN_US: i64 = 10_000;
/// The window draws a decoded picture about this much later.
const DRAW_US: i64 = 16_000;
/// Longest the sound waits for a slow picture.
const MAX_WAIT_US: i64 = 800_000;
/// Longest the pictures wait for the sound.
const MAX_HOLD_US: i64 = 120_000;
/// Further off than this is worth correcting, until it's within [`CLOSE_US`].
const OFF_US: i64 = 20_000;
const CLOSE_US: i64 = 3_000;
/// Too far off to catch up without skipping.
const SKIP_US: i64 = 120_000;
/// The most a correction changes the speed.
const MAX_STRETCH: f64 = 0.01;
/// What Opus puts out is this much older than the packet it came in: the encoder looks ahead.
const CODEC_US: i64 = 6_500;
/// How quickly the sound follows pictures that got faster, and the most each picture that came
/// slower counts: one held up on its way says little about the next.
const FOLLOW_US: i64 = 250_000;
const SLOWER_US: i64 = 10_000;
/// Fades around a skip, in samples (5 ms).
const FADE: f32 = 240.0;
/// Packets held back while the one before them is missing.
const MAX_HELD: usize = 1;
/// Longest run of missing packets worth filling in; after more, just carry on from what came.
const MAX_CONCEAL: i16 = 5;
/// Capture times past this (in the year 2112) are made up, and would overflow the sums here.
const LAST_US: u64 = 1 << 52;
/// "Not known yet" for the clock differences below.
const UNKNOWN: i64 = i64::MIN;

/// How one stream's sound is doing.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SoundStats {
    /// Something of it is playing right now (audibly or not).
    pub playing: bool,
    /// Capture-to-speakers delay. Only right when both clocks agree, like the picture's.
    pub latency_ms: Option<f32>,
    /// How much later than its picture the sound is heard (negative: earlier). Both are measured
    /// on the same clocks, so it's right even when those disagree.
    pub behind_picture_ms: Option<f32>,
    /// Packets that never came (or too late), and were filled in.
    pub lost: u64,
    /// Times playback ran out before the next packet came.
    pub gaps: u64,
}

/// The sounds of the streams being watched. Clones share them.
#[derive(Clone, Default)]
pub struct StreamSounds(Arc<Mutex<Vec<Reader>>>);

impl StreamSounds {
    /// Starts playing a stream's sound, for as long as the result lives.
    pub fn open(&self, volume: LocalUser) -> StreamSound {
        let stream = Arc::new(Stream::new(volume));
        let reader = Reader::new(stream.clone());
        self.0.lock().unwrap().push(reader);
        StreamSound { stream, feeder: Mutex::new(Feeder::default()), sounds: self.clone() }
    }

    /// Adds the next 20 ms of every stream to `out` ([`TICK_LEN`] long), which will be heard
    /// `delay` microseconds from `now`. Called from the audio callback; the lock is only ever
    /// held for a moment, to add or remove a stream.
    pub(crate) fn mix(&self, out: &mut [f32], volume: f32, now: i64, delay: i64) {
        if let Ok(mut readers) = self.0.lock() {
            for reader in readers.iter_mut() {
                reader.mix(out, volume, now, delay);
            }
        }
    }

    /// Playback stopped: what's buffered is stale by the time it starts again.
    pub(crate) fn pause(&self) {
        for reader in self.0.lock().unwrap().iter_mut() {
            reader.stop();
            reader.tail = [0.0; 2];
        }
    }
}

/// One stream's sound. Dropping it stops it.
pub struct StreamSound {
    stream: Arc<Stream>,
    feeder: Mutex<Feeder>,
    sounds: StreamSounds,
}

impl StreamSound {
    /// A packet arrived. `captured_us` is the sharer's clock; an empty `opus` says it went quiet.
    pub fn push(&self, seq: u16, captured_us: u64, opus: &[u8]) {
        self.push_at(now_us(), seq, captured_us, opus);
    }

    fn push_at(&self, now: i64, seq: u16, captured_us: u64, opus: &[u8]) {
        if captured_us > LAST_US {
            return;
        }
        let captured = captured_us as i64 - CODEC_US;
        self.feeder.lock().unwrap().push(&self.stream, now, seq, captured, opus);
    }

    /// How long the next picture should wait before it's decoded, so it isn't ahead of the sound.
    /// Call it as each one arrives.
    pub fn hold(&self) -> Duration {
        self.hold_at(now_us())
    }

    fn hold_at(&self, now: i64) -> Duration {
        let s = &self.stream;
        let (picture, heard) = (s.picture.load(Ordering::Relaxed), s.heard.load(Ordering::Relaxed));
        let wanted = if s.playing.load(Ordering::Relaxed) && picture != UNKNOWN && heard != UNKNOWN {
            (heard - picture - DRAW_US).clamp(0, MAX_HOLD_US)
        } else {
            0
        };
        // Changes slowly enough (a tenth of the time that passes) not to show.
        let step = (now - s.hold_since.swap(now, Ordering::Relaxed)).clamp(0, 1_000_000) / 10;
        let hold = s.hold.load(Ordering::Relaxed);
        let hold = hold + (wanted - hold).clamp(-step, step);
        s.hold.store(hold, Ordering::Relaxed);
        Duration::from_micros(hold as u64)
    }

    /// A picture captured at `captured_us` (the sharer's clock) was just decoded.
    pub fn picture_shown(&self, captured_us: u64) {
        self.picture_shown_at(now_us(), captured_us);
    }

    fn picture_shown_at(&self, now: i64, captured_us: u64) {
        if captured_us > LAST_US {
            return;
        }
        let took = now - captured_us as i64;
        // By time, not by picture: a nearly still window sends only a few a second.
        let since = (now - self.stream.shown_at.swap(now, Ordering::Relaxed)).clamp(0, FOLLOW_US);
        let follow = |value: &AtomicI64, took: i64| {
            let next = match value.load(Ordering::Relaxed) {
                UNKNOWN => took,
                // Follows a lasting change within a second or so, but not one slow picture.
                old if (took - old).abs() > 1_000_000 => took,
                old => old + ((took - old) * since / FOLLOW_US).clamp(-since * 3 / 10, SLOWER_US.max(since / 10)),
            };
            value.store(next, Ordering::Relaxed);
        };
        follow(&self.stream.shown, took);
        // What the pictures need by themselves, or each would be waiting for the other.
        follow(&self.stream.picture, took - self.stream.hold.load(Ordering::Relaxed));
    }

    /// This stream's own volume and mute.
    pub fn set_volume(&self, volume: LocalUser) {
        self.stream.gain.store(gain(volume).to_bits(), Ordering::Relaxed);
    }

    pub fn stats(&self) -> SoundStats {
        let s = &self.stream;
        let known = |v: &AtomicI64| Some(v.load(Ordering::Relaxed)).filter(|&v| v != UNKNOWN);
        let playing = s.playing.load(Ordering::Relaxed);
        let heard = known(&s.heard).filter(|_| playing);
        SoundStats {
            playing,
            latency_ms: heard.filter(|&us| us >= 0).map(|us| us as f32 / 1000.0),
            behind_picture_ms: heard
                .zip(known(&s.shown))
                .map(|(sound, shown)| (sound - shown - DRAW_US) as f32 / 1000.0),
            lost: s.lost.load(Ordering::Relaxed),
            gaps: s.gaps.load(Ordering::Relaxed),
        }
    }
}

impl Drop for StreamSound {
    fn drop(&mut self) {
        let mut readers = self.sounds.0.lock().unwrap_or_else(|e| e.into_inner());
        let at = readers.iter().position(|r| Arc::ptr_eq(&r.stream, &self.stream));
        let reader = at.map(|i| readers.swap_remove(i));
        // Freed here, once the callback can go on.
        drop(readers);
        drop(reader);
    }
}

fn gain(volume: LocalUser) -> f32 {
    if volume.muted { 0.0 } else { volume.volume.clamp(0.0, 2.0) }
}

/// Microseconds since the Unix epoch.
pub fn now_us() -> i64 {
    #[cfg(target_arch = "wasm32")]
    {
        (js_sys::Date::now() * 1000.0) as i64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        since.map_or(0, |d| d.as_micros() as i64)
    }
}

/// What the receiving side and the callback share. No locks: blocks are checked before and after
/// they're copied, and samples are atomics.
struct Stream {
    blocks: Box<[Block]>,
    /// The newest block written, counting from 1.
    latest: AtomicU64,
    gain: AtomicU32,
    /// Capture to arrival, this machine's clock less the sharer's: the slowest of late.
    transit: AtomicI64,
    /// Capture to decoded, for the pictures: without holding them back, and with.
    picture: AtomicI64,
    shown: AtomicI64,
    /// When the last one was.
    shown_at: AtomicI64,
    /// How long they're held back, as of when.
    hold: AtomicI64,
    hold_since: AtomicI64,
    /// Capture to heard, for the sound.
    heard: AtomicI64,
    playing: AtomicBool,
    lost: AtomicU64,
    gaps: AtomicU64,
}

struct Block {
    /// Which block this is. 0 while it's being written.
    number: AtomicU64,
    captured: AtomicI64,
    /// Interleaved stereo, as bits.
    samples: Box<[AtomicU32]>,
}

impl Stream {
    fn new(volume: LocalUser) -> Self {
        let block = |_| Block {
            number: AtomicU64::new(0),
            captured: AtomicI64::new(0),
            samples: (0..TICK_LEN).map(|_| AtomicU32::new(0)).collect(),
        };
        Self {
            blocks: (0..BLOCKS).map(block).collect(),
            latest: AtomicU64::new(0),
            gain: AtomicU32::new(gain(volume).to_bits()),
            transit: AtomicI64::new(UNKNOWN),
            picture: AtomicI64::new(UNKNOWN),
            shown: AtomicI64::new(UNKNOWN),
            shown_at: AtomicI64::new(0),
            hold: AtomicI64::new(0),
            hold_since: AtomicI64::new(0),
            heard: AtomicI64::new(UNKNOWN),
            playing: AtomicBool::new(false),
            lost: AtomicU64::new(0),
            gaps: AtomicU64::new(0),
        }
    }

    fn block(&self, number: u64) -> &Block {
        &self.blocks[(number % BLOCKS) as usize]
    }

    /// Adds a block. Only the feeder calls this, one at a time.
    fn write(&self, captured: i64, samples: &[f32]) {
        let number = self.latest.load(Ordering::Relaxed) + 1;
        let block = self.block(number);
        block.number.store(0, Ordering::Relaxed);
        fence(Ordering::Release);
        block.captured.store(captured, Ordering::Relaxed);
        for (slot, s) in block.samples.iter().zip(samples) {
            slot.store(s.to_bits(), Ordering::Relaxed);
        }
        block.number.store(number, Ordering::Release);
        self.latest.store(number, Ordering::Release);
    }

    /// When a block was captured, unless it's gone or not there yet.
    fn when(&self, number: u64) -> Option<i64> {
        let block = self.block(number);
        let there = block.number.load(Ordering::Acquire) == number;
        there.then(|| block.captured.load(Ordering::Relaxed))
    }

    /// Copies a block out and returns when it was captured, unless it's gone or not there yet.
    fn read(&self, number: u64, out: &mut [f32]) -> Option<i64> {
        let block = self.block(number);
        if block.number.load(Ordering::Acquire) != number {
            return None;
        }
        let captured = block.captured.load(Ordering::Relaxed);
        for (o, slot) in out.iter_mut().zip(&block.samples) {
            *o = f32::from_bits(slot.load(Ordering::Relaxed));
        }
        fence(Ordering::Acquire);
        (block.number.load(Ordering::Relaxed) == number).then_some(captured)
    }

    /// How long after its capture a sound should be heard, on this machine's clock, if the
    /// speakers take up to `delay` to play what they're given.
    fn target(&self, delay: i64) -> Option<i64> {
        let transit = self.transit.load(Ordering::Relaxed);
        if transit == UNKNOWN {
            return None;
        }
        let soonest = transit + BLOCK_US + MARGIN_US + delay;
        Some(match self.picture.load(Ordering::Relaxed) {
            UNKNOWN => soonest,
            picture => (picture + DRAW_US).clamp(soonest, soonest + MAX_WAIT_US),
        })
    }
}

/// Puts packets in order and decodes them into blocks.
#[derive(Default)]
struct Feeder {
    decoder: Option<Decoder>,
    /// The sequence number due next.
    next: Option<u16>,
    /// Packets that came ahead of it, in order.
    held: Vec<(u16, i64, Vec<u8>)>,
    /// When the last block was captured.
    last: i64,
    /// When a packet last took longer than the ones before it.
    slowed: i64,
}

impl Feeder {
    fn push(&mut self, stream: &Stream, now: i64, seq: u16, captured: i64, opus: &[u8]) {
        let next = *self.next.get_or_insert(seq);
        let ahead = seq.wrapping_sub(next) as i16;
        if (-100..0).contains(&ahead) && captured <= self.last {
            return; // Already filled in, or a repeat.
        }
        if !(0..500).contains(&ahead) {
            // The sharer started counting again.
            self.held.clear();
            self.next = Some(seq);
        }
        track(&stream.transit, &mut self.slowed, now, now - captured);
        let before = |(s, _, _): &(u16, i64, Vec<u8>)| (s.wrapping_sub(seq) as i16) < 0;
        let at = self.held.partition_point(before);
        if self.held.get(at).is_none_or(|(s, _, _)| *s != seq) {
            self.held.insert(at, (seq, captured, opus.to_vec()));
        }
        while let Some(&(first, _, _)) = self.held.first() {
            let next = self.next.unwrap_or(first);
            let missing = first.wrapping_sub(next) as i16;
            if missing > 0 {
                if self.held.len() <= MAX_HELD {
                    break; // It may still come.
                }
                if missing <= MAX_CONCEAL {
                    stream.lost.fetch_add(missing as u64, Ordering::Relaxed);
                    // Filling in took this long, so leave time for that while packets go missing.
                    track(&stream.transit, &mut self.slowed, now, now - self.last - BLOCK_US);
                    for _ in 0..missing {
                        self.last += BLOCK_US;
                        let pcm = self.decoder.get_or_insert_default().conceal();
                        stream.write(self.last, &pcm[..pcm.len().min(TICK_LEN)]);
                    }
                }
            }
            let (_, captured, opus) = self.held.remove(0);
            self.next = Some(first.wrapping_add(1));
            self.last = captured;
            if packet_samples(&opus) == Some(FRAME_SAMPLES) {
                stream.write(captured, self.decoder.get_or_insert_default().decode(&opus));
            } else {
                // It went quiet (or it's nothing this plays).
                stream.write(captured, &[0.0; TICK_LEN]);
            }
        }
    }
}

/// Follows the slowest recent packets: up at once, down over several seconds. Packets that come
/// together were held up by the same thing, so they count once.
fn track(transit: &AtomicI64, slowed: &mut i64, now: i64, took: i64) {
    let next = match transit.load(Ordering::Relaxed) {
        UNKNOWN => took,
        // The clocks changed.
        old if (took - old).abs() > 2_000_000 => took,
        old if took > old => {
            if (now - *slowed).abs() < BLOCK_US / 2 {
                return;
            }
            *slowed = now;
            took.min(old + 100_000)
        }
        old => old - (old - took) / 256,
    };
    transit.store(next, Ordering::Relaxed);
}

/// The callback's side of a stream.
struct Reader {
    stream: Arc<Stream>,
    /// The block being played, or the last one that was, and a copy of it.
    number: u64,
    captured: i64,
    block: Box<[f32]>,
    /// The next sample to take from it, per channel.
    at: usize,
    playing: bool,
    /// Playing a little fast or slow to get back in step.
    correcting: bool,
    /// The two samples being played between, and how far between them.
    from: [f32; OUT_CHANNELS],
    to: [f32; OUT_CHANNELS],
    between: f64,
    /// Volume as of the last sample, so changes don't click.
    gain: f32,
    /// 0 to 1, around a skip. Fading out ends in the skip.
    fade: f32,
    skipping: bool,
    /// The last sample before playback ran out, dying away.
    tail: [f32; OUT_CHANNELS],
    /// The longest the speakers have taken of late.
    delay: i64,
}

impl Reader {
    fn new(stream: Arc<Stream>) -> Self {
        let gain = f32::from_bits(stream.gain.load(Ordering::Relaxed));
        Self {
            stream,
            number: 0,
            captured: 0,
            block: vec![0.0; TICK_LEN].into(),
            at: 0,
            playing: false,
            correcting: false,
            from: [0.0; 2],
            to: [0.0; 2],
            between: 0.0,
            gain,
            fade: 1.0,
            skipping: false,
            tail: [0.0; 2],
            delay: 0,
        }
    }

    fn stop(&mut self) {
        self.playing = false;
        self.skipping = false;
        self.stream.playing.store(false, Ordering::Relaxed);
    }

    /// Capture time of the sample playing now.
    fn position(&self) -> i64 {
        // `at` is past both `from` and `to`.
        self.captured + (self.at as i64 - 2) * 1000 / 48
    }

    /// Moves on to the next sample, or stops if there's none to follow on.
    fn advance(&mut self) -> bool {
        if self.at >= FRAME_SAMPLES {
            let due = self.captured + BLOCK_US;
            let Some(captured) = self.stream.read(self.number + 1, &mut self.block) else {
                // The packet that says it went quiet is silent.
                if self.to != [0.0; OUT_CHANNELS] {
                    self.stream.gaps.fetch_add(1, Ordering::Relaxed);
                }
                self.stop();
                return false;
            };
            if (captured - due).abs() > BLOCK_US {
                // It was quiet in between: wait until it's due (see `seek`).
                self.stop();
                return false;
            }
            self.number += 1;
            self.captured = captured;
            self.at = 0;
        }
        self.from = self.to;
        self.to = [self.block[self.at * 2], self.block[self.at * 2 + 1]];
        self.at += 1;
        true
    }

    /// Starts at what was captured at `wanted`, or at the next thing after it if that's due
    /// within this tick. Returns how many samples from now it starts. Anything later is passed
    /// over, not waited for: the sharer says when it was, and may say it's from the future.
    fn seek(&mut self, wanted: i64) -> Option<usize> {
        let latest = self.stream.latest.load(Ordering::Acquire);
        let first = (self.number + 1).max(latest.saturating_sub(BLOCKS - 2));
        for number in first..=latest {
            let Some(captured) = self.stream.when(number) else { continue };
            let offset = (wanted - captured) * 48 / 1000;
            if offset >= FRAME_SAMPLES as i64 - 1 {
                continue; // Its time has passed.
            }
            let wait = (-offset).clamp(0, FRAME_SAMPLES as i64) as usize;
            if wait >= FRAME_SAMPLES || self.stream.read(number, &mut self.block) != Some(captured) {
                continue;
            }
            self.number = number;
            self.captured = captured;
            self.at = offset.max(0) as usize;
            self.playing = true;
            self.correcting = false;
            self.between = 0.0;
            self.advance();
            self.advance();
            // Starting partway into a sound would click.
            self.fade = if self.from.iter().all(|s| s.abs() < 0.001) { 1.0 } else { 0.0 };
            return Some(wait);
        }
        None
    }

    fn mix(&mut self, out: &mut [f32], volume: f32, now: i64, delay: i64) {
        let wanted_gain = f32::from_bits(self.stream.gain.load(Ordering::Relaxed)) * volume;
        let gain_step = (wanted_gain - self.gain) / FRAME_SAMPLES as f32;
        // Several ticks may be asked for at once, each heard after the one before.
        self.delay = delay.max(self.delay - (self.delay - delay) / 256);
        let Some(target) = self.stream.target(self.delay) else { return };
        let heard_at = now + delay;
        let wanted = heard_at - target;
        let mut wait = 0;
        if !self.playing {
            wait = self.seek(wanted).unwrap_or(FRAME_SAMPLES);
        }
        let mut speed = 1.0;
        if self.playing {
            let behind = wanted - self.position() + wait as i64 * 1000 / 48;
            self.stream.heard.store(heard_at + wait as i64 * 1000 / 48 - self.position(), Ordering::Relaxed);
            self.stream.playing.store(true, Ordering::Relaxed);
            if behind.abs() > SKIP_US {
                self.skipping = true;
            } else if behind.abs() > OFF_US {
                self.correcting = true;
            } else if self.correcting && behind.abs() < CLOSE_US {
                self.correcting = false;
                self.between = 0.0;
            }
            if self.correcting {
                speed += (behind as f64 / 1e6 / 2.0).clamp(-MAX_STRETCH, MAX_STRETCH);
            }
        }
        for (i, frame) in out.as_chunks_mut::<OUT_CHANNELS>().0.iter_mut().enumerate() {
            self.gain += gain_step;
            if self.playing && i >= wait {
                let t = self.between as f32;
                self.fade = (self.fade + if self.skipping { -1.0 / FADE } else { 1.0 / FADE }).clamp(0.0, 1.0);
                for c in 0..OUT_CHANNELS {
                    let s = (self.from[c] + (self.to[c] - self.from[c]) * t) * self.fade;
                    frame[c] += s * self.gain;
                    self.tail[c] = s;
                }
                self.between += speed;
                while self.playing && self.between >= 1.0 {
                    self.between -= 1.0;
                    self.advance();
                }
                if self.skipping && self.fade <= 0.0 {
                    self.stop();
                }
            } else {
                for (o, tail) in frame.iter_mut().zip(&mut self.tail) {
                    *o += *tail * self.gain;
                    *tail = if tail.abs() < 1e-5 { 0.0 } else { *tail * 0.98 };
                }
            }
        }
        self.gain = wanted_gain;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Encoder;
    use crate::codec::tests::sine;
    use crate::vad::level_db;

    const MS: i64 = 1000;
    /// How long the pretend speakers take.
    const DELAY: i64 = 25 * MS;

    /// A viewer and a sharer whose clocks differ, with a pretend network between them.
    struct Sim {
        sounds: StreamSounds,
        sound: StreamSound,
        encoder: Encoder,
        /// The sharer's clock less the viewer's.
        clocks: i64,
        /// Packets on their way: when they arrive (viewer's clock), and the packet.
        wire: Vec<(i64, u16, i64, Vec<u8>)>,
        seq: u16,
        /// Viewer's clock now.
        now: i64,
        /// Everything heard, left channel, from `began`.
        heard: Vec<f32>,
        began: i64,
        /// How long pictures take, and how far apart they come.
        picture: Option<i64>,
        every: i64,
    }

    impl Sim {
        fn new(clocks: i64, picture: Option<i64>) -> Self {
            let sounds = StreamSounds::default();
            let sound = sounds.open(LocalUser::default());
            let now = 1_800_000_000 * 1000 * MS;
            Self {
                sounds,
                sound,
                encoder: Encoder::stereo(128_000),
                clocks,
                wire: Vec::new(),
                seq: 7,
                now,
                heard: Vec::new(),
                began: now + DELAY,
                picture,
                every: 20 * MS,
            }
        }

        /// The sharer captures 20 ms (ending now), taking `transit` to arrive after that, or
        /// never. Then the viewer's speakers ask for 20 ms.
        fn step(&mut self, pcm: Option<&[f32]>, transit: Option<i64>) {
            let captured = self.now - 20 * MS;
            if let Some(pcm) = pcm {
                let mut opus = Vec::new();
                if !pcm.is_empty() {
                    self.encoder.encode(pcm, 1, |p| opus = p.to_vec());
                }
                if let Some(transit) = transit {
                    self.wire.push((self.now + transit, self.seq, captured + self.clocks, opus));
                }
                self.seq = self.seq.wrapping_add(1);
            }
            self.wire.sort_by_key(|p| p.0);
            while self.wire.first().is_some_and(|p| p.0 <= self.now) {
                let (at, seq, captured, opus) = self.wire.remove(0);
                self.sound.push_at(at, seq, captured as u64, &opus);
            }
            if let Some(picture) = self.picture.filter(|_| self.now % self.every < 20 * MS) {
                let took = picture + self.sound.hold_at(self.now).as_micros() as i64;
                self.sound.picture_shown_at(self.now, (self.now - took + self.clocks) as u64);
            }
            let mut out = [0.0; TICK_LEN];
            self.sounds.mix(&mut out, 1.0, self.now, DELAY);
            self.heard.extend(out.iter().step_by(2));
            self.now += 20 * MS;
        }

        /// A second of quiet (as low noise, so it's still sent) with a loud burst in it. Returns
        /// how long after its capture the burst was heard, in ms.
        fn burst(&mut self) -> Option<f32> {
            let mut captured = 0;
            let from = self.heard.len();
            for i in 0..50 {
                let level = if (10..14).contains(&i) { 0.5 } else { 0.001 };
                if i == 10 {
                    captured = self.now - 20 * MS;
                }
                let pcm = sine(1000.0, level, i * FRAME_SAMPLES);
                self.step(Some(&pcm), Some(5 * MS));
            }
            let at = from + self.heard[from..].iter().position(|s| s.abs() > 0.1)?;
            Some((self.began + at as i64 * 1000 / 48 - captured) as f32 / 1000.0)
        }

        fn tone(&mut self, ticks: usize, transit: impl Fn(usize) -> Option<i64>) {
            for i in 0..ticks {
                let pcm = sine(500.0, 0.3, i * FRAME_SAMPLES);
                self.step(Some(&pcm), transit(i));
            }
        }

        fn stats(&self) -> SoundStats {
            self.sound.stats()
        }
    }

    #[test]
    fn sound_waits_for_its_picture_whatever_the_clocks_say() {
        for clocks in [0, 3_600_000 * MS, -86_400_000 * MS] {
            let mut sim = Sim::new(clocks, Some(150 * MS));
            sim.burst();
            let heard = sim.burst().unwrap();
            let seen = 150.0 + DRAW_US as f32 / 1000.0;
            assert!((heard - seen).abs() < 25.0, "clocks {clocks}: heard after {heard} ms, seen after {seen}");
            let behind = sim.stats().behind_picture_ms.unwrap();
            assert!(behind.abs() < 21.0, "{behind}");
            assert_eq!((sim.stats().lost, sim.stats().gaps), (0, 0));
        }
    }

    #[test]
    fn sound_without_a_picture_plays_as_soon_as_it_safely_can() {
        // A still screen sends no pictures; or they come faster than the sound can.
        for picture in [None, Some(10 * MS)] {
            let mut sim = Sim::new(0, picture);
            sim.burst();
            let heard = sim.burst().unwrap();
            let soonest = (25 * MS + CODEC_US + BLOCK_US + MARGIN_US + DELAY) as f32 / 1000.0;
            assert!((heard - soonest).abs() < 5.0, "heard after {heard} ms, could be {soonest}");
            assert_eq!(sim.stats().gaps, 0);
            // A picture that's there first waits for it.
            if let Some(behind) = sim.stats().behind_picture_ms {
                assert!(behind.abs() < 5.0, "{behind}");
                assert!(sim.sound.hold_at(sim.now).as_millis() > 40);
            }
        }
    }

    #[test]
    fn pictures_only_wait_while_there_is_sound_to_wait_for() {
        let mut sim = Sim::new(0, Some(10 * MS));
        for _ in 0..100 {
            sim.step(None, None);
        }
        assert_eq!(sim.sound.hold_at(sim.now), Duration::ZERO);
        let mut last = 0;
        let mut follow = |sim: &mut Sim, pcm: Option<&[f32]>| {
            sim.step(pcm, Some(5 * MS));
            let hold = sim.sound.hold_at(sim.now).as_millis() as i64;
            assert!((hold - last).abs() <= 3, "jumped from {last} to {hold} ms");
            last = hold;
        };
        for i in 0..100 {
            follow(&mut sim, Some(&sine(500.0, 0.3, i * FRAME_SAMPLES)));
        }
        assert!(sim.sound.hold_at(sim.now).as_millis() > 40);
        follow(&mut sim, Some(&[]));
        for _ in 0..100 {
            follow(&mut sim, None);
        }
        assert_eq!(sim.sound.hold_at(sim.now), Duration::ZERO);
    }

    #[test]
    fn it_follows_a_picture_that_gets_slower_or_faster() {
        for (before, after) in [(150, 210), (210, 150), (100, 500), (500, 100)] {
            let mut sim = Sim::new(5_000 * MS, Some(before * MS));
            sim.burst();
            sim.picture = Some(after * MS);
            for _ in 0..12 {
                sim.burst();
            }
            let heard = sim.burst().unwrap();
            let seen = after as f32 + DRAW_US as f32 / 1000.0;
            assert!((heard - seen).abs() < 25.0, "{before} to {after}: heard after {heard}, seen after {seen}");
        }
    }

    #[test]
    fn one_slow_picture_doesnt_leave_the_sound_behind() {
        // Pictures of a nearly still window come seldom, and the first takes longest.
        for every in [20 * MS, 100 * MS, 500 * MS] {
            let mut sim = Sim::new(0, Some(400 * MS));
            sim.every = every;
            sim.burst();
            sim.picture = Some(80 * MS);
            for _ in 0..3 {
                sim.burst();
            }
            let heard = sim.burst().unwrap();
            let seen = 80.0 + DRAW_US as f32 / 1000.0;
            assert!((heard - seen).abs() < 45.0, "every {every} us: heard after {heard} ms, seen after {seen}");
            // Nor does one later on move it, or make it skip.
            sim.picture = Some(400 * MS);
            for i in 0..(every / (20 * MS)) as usize {
                sim.step(Some(&sine(1000.0, 0.001, i * FRAME_SAMPLES)), Some(5 * MS));
            }
            sim.picture = Some(80 * MS);
            let after = sim.burst().unwrap();
            assert!((after - heard).abs() < 15.0, "every {every} us: moved from {heard} to {after} ms");
        }
    }

    #[test]
    fn made_up_times_do_no_harm() {
        for made_up in [0, 1, LAST_US, LAST_US + 1, i64::MAX as u64, 1 << 63, u64::MAX] {
            let mut sim = Sim::new(0, Some(40 * MS));
            let pcm = sine(440.0, 0.5, 0);
            for _ in 0..25 {
                sim.step(Some(&pcm), Some(5 * MS));
            }
            let (seq, now) = (sim.seq, sim.now);
            sim.sound.push_at(now, seq, made_up, &[]);
            sim.sound.picture_shown_at(now, made_up);
            assert!(sim.sound.hold_at(now) <= Duration::from_micros(MAX_HOLD_US as u64));
            sim.sound.stats();
            // What's real afterwards is heard again.
            for _ in 0..200 {
                sim.step(Some(&pcm), Some(5 * MS));
            }
            assert!(level_db(&sim.heard[sim.heard.len() - FRAME_SAMPLES..]) > -20.0, "after {made_up}");
        }
    }

    #[test]
    fn a_time_in_the_future_doesnt_silence_what_follows() {
        let pcm = sine(440.0, 0.5, 0);
        let playing = |picture| {
            let mut sim = Sim::new(0, picture);
            for _ in 0..50 {
                sim.step(Some(&pcm), Some(5 * MS));
            }
            sim
        };
        // How many of the next `ticks` are silent.
        let silent = |sim: &mut Sim, ticks: usize| {
            let from = sim.heard.len();
            for _ in 0..ticks {
                sim.step(Some(&pcm), Some(5 * MS));
            }
            sim.heard[from..].chunks(FRAME_SAMPLES).filter(|tick| level_db(tick) < -40.0).count()
        };
        for picture in [None, Some(150 * MS)] {
            for ahead in [60 * MS, 300 * MS, 1_500 * MS, 3_000 * MS, 86_400_000 * MS] {
                let mut sim = playing(picture);
                let mut opus = Vec::new();
                sim.encoder.encode(&pcm, 1, |p| opus = p.to_vec());
                sim.sound.push_at(sim.now, sim.seq, (sim.now + ahead) as u64, &opus);
                sim.seq += 1;
                let silent = silent(&mut sim, 50);
                assert!(silent <= 5, "{ahead} us ahead: {silent} ticks of 50 silent");
            }
            // The sharer's clock was put back, so everything from before is in the future.
            for back in [300 * MS, 1_000 * MS] {
                let mut sim = playing(picture);
                sim.clocks = -back;
                let silent = silent(&mut sim, 100);
                assert!(silent <= 25, "{back} us back: {silent} ticks of 100 silent");
            }
        }
    }

    /// Loudness of each 20 ms after the first half second.
    fn levels(sim: &Sim) -> Vec<f32> {
        sim.heard[FRAME_SAMPLES * 25..].chunks(FRAME_SAMPLES).map(level_db).collect()
    }

    #[test]
    fn lost_late_and_reordered_packets_leave_no_holes() {
        let mut sim = Sim::new(0, Some(150 * MS));
        // Every tenth never comes, and every seventh is overtaken by the next.
        sim.tone(250, |i| match i {
            _ if i % 10 == 9 => None,
            _ if i % 7 == 3 => Some(28 * MS),
            _ => Some(5 * MS),
        });
        let levels = levels(&sim);
        let quietest = levels.iter().copied().fold(f32::MAX, f32::min);
        // What stands in for a lost packet is quieter than the sound around it, not silent.
        assert!(quietest > -45.0, "a hole: {quietest} dB");
        let stats = sim.stats();
        assert_eq!(stats.gaps, 0);
        assert!((20..=25).contains(&stats.lost), "{}", stats.lost);
        assert!(stats.behind_picture_ms.unwrap().abs() < 21.0, "{stats:?}");
    }

    #[test]
    fn a_long_cut_ends_quietly_and_playback_picks_up_in_step() {
        let mut sim = Sim::new(0, Some(150 * MS));
        sim.tone(150, |i| (!(50..100).contains(&i)).then_some(5 * MS));
        // Silence while there was nothing, without a click at either end.
        let cut = &sim.heard[FRAME_SAMPLES * 70..FRAME_SAMPLES * 95];
        assert!(level_db(cut) < -80.0, "{}", level_db(cut));
        let step = sim.heard.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        assert!(step < 0.05, "a click: {step}");
        assert!(level_db(&sim.heard[FRAME_SAMPLES * 125..]) > -20.0);
        assert!(sim.stats().behind_picture_ms.unwrap().abs() < 21.0);
    }

    #[test]
    fn a_stall_doesnt_leave_the_sound_behind() {
        // Nothing for over a second, and then all of it at once, as when a page or a network hangs.
        let mut sim = Sim::new(0, Some(80 * MS));
        sim.burst();
        for i in 0..65 {
            sim.step(Some(&sine(1000.0, 0.001, i * FRAME_SAMPLES)), Some((65 - i as i64) * 20 * MS + 5 * MS));
        }
        sim.burst();
        sim.burst();
        let heard = sim.burst().unwrap();
        let seen = 80.0 + DRAW_US as f32 / 1000.0;
        assert!((heard - seen).abs() < 80.0, "heard after {heard} ms, seen after {seen}");
        // But when they really do take longer from now on, it waits for them.
        for _ in 0..2 {
            for i in 0..50 {
                sim.step(Some(&sine(1000.0, 0.001, i * FRAME_SAMPLES)), Some(300 * MS));
            }
        }
        let gaps = sim.stats().gaps;
        for i in 0..50 {
            sim.step(Some(&sine(1000.0, 0.001, i * FRAME_SAMPLES)), Some(300 * MS));
        }
        assert_eq!(sim.stats().gaps, gaps);
        assert!(sim.stats().playing);
    }

    #[test]
    fn it_goes_quiet_and_comes_back_without_counting_a_gap() {
        let mut sim = Sim::new(0, Some(120 * MS));
        sim.tone(50, |_| Some(5 * MS));
        // The application stops; the sharer says so and sends nothing more for a while.
        sim.step(Some(&[0.0; FRAME_SAMPLES]), Some(5 * MS));
        sim.step(Some(&[]), Some(5 * MS));
        for _ in 0..100 {
            sim.step(None, None);
        }
        assert!(!sim.stats().playing);
        assert_eq!(sim.stats().behind_picture_ms, None);
        let heard = sim.burst().unwrap();
        assert!((heard - 136.0).abs() < 25.0, "{heard}");
        assert_eq!((sim.stats().lost, sim.stats().gaps), (0, 0));
    }

    #[test]
    fn it_can_be_joined_late_and_the_sender_can_start_over() {
        let mut sim = Sim::new(0, Some(100 * MS));
        sim.seq = 65_530; // Wraps along the way.
        sim.tone(60, |_| Some(5 * MS));
        assert_eq!((sim.stats().lost, sim.stats().gaps), (0, 0));
        sim.seq = 0; // As after the sharer's app was restarted.
        sim.tone(60, |_| Some(5 * MS));
        sim.seq = 30_000;
        sim.tone(60, |_| Some(5 * MS));
        assert!(sim.stats().playing);
        assert_eq!(sim.stats().lost, 0);
        assert!(levels(&sim).iter().all(|&db| db > -30.0));
    }

    #[test]
    fn each_stream_has_its_own_volume() {
        let mut sim = Sim::new(0, None);
        let other = sim.sounds.open(LocalUser { muted: true, volume: 1.0 });
        sim.tone(50, |_| Some(5 * MS));
        let full = level_db(&sim.heard[FRAME_SAMPLES * 40..]);
        sim.sound.set_volume(LocalUser { muted: false, volume: 0.5 });
        other.set_volume(LocalUser::default());
        sim.tone(50, |_| Some(5 * MS));
        let half = level_db(&sim.heard[FRAME_SAMPLES * 90..]);
        assert!((full - half - 6.0).abs() < 0.5, "{full} then {half}");
        sim.sound.set_volume(LocalUser { muted: true, volume: 0.5 });
        sim.tone(50, |_| Some(5 * MS));
        assert!(level_db(&sim.heard[FRAME_SAMPLES * 140..]) < -90.0);
        // Muting is only about hearing it: it's still in step, and playing.
        assert!(sim.stats().playing);
        // Dropping one leaves the other.
        drop(other);
        assert_eq!(sim.sounds.0.lock().unwrap().len(), 1);
    }

    /// Without this, everyone in the call would hear the stream again through the microphone of
    /// whoever watches it on speakers.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_echo_canceller_hears_it_exactly_as_played() {
        use crate::NoiseSuppression;
        use crate::enhance::Enhancer;
        use crate::mixer::Mixer;
        use crate::voice_message::{Player, Recorder, VoiceMessage};

        let mut mixer = Mixer::with_volume(2.0);
        // A voice message plays all the while.
        let mut recorder = Recorder::new(1, u64::MAX);
        for i in 0..450 {
            recorder.push(&sine(700.0, 0.2, i * FRAME_SAMPLES), 1, -10.0);
        }
        let message = VoiceMessage::parse(&recorder.finish().into_file(7).unwrap()).unwrap();
        mixer.set_message(Some(Player::new(1, message.into(), 0)));
        mixer.play_stream_sounds(true);
        mixer.set_delay(Duration::from_micros(DELAY as u64));
        // One is handed what's played, and one hears of nothing.
        let mut told = Enhancer::new(1, mixer.played());
        let mut untold = Enhancer::new(1, Mixer::new().played());
        let sound = mixer.stream_sounds().open(LocalUser::default());
        let mut encoder = Encoder::stereo(128_000);
        let (mut now, mut random) = (1_800_000_000 * 1000 * MS, 1u32);
        // The room: a quarter of what's played reaches the microphone, 5 ms later.
        let mut room = std::collections::VecDeque::from([0.0; 240]);
        let (mut loudest, mut echo, mut left, mut left_untold) = (0.0f32, Vec::new(), Vec::new(), Vec::new());
        for seq in 0..400u16 {
            // Bursts of noise, loud enough to be bent by the limiter.
            let level = if seq % 25 < 15 { 0.6 } else { 0.05 };
            let pcm: Vec<f32> = (0..FRAME_SAMPLES)
                .map(|_| {
                    random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    level * (random as i32 as f32 / i32::MAX as f32)
                })
                .collect();
            encoder.encode(&pcm, 1, |opus| sound.push_at(now, seq, (now - 20 * MS) as u64, opus));
            let mut out = [0.0; TICK_LEN];
            let queued = mixer.played().len();
            mixer.render_at(now, &mut out);
            assert_eq!(mixer.played().len(), queued + TICK_LEN);
            loudest = out.iter().fold(loudest, |m, s| m.max(s.abs()));
            room.extend(out.as_chunks::<2>().0.iter().map(|[l, r]| (l + r) * 0.125));
            let mic: Vec<f32> = room.drain(..FRAME_SAMPLES).collect();
            for (enhancer, kept) in [(&mut told, &mut left), (&mut untold, &mut left_untold)] {
                let mut cleaned = mic.clone();
                enhancer.process(&mut cleaned, true, NoiseSuppression::Off);
                kept.extend(cleaned);
            }
            echo.extend(mic);
            now += 20 * MS;
        }
        assert!(loudest > 0.95, "the limiter had nothing to do: {loudest}");
        let settled = FRAME_SAMPLES * 200..;
        let [echo, left, untold] = [echo, left, left_untold].map(|s| level_db(&s[settled.clone()]));
        println!("the stream's echo at {echo:.0} dB: {left:.0} left, or {untold:.0} if it isn't told");
        assert!(echo - left > 25.0, "{echo} dB, then {left}");
        assert!(echo - untold < 6.0, "{echo} dB, then {untold} with nothing to go by");

        // Exactly what was played, limiter and volume included.
        let played = mixer.played();
        played.clear();
        let (mut out, mut reference) = ([0.0; TICK_LEN], [1.0; TICK_LEN]);
        mixer.render_at(now, &mut out);
        assert!(played.pop(&mut reference) && level_db(&out) > -60.0);
        assert_eq!(reference, out);
        assert!(matches!(mixer.message(), Some((1, ms, None)) if ms > 8_000), "{:?}", mixer.message());
        // Either of them alone, too.
        let message = mixer.set_message(None);
        mixer.render_at(now + 20 * MS, &mut out);
        assert!(played.pop(&mut reference) && level_db(&out) > -60.0);
        assert_eq!(reference, out);
        mixer.set_message(message);
        mixer.play_stream_sounds(false);
        mixer.render_at(now + 40 * MS, &mut out);
        assert!(played.pop(&mut reference) && level_db(&out) > -60.0);
        assert_eq!(reference, out);
        // Deafened: neither plays it, nor says it did.
        mixer.set_message(None);
        mixer.render_at(now + 60 * MS, &mut out);
        assert!(played.pop(&mut reference));
        assert_eq!((out, reference), ([0.0; TICK_LEN], [0.0; TICK_LEN]));
    }
}
