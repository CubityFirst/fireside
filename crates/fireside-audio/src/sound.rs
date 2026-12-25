//! Soundboard clips (see [`fireside_proto::sound`]): made from an audio file someone picked, and
//! decoded for playing.

use std::io::{Cursor, ErrorKind};

use fireside_proto::sound::{self, MAX_CLIP_MS};
use fireside_proto::voice::MAX_OPUS_PAYLOAD;
use opus_rs::{Application, Bandwidth, OpusEncoder, Signal};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::codec::Decoder;
use crate::resample::Resampler;
use crate::{FRAME_SAMPLES, SAMPLE_RATE};

/// File types [`from_file`] reads, as extensions, for file pickers.
pub const EXTENSIONS: &[&str] = &["mp3", "wav", "ogg", "flac"];
/// Clips are coded at this many bits per second for each channel. Five seconds of stereo comes to
/// about 60 KB, well under [`sound::MAX_CLIP_BYTES`].
const BITRATE_PER_CHANNEL: i32 = 48_000;
/// A file longer than a clip can be is cut, fading out over this many milliseconds.
const FADE_MS: usize = 50;
/// Fewer samples a second than any real file has. Each would be stretched into so many at 48 kHz
/// that a damaged file could take hundreds of megabytes.
const LEAST_RATE: u32 = 1_000;
const UNREADABLE: &str = "Fireside can't read that file. Sounds can be MP3, WAV, Ogg Vorbis or FLAC.";

/// A clip from an audio file (one of [`EXTENSIONS`]): its first [`MAX_CLIP_MS`], mono or stereo
/// as the file is.
pub fn from_file(bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    if is_broken_wav(&bytes) {
        return Err(UNREADABLE.to_owned());
    }
    // Symphonia panics on some damaged files.
    let read = std::panic::catch_unwind(|| read(bytes));
    let (pcm, channels) = read.unwrap_or_else(|_| Err(UNREADABLE.to_owned()))?;
    encode(&pcm, channels)
}

/// A clip as 48 kHz interleaved stereo, or `None` if it isn't one.
pub fn decode(clip: &[u8]) -> Option<Vec<f32>> {
    let packets = sound::unpack(clip).ok()?;
    let mut decoder = Decoder::new();
    let mut out = Vec::new();
    for packet in packets {
        out.extend_from_slice(decoder.decode(packet));
    }
    Some(out)
}

/// A WAV file that claims 0 samples a second. Symphonia panics on it, and in browsers a panic
/// can't be caught.
fn is_broken_wav(bytes: &[u8]) -> bool {
    // Symphonia finds a WAV after something else too.
    let riff = bytes.windows(4).position(|w| w == b"RIFF");
    riff.is_some_and(|at| {
        let format = bytes[at..].windows(16).find(|chunk| chunk.starts_with(b"fmt "));
        format.is_some_and(|chunk| chunk.ends_with(&[0; 4]))
    })
}

/// The start of an audio file as 48 kHz samples, interleaved, and how many channels (1 or 2:
/// beyond two, the first two).
fn read(bytes: Vec<u8>) -> Result<(Vec<f32>, usize), String> {
    let source = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let probed = symphonia::default::get_probe()
        .format(&Hint::new(), source, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|_| UNREADABLE.to_owned())?;
    let mut format = probed.format;
    let track = format.default_track().ok_or(UNREADABLE)?;
    let (track_id, rate) = (track.id, track.codec_params.sample_rate.ok_or(UNREADABLE)?);
    if rate < LEAST_RATE {
        return Err(UNREADABLE.to_owned());
    }
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|_| UNREADABLE.to_owned())?;
    // Enough to fill a clip once resampled, at the file's own rate.
    let wanted = (rate as usize * MAX_CLIP_MS).div_ceil(1000);
    let (mut pcm, mut channels) = (Vec::new(), 0);
    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => break,
            Err(_) if !pcm.is_empty() => break,
            Err(_) => return Err(UNREADABLE.to_owned()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            // A damaged packet: skip it.
            Err(Error::DecodeError(_)) => continue,
            Err(_) => return Err(UNREADABLE.to_owned()),
        };
        let spec = *decoded.spec();
        let n = spec.channels.count();
        if n == 0 {
            continue;
        }
        if channels == 0 {
            channels = n.min(2);
        }
        let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        buffer.copy_interleaved_ref(decoded);
        for frame in buffer.samples().chunks_exact(n) {
            match channels {
                1 => pcm.push(frame[0]),
                _ => pcm.extend_from_slice(&[frame[0], *frame.get(1).unwrap_or(&frame[0])]),
            }
        }
        if pcm.len() >= wanted * channels {
            break;
        }
    }
    if pcm.is_empty() {
        return Err("That file has no sound in it.".to_owned());
    }
    let mut out = Vec::with_capacity(SAMPLE_RATE as usize * MAX_CLIP_MS / 1000 * channels);
    Resampler::with_channels(rate, SAMPLE_RATE, channels).process(&pcm, &mut out);
    let most = SAMPLE_RATE as usize * MAX_CLIP_MS / 1000 * channels;
    if out.len() > most {
        out.truncate(most);
        let fade = SAMPLE_RATE as usize * FADE_MS / 1000;
        let start = out.len() - fade * channels;
        for (i, frame) in out[start..].chunks_exact_mut(channels).enumerate() {
            let gain = 1.0 - (i + 1) as f32 / fade as f32;
            frame.iter_mut().for_each(|s| *s *= gain);
        }
    }
    Ok((out, channels))
}

