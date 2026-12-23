//! Voice messages: recording one from the microphone, the file it's sent as, and playing one.
//!
//! The file is an ordinary Ogg Opus one (RFC 7845), so whoever gets it without knowing about voice
//! messages (an older app, IRC, a media player) has an audio file with a name that says what it is
//! and how long. The picture of its loudness is a comment inside the file.
//!
//! Files come from other people. [`VoiceMessage::parse`] takes only what [`Recording::into_file`]
//! could have made, more or less: bounded in size, length and packets, every page's checksum
//! right. The length comes from the packets, never from what the file claims. Only then is it
//! decoded, a packet at a time while it plays, so a long one never takes more memory than its
//! file.

use std::sync::Arc;

use fireside_proto::voice::{MAX_OPUS_PAYLOAD, MAX_PACKET_SAMPLES, packet_samples};
use opus_rs::{Application, OpusDecoder, OpusEncoder, Signal};

use crate::codec::OUT_CHANNELS;
use crate::vad::{SILENCE_DB, level_db_interleaved};
use crate::{FRAME_MS, FRAME_SAMPLES, SAMPLE_RATE};

/// Longest voice message. Recording stops there.
pub const MAX_MS: u32 = 5 * 60 * 1000;
/// Largest file taken for a voice message: well over three times what [`MAX_MS`] comes to.
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Shortest limit on files worth recording for: a few seconds.
pub const LEAST_BYTES: u64 = 16 * 1024;
pub const MEDIA_TYPE: &str = "audio/ogg";
/// Bars in the picture of a message's loudness, each `0..=`[`LOUDEST`].
pub const BARS: usize = 64;
pub const LOUDEST: u8 = 15;

/// Mono, so this is plenty for a voice. Five minutes come to about 1.2 MB.
const BITRATE: i32 = 32_000;
const MAX_FRAMES: usize = (MAX_MS / FRAME_MS) as usize;
/// The quietest a bar shows, in dBFS.
const QUIETEST_DB: f32 = -50.0;
/// What the encoder adds at the start, which players leave out.
const PRE_SKIP: u16 = 312;
/// Packets in a page: a second.
const PAGE_PACKETS: usize = 50;
const PAGE_HEADER: usize = 27;
/// Room for the two header pages, which are smaller.
const HEADERS: usize = 256;
/// Longest Opus packet there is, for 120 ms.
const MAX_PACKET: usize = 3 * 1275 + 7;
/// Decoded before the place played from, for the decoder to settle.
const RUN_UP: u64 = 80 * SAMPLES_PER_MS;
const SAMPLES_PER_MS: u64 = SAMPLE_RATE as u64 / 1000;
/// Frames per report while recording (about 16 a second, like the microphone test's).
const REPORT_EVERY: u32 = 3;
const NAME: &str = "Voice message ";
const WAVEFORM: &[u8] = b"FIRESIDE_WAVEFORM=";

const DAMAGED: &str = "it's damaged";
const TOO_LONG: &str = "it's too long for a voice message";

/// What a voice message of `ms` is called, e.g. `Voice message 1m05s.ogg`.
pub fn file_name(ms: u32) -> String {
    let seconds = whole_seconds(ms);
    format!("{NAME}{}m{:02}s.ogg", seconds / 60, seconds % 60)
}

/// The length in the name of a voice message, in ms, or `None` if it isn't the name of one. Only
/// what the sender says.
pub fn claimed_ms(name: &str) -> Option<u32> {
    let (minutes, seconds) = name.strip_prefix(NAME)?.strip_suffix("s.ogg")?.split_once('m')?;
    let number = |s: &str| s.bytes().all(|b| b.is_ascii_digit()).then(|| s.parse::<u32>().ok()).flatten();
    let (minutes, seconds) = (number(minutes)?, number(seconds)?);
    let ms = minutes.checked_mul(60)?.checked_add(seconds)?.checked_mul(1000)?;
    (ms <= MAX_MS && file_name(ms) == name).then_some(ms)
}

