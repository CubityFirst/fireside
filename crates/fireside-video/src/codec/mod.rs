//! H.264, encoded and decoded by the graphics card where that works and by the processor everywhere
//! else.
//!
//! - **Processor** ([`software`]): OpenH264 (Cisco's BSD-licensed codec, compiled from source by the
//!   `openh264` crate with just a C/C++ compiler, so every platform builds it without cmake or
//!   system libraries).
//! - **Graphics card** ([`hardware`] and [`hardware_decode`], Windows only): the encoder and decoder
//!   in NVIDIA, AMD and Intel hardware, through Media Foundation. They take a small part of the
//!   processor time, and encoding looks better at the same bitrate.
//!
//! An [`Encoder`] starts with OpenH264, which is ready at once, and moves to the graphics card when
//! that is (it takes about half a second). If it fails later, OpenH264 takes over again. Either
//! way the stream carries on from a keyframe, and viewers can't tell. A [`Decoder`] does the same,
//! for pictures big enough to be worth it.
//!
//! AV1 ([`Av1Encoder`], [`Av1Decoder`]) is only ever done by the graphics card, for those who have one
//! that can. See `fireside_proto::video` for how it goes along with H.264.

#[cfg(windows)]
mod hardware;
#[cfg(windows)]
mod hardware_decode;
#[cfg(windows)]
mod media_foundation;
#[cfg(windows)]
mod media_foundation_decode;
#[cfg(windows)]
mod nal;
mod software;

use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
use fireside_proto::video::Codec;
use software::{Software, SoftwareDecoder};

/// The finest a camera may be encoded, as an H.264 quantiser (lower is finer). Below it, the bits
/// mostly go on sensor noise.
const CAMERA_MIN_QP: u32 = 24;

/// Whether new encoders may use the graphics card. Off in this crate's own tests, which are about
/// how the rest behaves, except those that ask for it.
static HARDWARE: AtomicBool = AtomicBool::new(!cfg!(test));

/// Lets encoders use the graphics card, or not. Streams already running follow with their next
/// frame.
pub fn set_hardware_encoding(on: bool) {
    HARDWARE.store(on, Ordering::Relaxed);
}

/// The same for decoders.
static HARDWARE_DECODE: AtomicBool = AtomicBool::new(!cfg!(test));

/// Lets decoders use the graphics card, or not. Streams already playing follow with their next
/// frame.
pub fn set_hardware_decoding(on: bool) {
    HARDWARE_DECODE.store(on, Ordering::Relaxed);
}

/// Whether decoders may use the graphics card.
pub fn hardware_decoding() -> bool {
    HARDWARE_DECODE.load(Ordering::Relaxed)
}

/// Whether this build can encode and decode on the graphics card at all.
pub const HARDWARE_VIDEO: bool = cfg!(windows);

/// One encoded access unit (Annex B NAL units).
#[derive(Debug, Clone)]
pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// What's in the picture, which decides where the bits go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Content {
    /// A screen or window, which may spend the whole bitrate on sharp text.
    Screen,
    /// A camera, which stays under the bitrate once the picture is good enough.
    Camera,
}

/// What an encoder is made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Format {
    width: u32,
    height: u32,
    fps: u32,
    content: Content,
}

/// An H.264 encoder for one size and frame rate. Make a new one to change either.
pub struct Encoder {
    format: Format,
    bitrate: u32,
    /// Gone while the graphics card does the work.
    software: Option<Software>,
    /// Gone if there's none, it failed, or it's turned off.
    #[cfg(windows)]
    hardware: Option<hardware::Hardware>,
    /// What [`HARDWARE`] was when this was made.
    may_use_hardware: bool,
}

impl Encoder {
    /// An encoder for a screen or window.
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, String> {
        let on = HARDWARE.load(Ordering::Relaxed);
        Self::with(Format { width, height, fps, content: Content::Screen }, bitrate, on)
    }