/// Opus-codes 48 kHz interleaved samples into a clip, in 20 ms packets.
fn encode(pcm: &[f32], channels: usize) -> Result<Vec<u8>, String> {
    let mut encoder = OpusEncoder::new(SAMPLE_RATE as i32, channels, Application::Audio)
        .map_err(|e| format!("Couldn't encode the sound: {e}"))?;
    encoder.complexity = 10;
    encoder.use_cbr = false;
    encoder.bitrate_bps = BITRATE_PER_CHANNEL * channels as i32;
    encoder.set_signal(Signal::Music);
    encoder.set_bandwidth(Bandwidth::Fullband);
    let mut frame = vec![0.0; FRAME_SAMPLES * channels];
    let mut out = vec![0; MAX_OPUS_PAYLOAD];
    let mut packets = Vec::new();
    for chunk in pcm.chunks(frame.len()) {
        // The last one is padded with silence.
        frame[..chunk.len()].copy_from_slice(chunk);
        frame[chunk.len()..].fill(0.0);
        let len =
            encoder.encode(&frame, FRAME_SAMPLES, &mut out).map_err(|e| format!("Couldn't encode the sound: {e}"))?;
        if len > 0 {
            packets.push(out[..len].to_vec());
        }
    }
    let clip = sound::pack(packets.iter().map(Vec::as_slice));
    sound::validate(&clip).map_err(|why| format!("Couldn't make a sound of that file: {why}."))?;
    Ok(clip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vad::level_db;

    /// A 16-bit PCM WAV file of a 440 Hz tone.
    fn wav(rate: u32, channels: u16, secs: f32) -> Vec<u8> {
        let frames = (rate as f32 * secs) as u32;
        let data_len = frames * u32::from(channels) * 2;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        out.extend_from_slice(&(channels * 2).to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..frames {
            let s = (0.3 * (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin() * 32767.0) as i16;
            for _ in 0..channels {
                out.extend_from_slice(&s.to_le_bytes());
            }
        }
        out
    }

    #[test]
    fn files_become_clips_that_play_back() {
        let clip = from_file(wav(44_100, 1, 1.0)).unwrap();
        let pcm = decode(&clip).unwrap();
        // Stereo out, a second long (to the next 20 ms), and about as loud as it went in.
        assert_eq!(pcm.len(), SAMPLE_RATE as usize * 2);
        assert!(level_db(&pcm[SAMPLE_RATE as usize / 2..SAMPLE_RATE as usize]) > -20.0);
    }

    #[test]
    fn long_files_are_cut_to_a_clip() {
        let clip = from_file(wav(48_000, 2, 7.0)).unwrap();
        assert!(clip.len() <= sound::MAX_CLIP_BYTES);
        let pcm = decode(&clip).unwrap();
        assert_eq!(pcm.len(), SAMPLE_RATE as usize * MAX_CLIP_MS / 1000 * 2);
        // Faded out rather than cut off.
        let middle = level_db(&pcm[pcm.len() / 2..pcm.len() / 2 + FRAME_SAMPLES]);
        assert!(level_db(&pcm[pcm.len() - FRAME_SAMPLES..]) < middle - 12.0);
    }

    #[test]
    fn other_files_are_refused() {
        assert!(from_file(b"not audio at all".to_vec()).is_err());
        assert_eq!(decode(b"FSD1\x01"), None);
    }

    #[test]
    fn damaged_wavs_are_refused() {
        let unreadable = Err(UNREADABLE.to_owned());
        for rate in [0, 1, 500] {
            assert_eq!(from_file(wav(rate, 1, 20.0)), unreadable, "{rate} Hz");
        }
        // Refused before Symphonia, which panics on them.
        assert!(is_broken_wav(&wav(0, 1, 1.0)));
        assert!(is_broken_wav(&[b"junk".to_vec(), wav(0, 1, 1.0)].concat()));
    }
}