/// How long after a recording was made or listened to nothing captured goes to a call: what was
/// playing may still be in the speakers and the room.
pub(crate) const QUIET_AFTER: std::time::Duration = std::time::Duration::from_millis(300);

/// Whole seconds as people count them: a short one isn't nothing.
pub fn whole_seconds(ms: u32) -> u32 {
    (ms.saturating_add(500) / 1000).max(1)
}

// ---------------------------------------------------------------------------------------------
// Recording

/// Encodes the microphone as it's recorded.
pub struct Recorder {
    run: u64,
    encoder: OpusEncoder,
    /// Scratch.
    mono: Vec<f32>,
    packet: Vec<u8>,
    /// Each packet after its length, as a little-endian `u16`.
    packets: Vec<u8>,
    /// Loudness of each frame, in dBFS.
    levels: Vec<f32>,
    /// The size of the file so far, and at most.
    bytes: usize,
    max_bytes: usize,
    since_report: u32,
    db: f32,
    raw_db: f32,
}

/// How a recording is going.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    pub run: u64,
    pub ms: u32,
    /// The loudest since the last one, in dBFS: what's recorded, and what the device delivered.
    pub db: f32,
    pub raw_db: f32,
}

impl Recorder {
    /// `run` comes back in everything said about it. The file will be at most `max_bytes`.
    pub fn new(run: u64, max_bytes: u64) -> Self {
        let mut encoder = OpusEncoder::new(SAMPLE_RATE as i32, 1, Application::Voip).expect("48 kHz is valid");
        encoder.complexity = 10;
        encoder.use_cbr = false;
        encoder.bitrate_bps = BITRATE;
        encoder.set_signal(Signal::Voice);
        let expected = MAX_FRAMES * (BITRATE as usize / 8 * FRAME_MS as usize / 1000 + 2) * 3 / 2;
        let max_bytes = max_bytes.min(MAX_BYTES) as usize;
        Self {
            run,
            encoder,
            mono: Vec::with_capacity(FRAME_SAMPLES),
            packet: vec![0; MAX_OPUS_PAYLOAD],
            // All of it now: this runs in the microphone's callback.
            packets: Vec::with_capacity(expected.min(max_bytes)),
            levels: Vec::with_capacity(MAX_FRAMES),
            bytes: HEADERS,
            max_bytes,
            since_report: 0,
            db: SILENCE_DB,
            raw_db: SILENCE_DB,
        }
    }

    /// Whether there's no room for another frame.
    pub fn is_full(&self) -> bool {
        self.levels.len() >= MAX_FRAMES || self.bytes + PAGE_HEADER + 5 + MAX_OPUS_PAYLOAD > self.max_bytes
    }

    /// Takes a 20 ms frame, `channels` interleaved, that the device delivered as `raw_db` loud.
    /// Returns how it's going, now and then.
    pub fn push(&mut self, frame: &[f32], channels: usize, raw_db: f32) -> Option<Progress> {
        if self.is_full() {
            return None;
        }
        self.mono.clear();
        match channels {
            2 => self.mono.extend(frame.as_chunks::<2>().0.iter().map(|[l, r]| (l + r) * 0.5)),
            _ => self.mono.extend_from_slice(frame),
        }
        let len = match self.encoder.encode(&self.mono, FRAME_SAMPLES, &mut self.packet) {
            Ok(len) if len > 0 => len,
            Ok(_) => return None,
            Err(e) => {
                tracing::warn!("opus encode failed: {e}");
                return None;
            }
        };
        if self.levels.len().is_multiple_of(PAGE_PACKETS) {
            self.bytes += PAGE_HEADER;
        }
        self.bytes += len + len / 255 + 1;
        self.packets.extend_from_slice(&(len as u16).to_le_bytes());
        self.packets.extend_from_slice(&self.packet[..len]);
        let db = level_db_interleaved(&self.mono, 1);
        self.levels.push(db);
        self.db = self.db.max(db);
        self.raw_db = self.raw_db.max(raw_db);
        self.since_report += 1;
        if self.since_report < REPORT_EVERY && !self.is_full() {
            return None;
        }
        self.since_report = 0;
        Some(Progress {
            run: self.run,
            ms: self.levels.len() as u32 * FRAME_MS,
            db: std::mem::replace(&mut self.db, SILENCE_DB),
            raw_db: std::mem::replace(&mut self.raw_db, SILENCE_DB),
        })
    }