    /// An encoder for a camera.
    pub fn camera(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, String> {
        let on = HARDWARE.load(Ordering::Relaxed);
        Self::with(Format { width, height, fps, content: Content::Camera }, bitrate, on)
    }

    fn with(format: Format, bitrate: u32, may_use_hardware: bool) -> Result<Self, String> {
        Ok(Self {
            format,
            bitrate,
            software: Some(Software::new(format, bitrate)?),
            #[cfg(windows)]
            hardware: may_use_hardware.then(|| hardware::Hardware::start(Codec::H264, format, bitrate)),
            may_use_hardware,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.format.width, self.format.height)
    }

    /// Bits per second it aims for.
    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// Whether the graphics card encoded the last frame.
    pub fn on_hardware(&self) -> bool {
        self.software.is_none()
    }

    /// Whether [`set_hardware_encoding`] has changed since this was made, so a new one is due.
    pub fn outdated(&self) -> bool {
        self.may_use_hardware != HARDWARE.load(Ordering::Relaxed)
    }

    /// Changes the bitrate from the next frame on, without a keyframe. An encoder that hasn't
    /// encoded anything yet refuses.
    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<(), String> {
        if let Some(software) = &mut self.software {
            software.set_bitrate(bitrate)?;
        }
        // The graphics card is told with the next frame.
        self.bitrate = bitrate;
        Ok(())
    }

    /// Encodes one I420 frame (`width * height * 3 / 2` bytes). `None` when the encoder skipped
    /// it to stay within the bitrate.
    #[cfg_attr(not(windows), allow(unused_mut))]
    pub fn encode(&mut self, i420: &[u8], mut keyframe: bool, at_ms: u64) -> Result<Option<Encoded>, String> {
        let (w, h) = (self.format.width as usize, self.format.height as usize);
        if i420.len() != w * h * 3 / 2 {
            return Err(format!("frame is {} bytes, expected {}", i420.len(), w * h * 3 / 2));
        }
        #[cfg(windows)]
        if let Some(hardware) = &mut self.hardware {
            match hardware.encode(i420, keyframe, at_ms, self.bitrate) {
                Ok(hardware::Outcome::NotReady) => {}
                Ok(hardware::Outcome::Done(encoded)) => {
                    self.software = None;
                    return Ok(encoded);
                }
                Err(e) => {
                    tracing::info!("encoding on the processor: {e}");
                    self.hardware = None;
                    // Nothing OpenH264 makes can build on the graphics card's frames.
                    keyframe |= self.software.is_none();
                }
            }
        }
        let software = match &mut self.software {
            Some(software) => software,
            none => none.insert(Software::new(self.format, self.bitrate)?),
        };
        software.encode(i420, keyframe, at_ms)
    }
}

/// Pictures from this size on (in pixels) are worth starting the graphics card for. OpenH264 gets
/// through smaller ones easily, and needs a third of the memory.
#[cfg(windows)]
const HARDWARE_DECODING_FROM: u32 = 1280 * 720;

/// An H.264 decoder producing RGBA.
pub struct Decoder {
    /// Gone while the graphics card does the work.
    software: Option<SoftwareDecoder>,
    #[cfg(windows)]
    hardware: Option<hardware_decode::Hardware>,
    /// The graphics card has failed at this stream.
    #[cfg(windows)]
    given_up: bool,
}

impl Decoder {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            software: Some(SoftwareDecoder::new()?),
            #[cfg(windows)]
            hardware: None,
            #[cfg(windows)]
            given_up: false,
        })
    }

    /// Whether the graphics card decoded the last frame.
    pub fn on_hardware(&self) -> bool {
        self.software.is_none()
    }

    /// Decodes one access unit. With `rgba`, also converts the picture into it (resized to
    /// `w * h * 4`); skip that for frames nobody will see. Returns the picture size, or `None`
    /// if the decoder has no picture yet. After an error it has to go on from a keyframe.
    pub fn decode(&mut self, data: &[u8], rgba: Option<&mut Vec<u8>>) -> Result<Option<(u32, u32)>, String> {
        self.decode_with(data, rgba, HARDWARE_DECODE.load(Ordering::Relaxed))
    }

    #[cfg(not(windows))]
    fn decode_with(&mut self, data: &[u8], rgba: Option<&mut Vec<u8>>, _: bool) -> Result<Option<(u32, u32)>, String> {
        self.software()?.decode(data, rgba, None)
    }

    #[cfg(windows)]
    fn decode_with(
        &mut self,
        data: &[u8],
        mut rgba: Option<&mut Vec<u8>>,
        may_use_hardware: bool,
    ) -> Result<Option<(u32, u32)>, String> {
        if !may_use_hardware {
            self.given_up = false;
            self.hardware = None;
            if self.software.is_none() {
                self.software()?;
                // OpenH264 can only start there.
                if !nal::is_keyframe(data) {
                    return Err("moving to the processor".into());
                }
            }
        }
        if let Some(hardware) = &mut self.hardware {
            let leads = self.software.is_none();
            match if leads { Ok(true) } else { hardware.caught_up() } {
                Ok(true) => {
                    self.software = None;
                    let keyframe = nal::is_keyframe(data);
                    match hardware.decode(data, rgba.as_deref_mut()) {
                        Ok(Some(size)) => return Ok(Some(size)),
                        // Nothing to make of it, and that isn't the graphics card's fault.
                        Ok(None) if !keyframe => return Err("a frame gave no picture".into()),
                        Ok(None) => self.give_up("a keyframe gave no picture"),
                        Err(e) if !keyframe => {
                            self.give_up(&e);
                            return Err(e);
                        }
                        // OpenH264 can go on right here.
                        Err(e) => self.give_up(&e),
                    }
                }
                Ok(false) => {}
                Err(e) => self.give_up(&e),
            }
        }
        let begins = self.hardware.as_ref().is_some_and(|h| h.begins_at(data));
        let mut plane = Vec::new();
        let size = self.software()?.decode(data, rgba, begins.then_some(&mut plane))?;
        match (&mut self.hardware, size) {
            (Some(hardware), size) => {
                let picture = size.filter(|_| begins).map(|size| hardware_decode::Luma { size, plane });
                hardware.follow(data, picture);
            }
            (none, Some((w, h))) if may_use_hardware && !self.given_up && w * h >= HARDWARE_DECODING_FROM => {
                *none = Some(hardware_decode::Hardware::start(Codec::H264));
            }
            _ => {}
        }
        Ok(size)
    }

    #[cfg(windows)]
    fn give_up(&mut self, why: &str) {
        tracing::info!("decoding on the processor: {why}");
        self.hardware = None;
        self.given_up = true;
    }

    fn software(&mut self) -> Result<&mut SoftwareDecoder, String> {
        Ok(match &mut self.software {
            Some(software) => software,
            none => none.insert(SoftwareDecoder::new()?),
        })
    }
}

/// An AV1 encoder for one size and frame rate, on the graphics card. There's none for the
/// processor: H.264 does for everyone.
pub struct Av1Encoder {
    #[cfg(windows)]
    hardware: hardware::Hardware,
    size: (u32, u32),
}

/// What became of a picture.
#[derive(Debug)]
pub enum Av1Outcome {
    /// It's still starting.
    NotReady,
    /// `None` if it was skipped to stay within the bitrate.
    Done(Option<Encoded>),
}

impl Av1Encoder {
    /// Starts one, for a screen or window. It's ready after about a second.
    #[cfg(windows)]
    pub fn start(width: u32, height: u32, fps: u32, bitrate: u32) -> Self {
        let format = Format { width, height, fps, content: Content::Screen };
        Self { hardware: hardware::Hardware::start(Codec::Av1, format, bitrate), size: (width, height) }
    }

    #[cfg(not(windows))]
    pub fn start(width: u32, height: u32, _: u32, _: u32) -> Self {
        Self { size: (width, height) }
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Encodes one I420 picture of its size, aiming for `bitrate` from there on. The first is a
    /// keyframe. After an error this is no use any more.
    #[cfg(windows)]
    pub fn encode(&mut self, i420: &[u8], keyframe: bool, at_ms: u64, bitrate: u32) -> Result<Av1Outcome, String> {
        Ok(match self.hardware.encode(i420, keyframe, at_ms, bitrate)? {
            hardware::Outcome::NotReady => Av1Outcome::NotReady,
            hardware::Outcome::Done(encoded) => Av1Outcome::Done(encoded),
        })
    }

    #[cfg(not(windows))]
    pub fn encode(&mut self, _: &[u8], _: bool, _: u64, _: u32) -> Result<Av1Outcome, String> {
        Err("there's no AV1 encoder on this system".into())
    }
}

/// Whether a screen or window of this size is worth sending in AV1, and this computer looks able to.
/// The first call only starts finding out, so ask again later.
pub fn offers_av1(width: u32, height: u32) -> bool {
    width * height >= AV1_FROM && HARDWARE.load(Ordering::Relaxed) && has_av1_encoder()
}

/// Pictures from this size on (in pixels) are worth the memory a second codec takes.
const AV1_FROM: u32 = 1280 * 720;

#[cfg(windows)]
fn has_av1_encoder() -> bool {
    use std::sync::Once;
    static LOOK: Once = Once::new();
    static FOUND: AtomicBool = AtomicBool::new(false);
    // On a thread of its own, since drivers may take their time.
    LOOK.call_once(|| {
        let look = || {
            let _mf = crate::media_foundation::Mf::start()?;
            media_foundation::encoders(Codec::Av1).map_err(|e| e.to_string())
        };
        let _ = std::thread::Builder::new().spawn(move || {
            FOUND.store(look().is_ok_and(|found: Vec<_>| !found.is_empty()), Ordering::Relaxed);
        });
    });
    FOUND.load(Ordering::Relaxed)
}

#[cfg(not(windows))]
fn has_av1_encoder() -> bool {
    false
}

/// An AV1 decoder on the graphics card, producing RGBA. Elsewhere there's none: such viewers get
/// H.264.
pub struct Av1Decoder {
    #[cfg(windows)]
    hardware: hardware_decode::Hardware,
}

impl Av1Decoder {
    /// Starts one. See [`Self::is_ready`]. Whether it may use the graphics card
    /// ([`hardware_decoding`]) is for the caller to ask.
    pub fn start() -> Self {
        Self {
            #[cfg(windows)]
            hardware: hardware_decode::Hardware::start(Codec::Av1),
        }
    }