    pub fn finish(self) -> Recording {
        let full = self.is_full();
        Recording { run: self.run, packets: self.packets, levels: self.levels, full }
    }
}

/// What was recorded, not made into a file yet.
#[derive(Clone, PartialEq)]
pub struct Recording {
    pub run: u64,
    /// It ended because there was no room for more.
    pub full: bool,
    packets: Vec<u8>,
    levels: Vec<f32>,
}

impl std::fmt::Debug for Recording {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not the sound, which would end up in logs.
        write!(f, "Recording({}, {} ms)", self.run, self.ms())
    }
}

impl Recording {
    pub fn ms(&self) -> u32 {
        self.levels.len() as u32 * FRAME_MS
    }

    /// The loudest it gets, in dBFS.
    pub fn loudest_db(&self) -> f32 {
        self.levels.iter().copied().fold(SILENCE_DB, f32::max)
    }

    /// The file to send, or `None` if nothing was recorded. `serial` should be random.
    pub fn into_file(self, serial: u32) -> Option<Vec<u8>> {
        if self.levels.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(self.packets.len() + self.packets.len() / 16 + HEADERS * 2);
        let mut head = b"OpusHead\x01\x01".to_vec();
        head.extend_from_slice(&PRE_SKIP.to_le_bytes());
        head.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        // No gain, and the plain channel layout.
        head.extend_from_slice(&[0, 0, 0]);
        page(&mut out, FIRST, 0, serial, 0, &[&head]);
        let mut tags = b"OpusTags".to_vec();
        let mut text = |s: &[u8]| {
            tags.extend_from_slice(&(s.len() as u32).to_le_bytes());
            tags.extend_from_slice(s);
        };
        text(b"Fireside");
        let mut waveform = WAVEFORM.to_vec();
        waveform.extend(bars(&self.levels).iter().map(|&b| char::from_digit(b.into(), 16).unwrap_or('0') as u8));
        // The number of comments goes before the first.
        tags.extend_from_slice(&1u32.to_le_bytes());
        tags.extend_from_slice(&(waveform.len() as u32).to_le_bytes());
        tags.extend_from_slice(&waveform);
        page(&mut out, 0, 0, serial, 1, &[&tags]);

        let mut packets: Vec<&[u8]> = Vec::with_capacity(self.levels.len());
        let mut rest = self.packets.as_slice();
        while let Some((len, after)) = rest.split_first_chunk::<2>() {
            let (packet, after) = after.split_at(u16::from_le_bytes(*len) as usize);
            packets.push(packet);
            rest = after;
        }
        let pages = packets.len().div_ceil(PAGE_PACKETS);
        for (i, chunk) in packets.chunks(PAGE_PACKETS).enumerate() {
            let samples = (i * PAGE_PACKETS + chunk.len()) * FRAME_SAMPLES;
            let flags = if i + 1 == pages { LAST } else { 0 };
            page(&mut out, flags, samples as u64, serial, i as u32 + 2, chunk);
        }
        Some(out)
    }
}

/// The loudest of each [`BARS`]th of `levels` (in dBFS).
fn bars(levels: &[f32]) -> [u8; BARS] {
    std::array::from_fn(|i| {
        let at = |i: usize| i * levels.len() / BARS;
        let part = &levels[at(i)..at(i + 1).max(at(i) + 1).min(levels.len())];
        bar(part.iter().copied().fold(SILENCE_DB, f32::max))
    })
}

/// How high a bar for `db` is.
pub fn bar(db: f32) -> u8 {
    ((1.0 - db / QUIETEST_DB).clamp(0.0, 1.0) * f32::from(LOUDEST)).round() as u8
}

// ---------------------------------------------------------------------------------------------
// Ogg