    /// Whether it can decode by now. After an error this is no use any more.
    pub fn is_ready(&mut self) -> Result<bool, String> {
        #[cfg(windows)]
        return self.hardware.is_ready();
        #[cfg(not(windows))]
        Err("there's no AV1 decoder on this system".into())
    }

    /// Decodes one temporal unit, once it's ready, as [`Decoder::decode`] does. `None` if it gave no
    /// picture. After an error this is no use any more.
    #[cfg(windows)]
    pub fn decode(&mut self, data: &[u8], rgba: Option<&mut Vec<u8>>) -> Result<Option<(u32, u32)>, String> {
        self.hardware.decode(data, rgba)
    }

    #[cfg(not(windows))]
    pub fn decode(&mut self, _: &[u8], _: Option<&mut Vec<u8>>) -> Result<Option<(u32, u32)>, String> {
        Err("there's no AV1 decoder on this system".into())
    }
}

/// A sensible bitrate for screen content at this size and frame rate, capped at `max`.
pub fn bitrate_for(width: u32, height: u32, fps: u32, max: u32) -> u32 {
    // About 0.07 bits per pixel per frame: crisp text at 30 fps, a little soft in fast motion.
    let ideal = (width as f64 * height as f64 * fps.max(1) as f64 * 0.07) as u32;
    // Stay a little under the server's cap so its bucket never has to drop frames.
    ideal.clamp(300_000, 50_000_000).min(max / 10 * 9).max(100_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert;
    use crate::synthetic::TestPattern;

    #[test]
    fn encodes_and_decodes_a_moving_pattern() {
        let (w, h) = (320u32, 192u32);
        let mut pattern = TestPattern::new(w, h);
        let mut enc = Encoder::new(w, h, 30, 1_000_000).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut i420 = Vec::new();
        let mut rgba = Vec::new();
        let mut keyframes = 0;
        for i in 0..20u64 {
            let frame = pattern.render(i * 33);
            convert::bgra_to_i420(&frame, w, h, w as usize * 4, &mut i420);
            let Some(out) = enc.encode(&i420, i == 10, i * 33).unwrap() else { continue };
            keyframes += out.keyframe as u32;
            if i == 0 || i == 10 {
                assert!(out.keyframe, "frame {i} should be a keyframe");
            }
            let size = dec.decode(&out.data, Some(&mut rgba)).unwrap();
            assert_eq!(size, Some((w, h)));
        }
        assert!(keyframes >= 2);
        // The decoded picture looks like the source (lossy, so roughly).
        let mut src = pattern.render(19 * 33);
        convert::bgra_to_rgba(&mut src);
        let err: u64 = src.iter().zip(&rgba).map(|(a, b)| (*a as i64 - *b as i64).unsigned_abs()).sum();
        let mean = err as f64 / src.len() as f64;
        assert!(mean < 12.0, "mean error {mean}");
    }

    #[test]
    fn the_bitrate_changes_while_running_without_a_keyframe() {
        let (w, h, fps) = (640u32, 360u32, 30u32);
        let mut enc = Encoder::new(w, h, fps, 2_000_000).unwrap();
        assert!(enc.set_bitrate(1_000_000).is_err(), "nothing to change before the first frame");
        assert_eq!(enc.bitrate(), 2_000_000);
        let mut dec = Decoder::new().unwrap();
        // Coarse noise that changes every frame, so the encoder always wants more than it has.
        let mut seed = 1u32;
        let (mut frame, mut encoded) = (0u64, 0u32);
        let mut second = |enc: &mut Encoder| {
            let mut bytes = 0;
            for _ in 0..fps {
                let mut i420 = vec![128u8; (w * h * 3 / 2) as usize];
                for y in 0..h as usize {
                    for x in (0..w as usize).step_by(8) {
                        if y % 8 == 0 {
                            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            i420[y * w as usize + x..][..8].fill(96 + (seed >> 26) as u8);
                        } else {
                            let at = y * w as usize + x;
                            i420.copy_within(at - w as usize..at - w as usize + 8, at);
                        }
                    }
                }
                if let Some(out) = enc.encode(&i420, false, frame * 1000 / u64::from(fps)).unwrap() {
                    // Only the first and the safety net's.
                    assert_eq!(out.keyframe, encoded.is_multiple_of(fps * 10), "frame {frame}, {encoded} encoded");
                    encoded += 1;
                    assert_eq!(dec.decode(&out.data, None).unwrap(), Some((w, h)));
                    bytes += out.data.len() as u32;
                }
                frame += 1;
            }
            bytes * 8
        };
        // Down, down to a crawl, and back up to more than it started with.
        for bitrate in [2_000_000, 1_000_000, 300_000, 3_000_000] {
            if bitrate != enc.bitrate() {
                enc.set_bitrate(bitrate).unwrap();
            }
            assert_eq!(enc.bitrate(), bitrate);
            second(&mut enc);
            // Few frames fit in a second at the lowest one, so it's only right on average.
            let sent = (0..3).map(|_| second(&mut enc)).sum::<u32>() / 3;
            assert!((bitrate / 2..bitrate / 4 * 5).contains(&sent), "sent {sent} aiming for {bitrate}");
        }
    }

    #[test]
    fn viewers_can_join_after_the_bitrate_went_up() {
        // Started small, then far past what its H.264 level was picked for.
        let (w, h) = (320u32, 192u32);
        let mut pattern = TestPattern::new(w, h);
        let mut enc = Encoder::new(w, h, 30, 100_000).unwrap();
        let mut early = Decoder::new().unwrap();
        let mut late = Decoder::new().unwrap();
        let mut i420 = Vec::new();
        for i in 0..12u64 {
            convert::bgra_to_i420(&pattern.render(i * 33), w, h, w as usize * 4, &mut i420);
            if i == 4 {
                enc.set_bitrate(20_000_000).unwrap();
            }
            let Some(out) = enc.encode(&i420, i == 8, i * 33).unwrap() else { continue };
            assert_eq!(early.decode(&out.data, None).unwrap(), Some((w, h)), "frame {i}");
            if i >= 8 {
                assert_eq!(late.decode(&out.data, None).unwrap(), Some((w, h)), "frame {i}, joined late");
            }
        }
    }

    #[test]
    fn a_new_decoder_starts_at_a_keyframe() {
        let (w, h) = (160u32, 96u32);
        let mut pattern = TestPattern::new(w, h);
        let mut enc = Encoder::new(w, h, 30, 500_000).unwrap();
        let mut i420 = Vec::new();
        let mut frames = Vec::new();
        for i in 0..6u64 {
            convert::bgra_to_i420(&pattern.render(i * 33), w, h, w as usize * 4, &mut i420);
            if let Some(out) = enc.encode(&i420, i == 4, i * 33).unwrap() {
                frames.push(out);
            }
        }
        // Joining late: start from the forced keyframe and everything decodes.
        let start = frames.iter().rposition(|f| f.keyframe).unwrap();
        assert!(start > 0);
        let mut dec = Decoder::new().unwrap();
        for f in &frames[start..] {
            assert_eq!(dec.decode(&f.data, None).unwrap(), Some((w, h)));
        }
    }

    /// Bytes `enc` makes of a still picture with sensor noise, given far more bitrate than it needs.
    fn noise_bytes(mut enc: Encoder) -> usize {
        let (w, h) = enc.size();
        let mut rng = 1u32;
        let mut i420 = vec![128u8; (w * h * 3 / 2) as usize];
        let mut bytes = 0;
        for i in 0..30u64 {
            for (at, y) in i420[..(w * h) as usize].iter_mut().enumerate() {
                rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *y = (60 + at as u32 % w / 4 + (rng >> 24) % 9) as u8;
            }
            bytes += enc.encode(&i420, false, i * 33).unwrap().map_or(0, |out| out.data.len());
        }
        bytes
    }

    #[test]
    fn cameras_dont_spend_the_bitrate_on_noise() {
        let screen = noise_bytes(Encoder::new(320, 192, 30, 4_000_000).unwrap());
        let camera = noise_bytes(Encoder::camera(320, 192, 30, 4_000_000).unwrap());
        assert!(camera * 2 < screen, "camera {camera} bytes, screen {screen}");
    }

    #[test]
    fn bitrate_scales_with_size_and_respects_the_cap() {
        assert!(bitrate_for(1920, 1080, 60, 50_000_000) > bitrate_for(1280, 720, 30, 50_000_000));
        assert_eq!(bitrate_for(3840, 2160, 60, 8_000_000), 7_200_000);
        assert!(bitrate_for(16, 16, 1, 8_000_000) >= 100_000);
    }
}