/// Page flags.
const CONTINUED: u8 = 1;
const FIRST: u8 = 2;
const LAST: u8 = 4;

/// Adds a page with these whole packets, few and small enough to fit.
fn page(out: &mut Vec<u8>, flags: u8, granule: u64, serial: u32, number: u32, packets: &[&[u8]]) {
    let start = out.len();
    out.extend_from_slice(b"OggS\0");
    out.push(flags);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&number.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    let segments: usize = packets.iter().map(|p| p.len() / 255 + 1).sum();
    debug_assert!(segments <= 255);
    out.push(segments as u8);
    for packet in packets {
        out.extend(std::iter::repeat_n(255, packet.len() / 255));
        out.push((packet.len() % 255) as u8);
    }
    packets.iter().for_each(|packet| out.extend_from_slice(packet));
    let sum = checksum(&out[start..]);
    out[start + 22..start + 26].copy_from_slice(&sum.to_le_bytes());
}

const CRC: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            r = if r & 0x8000_0000 != 0 { (r << 1) ^ 0x04c1_1db7 } else { r << 1 };
            bit += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
};

/// A page's checksum, taking the one in it for zero.
fn checksum(page: &[u8]) -> u32 {
    page.iter().enumerate().fold(0, |crc: u32, (i, &byte)| {
        let byte = if (22..26).contains(&i) { 0 } else { byte };
        (crc << 8) ^ CRC[((crc >> 24) as u8 ^ byte) as usize]
    })
}

/// Splits an Ogg file with one stream into its packets, each at most `longest` bytes.
fn packets(file: &[u8], mut each: impl FnMut(&[u8]) -> Result<(), &'static str>) -> Result<(), &'static str> {
    let (mut rest, mut serial, mut number, mut ended) = (file, None, 0u32, false);
    let mut packet: Vec<u8> = Vec::new();
    let mut unfinished = false;
    while !rest.is_empty() {
        let header = rest.get(..PAGE_HEADER).ok_or(DAMAGED)?;
        let segments = header[26] as usize;
        let lacing = rest.get(PAGE_HEADER..PAGE_HEADER + segments).ok_or(DAMAGED)?;
        let body: usize = lacing.iter().map(|&n| n as usize).sum();
        let len = PAGE_HEADER + segments + body;
        let page = rest.get(..len).ok_or(DAMAGED)?;
        let word = |at: usize| u32::from_le_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]]);
        let flags = page[5];
        let sound = page.starts_with(b"OggS\0")
            && word(22) == checksum(page)
            && *serial.get_or_insert(word(14)) == word(14)
            && word(18) == number
            && (flags & FIRST != 0) == (number == 0)
            && (flags & CONTINUED != 0) == unfinished
            && !ended;
        if !sound {
            return Err(DAMAGED);
        }
        let mut data = &page[PAGE_HEADER + segments..];
        for &n in lacing {
            let (part, after) = data.split_at(n as usize);
            packet.extend_from_slice(part);
            data = after;
            unfinished = n == 255;
            if !unfinished {
                each(&packet)?;
                packet.clear();
            } else if packet.len() > MAX_PACKET {
                return Err(DAMAGED);
            }
        }
        ended = flags & LAST != 0;
        number += 1;
        rest = &rest[len..];
    }
    if ended && !unfinished { Ok(()) } else { Err("part of it is missing") }
}

// ---------------------------------------------------------------------------------------------
// Playing

/// A voice message that has been checked and can be played.
pub struct VoiceMessage {
    /// The packets, one after the other, and where each ends.
    data: Vec<u8>,
    ends: Vec<u32>,
    /// Samples before the sound starts, and in all, at 48 kHz.
    skip: u64,
    samples: u64,
    /// How loud it is, as the sender's app saw it.
    pub waveform: Option<[u8; BARS]>,
}

impl std::fmt::Debug for VoiceMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VoiceMessage({} ms)", self.ms())
    }
}

impl VoiceMessage {
    /// Reads a file, or says why it can't be played.
    pub fn parse(file: &[u8]) -> Result<Self, &'static str> {
        if file.len() as u64 > MAX_BYTES {
            return Err("it's too big for a voice message");
        }
        if !file.starts_with(b"OggS") {
            return Err("it isn't a voice message");
        }
        let mut message = Self { data: Vec::new(), ends: Vec::new(), skip: 0, samples: 0, waveform: None };
        let mut number = 0;
        packets(file, |packet| {
            number += 1;
            match number {
                1 => message.head(packet),
                2 => message.tags(packet),
                _ => message.packet(packet),
            }
        })?;
        if message.samples <= message.skip {
            return Err("there's no sound in it");
        }
        Ok(message)
    }

    fn head(&mut self, packet: &[u8]) -> Result<(), &'static str> {
        let plain = packet.len() == 19 && packet.starts_with(b"OpusHead\x01") && packet[18] == 0;
        if !plain || !(1..=OUT_CHANNELS as u8).contains(&packet[9]) {
            return Err("it isn't a voice message");
        }
        self.skip = u16::from_le_bytes([packet[10], packet[11]]).into();
        Ok(())
    }

    fn tags(&mut self, packet: &[u8]) -> Result<(), &'static str> {
        if !packet.starts_with(b"OpusTags") {
            return Err(DAMAGED);
        }
        // Only a picture, so anything odd about it just leaves it out.
        self.waveform = packet.windows(WAVEFORM.len()).position(|w| w == WAVEFORM).and_then(|at| {
            let digits = packet[at + WAVEFORM.len()..].first_chunk::<BARS>()?;
            let bars = digits.map(|c| (c as char).to_digit(16).unwrap_or(u32::MAX) as u8);
            bars.iter().all(|&b| b <= LOUDEST).then_some(bars)
        });
        Ok(())
    }

    fn packet(&mut self, packet: &[u8]) -> Result<(), &'static str> {
        if packet.len() > MAX_PACKET {
            return Err(DAMAGED);
        }
        self.samples += packet_samples(packet).ok_or(DAMAGED)? as u64;
        if self.samples > u64::from(MAX_MS) * SAMPLES_PER_MS + self.skip + MAX_PACKET_SAMPLES as u64 {
            return Err(TOO_LONG);
        }
        self.data.extend_from_slice(packet);
        self.ends.push(self.data.len() as u32);
        Ok(())
    }

    /// How long it really is.
    pub fn ms(&self) -> u32 {
        ((self.samples - self.skip) / SAMPLES_PER_MS) as u32
    }

    fn get(&self, i: usize) -> Option<&[u8]> {
        let end = *self.ends.get(i)? as usize;
        let start = i.checked_sub(1).map_or(0, |before| self.ends[before] as usize);
        Some(&self.data[start..end])
    }
}

/// How playing one ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Finished,
    /// What's in it can't be decoded.
    Broken,
}

/// A voice message being played.
pub struct Player {
    pub run: u64,
    message: Arc<VoiceMessage>,
    decoder: OpusDecoder,
    /// The packet to decode next.
    next: usize,
    /// Decoded samples (per channel) to leave out before anything is heard.
    leave_out: u64,
    /// Decoded, interleaved stereo, and how much of it has been played.
    pcm: Vec<f32>,
    from: usize,
    to: usize,
    /// Samples since the start of the message.
    at: u64,
    end: Option<End>,
}

impl Player {
    /// From `from_ms` on.
    pub fn new(run: u64, message: Arc<VoiceMessage>, from_ms: u32) -> Self {
        let at = (u64::from(from_ms) * SAMPLES_PER_MS).min(message.samples - message.skip);
        let target = message.skip + at;
        let (mut next, mut start) = (0, 0);
        while let Some(packet) = message.get(next) {
            let samples = packet_samples(packet).unwrap_or(0) as u64;
            if start + samples + RUN_UP > target {
                break;
            }
            start += samples;
            next += 1;
        }
        Self {
            run,
            decoder: OpusDecoder::new(SAMPLE_RATE as i32, OUT_CHANNELS).expect("48 kHz stereo is valid"),
            message,
            next,
            leave_out: target - start,
            pcm: vec![0.0; MAX_PACKET_SAMPLES * OUT_CHANNELS],
            from: 0,
            to: 0,
            at,
            end: None,
        }
    }

    /// Where it is, and how it ended, if it has.
    pub fn status(&self) -> (u32, Option<End>) {
        ((self.at / SAMPLES_PER_MS).min(u64::from(self.message.ms())) as u32, self.end)
    }

    /// Adds what's next to `out`, interleaved stereo.
    pub fn mix(&mut self, out: &mut [f32], gain: f32) {
        let mut out = out;
        while !out.is_empty() && self.end.is_none() {
            if self.from == self.to {
                self.decode();
                continue;
            }
            let n = out.len().min(self.to - self.from);
            for (o, s) in out[..n].iter_mut().zip(&self.pcm[self.from..self.from + n]) {
                *o += s * gain;
            }
            self.from += n;
            self.at += (n / OUT_CHANNELS) as u64;
            out = &mut out[n..];
        }
    }

    fn decode(&mut self) {
        let Some(packet) = self.message.get(self.next) else {
            self.end = Some(End::Finished);
            return;
        };
        self.next += 1;
        let samples = packet_samples(packet).unwrap_or(0);
        let (decoder, pcm) = (&mut self.decoder, &mut self.pcm[..samples * OUT_CHANNELS]);
        // This runs in the speakers' callback, where a panic would take all sound with it.
        let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decoder.decode(packet, samples, pcm)));
        match decoded {
            Ok(Ok(n)) if n == samples && samples > 0 => {
                let left_out = self.leave_out.min(samples as u64);
                self.leave_out -= left_out;
                (self.from, self.to) = (left_out as usize * OUT_CHANNELS, samples * OUT_CHANNELS);
                // Whatever it was made to say, it isn't louder than anything can be.
                self.pcm[..self.to].iter_mut().for_each(|s| *s = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 });
            }
            _ => self.end = Some(End::Broken),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use super::*;

    fn tone(freq: f32, frames: usize) -> Vec<f32> {
        (0..frames * FRAME_SAMPLES).map(|i| 0.4 * (TAU * freq * i as f32 / SAMPLE_RATE as f32).sin()).collect()
    }

    fn record(sound: &[f32], max_bytes: u64) -> Recording {
        let mut recorder = Recorder::new(1, max_bytes);
        sound.as_chunks::<FRAME_SAMPLES>().0.iter().for_each(|frame| {
            recorder.push(frame, 1, -10.0);
        });
        recorder.finish()
    }

    fn file(sound: &[f32]) -> Vec<u8> {
        record(sound, MAX_BYTES).into_file(7).unwrap()
    }

    /// Plays all of it from `from_ms`: the left side, and how it ended.
    fn play(message: VoiceMessage, from_ms: u32) -> (Vec<f32>, End) {
        let mut player = Player::new(1, Arc::new(message), from_ms);
        let (mut heard, start) = (Vec::new(), player.at);
        for _ in 0..MAX_FRAMES + 10 {
            let mut tick = [0.0; FRAME_SAMPLES * 2];
            player.mix(&mut tick, 1.0);
            heard.extend(tick.iter().step_by(2));
            if let Some(end) = player.status().1 {
                heard.truncate((player.at - start) as usize);
                return (heard, end);
            }
        }
        panic!("it never ends");
    }

    /// How much of `got` is `sent`, from 0 to 1, when it's at most `shift` samples late.
    fn likeness(sent: &[f32], got: &[f32], shift: usize) -> f32 {
        let power = |s: &[f32]| s.iter().map(|x| x * x).sum::<f32>().sqrt();
        (0..=shift)
            .map(|late| {
                let n = sent.len().min(got.len() - late);
                let (a, b) = (&sent[..n], &got[late..late + n]);
                a.iter().zip(b).map(|(a, b)| a * b).sum::<f32>() / (power(a) * power(b))
            })
            .fold(0.0, f32::max)
    }

    /// Changes a file's page and puts its checksum right again.
    fn tamper(file: &[u8], page: usize, change: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut starts: Vec<usize> =
            file.windows(5).enumerate().filter(|(_, w)| w == b"OggS\0").map(|(i, _)| i).collect();
        starts.push(file.len());
        let mut changed = file[starts[page]..starts[page + 1]].to_vec();
        change(&mut changed);
        let sum = checksum(&changed);
        changed[22..26].copy_from_slice(&sum.to_le_bytes());
        [&file[..starts[page]], &changed, &file[starts[page + 1]..]].concat()
    }

    #[test]
    fn names_say_how_long_and_are_recognised() {
        assert_eq!(file_name(65_400), "Voice message 1m05s.ogg");
        assert_eq!(file_name(20), "Voice message 0m01s.ogg");
        assert_eq!(claimed_ms("Voice message 1m05s.ogg"), Some(65_000));
        assert_eq!(claimed_ms(&file_name(MAX_MS)), Some(MAX_MS));
        assert_eq!(fireside_proto::attachment::clean_name(&file_name(MAX_MS)), file_name(MAX_MS));
        for other in [
            "Voice message.ogg",
            "Voice message 1m5s.ogg",
            "Voice message 0m00s.ogg",
            "Voice message 1m65s.ogg",
            "Voice message 9m00s.ogg",
            "Voice message +1m05s.ogg",
            "Voice message 99999999999m05s.ogg",
            "Voice message 71582789m00s.ogg",
            "Voice message 1m05s.mp3",
            "song.ogg",
        ] {
            assert_eq!(claimed_ms(other), None, "{other}");
        }
    }

    #[test]
    fn what_is_recorded_is_what_plays() {
        let sound = tone(330.0, 100);
        let message = VoiceMessage::parse(&file(&sound)).unwrap();
        assert_eq!(message.ms(), 2000 - 7, "less what the encoder adds");
        let waveform = message.waveform.unwrap();
        assert!(waveform.iter().all(|&b| b == waveform[1]) && waveform[1] > 10, "{waveform:?}");
        let (heard, end) = play(message, 0);
        assert_eq!(end, End::Finished);
        assert!(likeness(&sound, &heard, 480) > 0.98, "{}", likeness(&sound, &heard, 480));
    }

    #[test]
    fn plays_from_anywhere() {
        // A tone, then another.
        let sound = [tone(300.0, 100), tone(700.0, 100)].concat();
        let file = file(&sound);
        let (all, _) = play(VoiceMessage::parse(&file).unwrap(), 0);
        let (later, _) = play(VoiceMessage::parse(&file).unwrap(), 2500);
        assert_eq!(later.len(), all.len() - 2500 * 48);
        assert!(likeness(&all[2500 * 48..], &later, 0) > 0.99);
        let (end, how) = play(VoiceMessage::parse(&file).unwrap(), 100_000);
        assert!(end.is_empty() && how == End::Finished);
    }

    #[test]
    fn stops_at_the_limits_and_keeps_what_there_is() {
        let mut recorder = Recorder::new(1, MAX_BYTES);
        let sound = tone(200.0, 1);
        let capacity = (recorder.packets.capacity(), recorder.levels.capacity());
        let (mut frames, mut last) = (0, 0);
        while !recorder.is_full() {
            last = recorder.push(&sound, 1, -10.0).map_or(last, |p| p.ms);
            frames += 1;
        }
        assert_eq!((frames, last), (MAX_FRAMES, MAX_MS));
        assert_eq!(capacity, (recorder.packets.capacity(), recorder.levels.capacity()), "nothing grew");
        assert_eq!(recorder.push(&sound, 1, -10.0), None);
        let recording = recorder.finish();
        assert!(recording.full);
        let file = recording.into_file(7).unwrap();
        assert!((file.len() as u64) < MAX_BYTES / 2, "{} bytes", file.len());
        assert!(VoiceMessage::parse(&file).unwrap().ms() > MAX_MS - 20);

        // A server that takes little.
        let recording = record(&tone(200.0, MAX_FRAMES), LEAST_BYTES);
        assert!(recording.full && recording.ms() > 2000, "{} ms", recording.ms());
        let file = recording.into_file(7).unwrap();
        assert!(file.len() as u64 <= LEAST_BYTES && file.len() as u64 > LEAST_BYTES * 9 / 10, "{} bytes", file.len());
        VoiceMessage::parse(&file).unwrap();
    }

    #[test]
    fn nothing_recorded_is_no_file() {
        assert_eq!(Recorder::new(1, MAX_BYTES).finish().into_file(7), None);
    }

    #[test]
    fn damaged_and_made_up_files_are_refused() {
        let good = file(&tone(330.0, 120));
        assert!(VoiceMessage::parse(&good).is_ok());
        for len in 0..good.len() {
            assert!(VoiceMessage::parse(&good[..len]).is_err(), "cut to {len}");
        }
        for at in (0..good.len()).step_by(3) {
            let mut bad = good.clone();
            bad[at] ^= 0x10;
            assert!(VoiceMessage::parse(&bad).is_err(), "changed at {at}");
        }
        assert!(VoiceMessage::parse(&[good.clone(), good.clone()].concat()).is_err(), "more after the end");
        assert!(VoiceMessage::parse(&vec![0; MAX_BYTES as usize + 1]).unwrap_err().contains("too big"));
        assert!(VoiceMessage::parse(b"RIFF....WAVE").is_err());
        // The checksums are right, and what's in it isn't.
        for (what, page, at, to) in [
            ("three channels", 0, 28 + 9, 3),
            ("another layout", 0, 28 + 18, 1),
            ("another version", 0, 28 + 8, 2),
            ("no comments", 1, 28, b'X'),
            ("another stream", 2, 14, 99),
            ("a page missing", 2, 18, 3),
            ("a new start", 2, 5, FIRST),
            ("the rest of nothing", 2, 5, CONTINUED),
        ] {
            assert!(VoiceMessage::parse(&tamper(&good, page, |p| p[at] = to)).is_err(), "{what}");
        }
    }

    /// The claims in it don't matter: what counts is what the packets hold.
    #[test]
    fn a_long_one_in_a_small_file_is_refused() {
        let mut out = Vec::new();
        page(&mut out, FIRST, 0, 7, 0, &[b"OpusHead\x01\x01\0\0\0\0\0\0\0\0\0"]);
        page(&mut out, 0, 0, 7, 1, &[b"OpusTags"]);
        // 120 ms of nothing in 2 bytes, for ten minutes, said to last no time.
        let packet: &[u8] = &[(31 << 3) | 3, 6];
        for number in 0..50 {
            page(&mut out, if number == 49 { LAST } else { 0 }, 0, 7, number + 2, &[packet; 100]);
        }
        assert!(out.len() < 20_000);
        assert_eq!(VoiceMessage::parse(&out).unwrap_err(), TOO_LONG);
    }

    /// Whatever is in the packets, playing it ends, and nothing worse.
    #[test]
    fn noise_for_packets_never_hurts() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 24) as u8
        };
        let (mut broken, mut finished) = (0, 0);
        for round in 0..400 {
            let packets: Vec<Vec<u8>> =
                (0..6).map(|_| (0..2 + usize::from(random()) * (1 + round % 3)).map(|_| random()).collect()).collect();
            let packets: Vec<&[u8]> =
                packets.iter().map(Vec::as_slice).filter(|p| packet_samples(p).is_some()).collect();
            if packets.is_empty() {
                continue;
            }
            let mut out = Vec::new();
            page(&mut out, FIRST, 0, 7, 0, &[b"OpusHead\x01\x02\0\0\0\0\0\0\0\0\0"]);
            page(&mut out, 0, 0, 7, 1, &[b"OpusTags"]);
            page(&mut out, LAST, 0, 7, 2, &packets);
            let (heard, end) = play(VoiceMessage::parse(&out).unwrap(), 0);
            assert!(heard.iter().all(|s| s.abs() <= 1.0));
            *(if end == End::Broken { &mut broken } else { &mut finished }) += 1;
        }
        println!("{broken} broken, {finished} played to the end");
        assert!(broken > 0);
    }
}
