//! Encoding on the graphics card, on a thread of its own.
//!
//! The thread is there because drivers can't be relied on: starting one takes about half a second,
//! and a broken one may never answer. [`Hardware::encode`] says "not ready" while it starts and
//! gives up on it if an answer takes too long, so a share never stops for it.
//!
//! The first frame is decoded and compared with its picture before anything is sent. A driver that
//! makes something OpenH264 can't decode (older apps have nothing else), or a wrong picture, is
//! caught there. For AV1 it happens before the first frame, with the graphics card's own decoder.
//!
//! Hardware encoders don't skip frames when they can't stay within the bitrate, as OpenH264 does.
//! With a lot of motion at a low bitrate they send several times too much. So [`Spending`] keeps
//! count, and skips frames for them.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::Duration;

use fireside_proto::av1;
use fireside_proto::video::Codec;

use super::media_foundation::Transform;
use super::media_foundation_decode::Transform as DecodeTransform;
use super::nal;
use super::software::SoftwareDecoder;
use super::{Encoded, Format};
use crate::media_foundation::Mf;

/// Nothing is started before this: while a window is being resized, encoders only last a frame.
const SETTLE: Duration = Duration::from_millis(300);
/// Longest to wait for a frame. Normally it takes a few milliseconds, but a game can keep the
/// graphics card busy.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);

struct Request {
    nv12: Vec<u8>,
    keyframe: bool,
    at_ms: u64,
    bitrate: u32,
}

enum Reply {
    Ready,
    Frame {
        encoded: Encoded,
        /// As the driver made it, padding included.
        made: usize,
        /// The request's, to use again.
        nv12: Vec<u8>,
    },
    Failed(String),
}

pub enum Outcome {
    /// Still starting: encode it some other way.
    NotReady,
    /// `None` if it was skipped to stay within the bitrate.
    Done(Option<Encoded>),
}

/// A hardware encoder. Dropping it doesn't wait for its thread.
pub struct Hardware {
    requests: Sender<Request>,
    replies: Receiver<Reply>,
    ready: bool,
    /// Nothing has been encoded yet.
    first: bool,
    spending: Spending,
    nv12: Vec<u8>,
}

impl Hardware {
    pub fn start(codec: Codec, format: Format, bitrate: u32) -> Self {
        let (requests, inbox) = channel();
        let (outbox, replies) = channel();
        let thread = std::thread::Builder::new().name("fireside-encoder".into());
        // If it can't start, `replies` is closed and the first `encode` says so.
        let _ = thread.spawn(move || run(codec, format, bitrate, &inbox, &outbox));
        Self::new(requests, replies)
    }

    fn new(requests: Sender<Request>, replies: Receiver<Reply>) -> Self {
        Self { requests, replies, ready: false, first: true, spending: Spending::default(), nv12: Vec::new() }
    }

    /// Encodes one I420 picture of the right size. After an error this is no use any more.
    pub fn encode(&mut self, i420: &[u8], keyframe: bool, at_ms: u64, bitrate: u32) -> Result<Outcome, String> {
        const GONE: &str = "the encoder's thread ended";
        if !self.ready {
            match self.replies.try_recv() {
                Ok(Reply::Failed(why)) => return Err(why),
                Ok(_) => self.ready = true,
                Err(TryRecvError::Empty) => return Ok(Outcome::NotReady),
                Err(TryRecvError::Disconnected) => return Err(GONE.into()),
            }
        }
        let keyframe = keyframe || self.first;
        if !self.spending.allows(at_ms, bitrate) && !keyframe {
            return Ok(Outcome::Done(None));
        }
        let mut nv12 = std::mem::take(&mut self.nv12);
        i420_to_nv12(i420, &mut nv12);
        self.requests.send(Request { nv12, keyframe, at_ms, bitrate }).map_err(|_| GONE)?;
        match self.replies.recv_timeout(ANSWER_TIMEOUT) {
            Ok(Reply::Frame { encoded, made, nv12 }) => {
                self.first = false;
                self.nv12 = nv12;
                self.spending.spent(made);
                Ok(Outcome::Done(Some(encoded)))
            }
            Ok(Reply::Failed(why)) => Err(why),
            Err(RecvTimeoutError::Timeout) => Err("the graphics card took too long over a frame".into()),
            Ok(Reply::Ready) | Err(RecvTimeoutError::Disconnected) => Err(GONE.into()),
        }
    }
}

fn run(codec: Codec, format: Format, bitrate: u32, inbox: &Receiver<Request>, outbox: &Sender<Reply>) {
    // Nothing comes before `Reply::Ready`, so this only ends early once nobody wants it.
    if !matches!(inbox.recv_timeout(SETTLE), Err(RecvTimeoutError::Timeout)) {
        return;
    }
    let failed = |why| drop(outbox.send(Reply::Failed(why)));
    let mf = match Mf::start() {
        Ok(mf) => mf,
        Err(e) => return failed(e),
    };
    let mut transform = match Transform::open(&mf, codec, format, bitrate) {
        Ok(transform) => transform,
        Err(e) => return failed(e),
    };
    let mut tidy = match codec {
        Codec::H264 => Tidy::H264(nal::Tidy::default()),
        Codec::Av1 => Tidy::Av1(av1::Tidy::default()),
    };
    // OpenH264 checks the first frame below. For AV1 only the graphics card can, and getting that
    // ready would hold the frame up, so a picture nobody sees comes before.
    if codec == Codec::Av1
        && let Err(e) = test(&mf, &mut transform, &mut tidy, format, bitrate)
    {
        return failed(format!("{} {e}", transform.name));
    }
    tracing::info!("encoding {}x{} with {}", format.width, format.height, transform.name);
    if outbox.send(Reply::Ready).is_err() {
        return;
    }
    let mut checked = codec == Codec::Av1;
    for Request { nv12, keyframe, at_ms, bitrate } in inbox {
        let raw = match transform.encode(&nv12, keyframe, at_ms, bitrate) {
            Ok(raw) => raw,
            Err(e) => return failed(format!("{} failed: {e}", transform.name)),
        };
        let (data, is_keyframe) = tidy.frame(&raw);
        if !checked {
            if let Err(e) = check(&data, is_keyframe, &nv12, format) {
                return failed(format!("{} {e}", transform.name));
            }
            checked = true;
        }
        let encoded = Encoded { data, keyframe: is_keyframe };
        if outbox.send(Reply::Frame { encoded, made: raw.len(), nv12 }).is_err() {
            return;
        }
    }
}

/// Encodes a picture nobody sees and checks what the graphics card's own decoder makes of it.
fn test(mf: &Mf, encoder: &mut Transform, tidy: &mut Tidy, format: Format, bitrate: u32) -> Result<(), String> {
    let (w, h) = (format.width as usize, format.height as usize);
    // Diagonal stripes, so shifted rows show.
    let mut nv12: Vec<u8> = (0..w * h).map(|at| 40 + ((at % w + at / w) / 64 % 4) as u8 * 50).collect();
    nv12.resize(w * h * 3 / 2, 128);
    let raw = encoder.encode(&nv12, true, 0, bitrate).map_err(|e| format!("failed: {e}"))?;
    let (data, keyframe) = tidy.frame(&raw);
    let mut seen = Vec::new();
    let size = DecodeTransform::open(mf, Codec::Av1)?.decode(&data, Some(&mut seen))?;
    if !keyframe || size != Some((format.width, format.height)) {
        return Err(format!("made a picture of {size:?} from one of {w}x{h}"));
    }
    if looks_like(&nv12, &seen, (format.width, format.height)) { Ok(()) } else { Err("makes the wrong picture".into()) }
}

/// Evens out what different graphics cards make.
enum Tidy {
    H264(nal::Tidy),
    Av1(av1::Tidy),
}

impl Tidy {
    /// The frame to send, and whether it's a keyframe.
    fn frame(&mut self, data: &[u8]) -> (Vec<u8>, bool) {
        match self {
            Self::H264(tidy) => tidy.frame(data),
            Self::Av1(tidy) => tidy.frame(data),
        }
    }
}

/// Whether the first frame decodes, straight away, to roughly the picture it was made from.
fn check(data: &[u8], keyframe: bool, nv12: &[u8], format: Format) -> Result<(), String> {
    if !keyframe {
        return Err("didn't start with a keyframe".into());
    }
    let (w, h) = (format.width, format.height);
    let mut luma = Vec::new();
    match SoftwareDecoder::new()?.decode(data, None, Some(&mut luma))? {
        Some(size) if size == (w, h) => {}
        Some((dw, dh)) => return Err(format!("made a {dw}x{dh} picture of a {w}x{h} one")),
        None => return Err("holds pictures back".into()),
    }
    if looks_like(nv12, &luma, (w, h)) { Ok(()) } else { Err("makes the wrong picture".into()) }
}

/// Whether two pictures are roughly the same, going by the first `w * h` bytes: their brightness.
pub(super) fn looks_like(one: &[u8], other: &[u8], (w, h): (u32, u32)) -> bool {
    /// Side of the squares compared, by their average brightness. However coarse the encoding, that
    /// hardly changes.
    const BLOCK: usize = 16;
    /// How far those may be off on average, of 255.
    const TOLERANCE: u64 = 12;

    let (w, h) = (w as usize, h as usize);
    let average = |plane: &[u8], x: usize, y: usize| {
        let (bw, bh) = (BLOCK.min(w - x), BLOCK.min(h - y));
        let sum: u64 = (y..y + bh).flat_map(|y| &plane[y * w + x..][..bw]).map(|&v| u64::from(v)).sum();
        sum / (bw * bh) as u64
    };
    let blocks = (0..h).step_by(BLOCK).flat_map(|y| (0..w).step_by(BLOCK).map(move |x| (x, y)));
    let (mut off, mut count) = (0, 0);
    for (x, y) in blocks {
        off += average(one, x, y).abs_diff(average(other, x, y));
        count += 1;
    }
    off <= TOLERANCE * count
}

/// Hardware encoders want the two colour planes interleaved.
fn i420_to_nv12(i420: &[u8], nv12: &mut Vec<u8>) {
    let luma = i420.len() / 3 * 2;
    nv12.resize(i420.len(), 0);
    nv12[..luma].copy_from_slice(&i420[..luma]);
    let (u, v) = i420[luma..].split_at(luma / 4);
    for ((pair, u), v) in nv12[luma..].as_chunks_mut::<2>().0.iter_mut().zip(u).zip(v) {
        *pair = [*u, *v];
    }
}

/// Keeps count of what was sent beyond the bitrate.
#[derive(Debug, Default)]
struct Spending {
    /// In bits.
    over: f64,
    last_ms: Option<u64>,
}

impl Spending {
    /// How far over it may go, in seconds of the bitrate. Keyframes and sudden changes need some.
    const SLACK: f64 = 1.0;
    /// Encoders miss their aim by a few percent for as long as there's a lot of motion. Better that
    /// than a skipped frame every second. Servers allow 25%.
    const TOLERANCE: f64 = 1.15;

    /// Whether there's room for a frame now.
    fn allows(&mut self, at_ms: u64, bitrate: u32) -> bool {
        let passed = at_ms.saturating_sub(self.last_ms.replace(at_ms).unwrap_or(at_ms));
        self.over = (self.over - passed as f64 / 1000.0 * f64::from(bitrate) * Self::TOLERANCE).max(0.0);
        self.over <= f64::from(bitrate) * Self::SLACK
    }

    fn spent(&mut self, bytes: usize) {
        self.over += bytes as f64 * 8.0;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::super::{Content, Decoder, Encoder};
    use super::*;
    use crate::convert;
    use crate::synthetic::TestPattern;

    fn screen(width: u32, height: u32) -> Format {
        Format { width, height, fps: 30, content: Content::Screen }
    }

    fn picture(pattern: &mut TestPattern, at_ms: u64) -> Vec<u8> {
        let ((w, h), mut i420) = (pattern.size(), Vec::new());
        convert::bgra_to_i420(&pattern.render(at_ms), w, h, w as usize * 4, &mut i420);
        i420
    }

    /// An encoder that has moved to the graphics card, and the frames it made on the way.
    /// `None`, and the test has nothing to say, on a computer that can't.
    fn on_hardware(format: Format, bitrate: u32, pattern: &mut TestPattern) -> Option<(Encoder, Vec<Encoded>, u64)> {
        let mut encoder = Encoder::with(format, bitrate, true).unwrap();
        let (mut frames, start) = (Vec::new(), Instant::now());
        for i in 0.. {
            frames.extend(encoder.encode(&picture(pattern, i * 33), false, i * 33).unwrap());
            if encoder.on_hardware() {
                return Some((encoder, frames, i + 1));
            }
            if encoder.hardware.is_none() || start.elapsed() > Duration::from_secs(20) {
                eprintln!("no hardware encoder here: nothing tested");
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        unreachable!()
    }

    #[test]
    fn takes_over_and_viewers_cant_tell() {
        // Sizes that aren't whole blocks, or whole rows of memory.
        for (w, h) in [(1280, 720), (854, 480), (1000, 776), (606, 1080)] {
            let mut pattern = TestPattern::new(w, h);
            let Some((mut encoder, mut frames, start)) = on_hardware(screen(w, h), 4_000_000, &mut pattern) else {
                return;
            };
            assert!(frames.last().unwrap().keyframe, "the graphics card's first");
            for i in start..start + 20 {
                let asked = i == start + 10;
                let frame = encoder.encode(&picture(&mut pattern, i * 33), asked, i * 33).unwrap().unwrap();
                assert_eq!(frame.keyframe, asked, "{w}x{h}, frame {i}");
                frames.push(frame);
            }
            let (mut early, mut late) = (Decoder::new().unwrap(), Decoder::new().unwrap());
            let (mut seen, mut joined) = (Vec::new(), Vec::new());
            for (i, frame) in frames.iter().enumerate() {
                assert_eq!(early.decode(&frame.data, Some(&mut seen)).unwrap(), Some((w, h)), "frame {i}");
                if i + 10 >= frames.len() {
                    assert_eq!(late.decode(&frame.data, Some(&mut joined)).unwrap(), Some((w, h)), "joined, frame {i}");
                }
            }
            assert!(seen == joined, "{w}x{h}: who joined late sees something else");
            let mut source = pattern.render((start + 19) * 33);
            convert::bgra_to_rgba(&mut source);
            let off: u64 = source.iter().zip(&seen).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
            assert!(off < 6 * source.len() as u64, "{w}x{h}: off by {} on average", off as f64 / source.len() as f64);
        }
    }

    /// Noise in 8x8 squares that changes with every frame, so an encoder always wants more bits.
    fn noise(w: usize, h: usize, seed: &mut u32) -> Vec<u8> {
        let mut i420 = vec![128u8; w * h * 3 / 2];
        for y in 0..h {
            if y % 8 == 0 {
                for square in i420[y * w..][..w].chunks_mut(8) {
                    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    square.fill(96 + (*seed >> 26) as u8);
                }
            } else {
                i420.copy_within((y - 1) * w..y * w, y * w);
            }
        }
        i420
    }

    #[test]
    fn follows_the_bitrate_without_a_keyframe() {
        let (w, h) = (1280, 720);
        let mut pattern = TestPattern::new(w, h);
        let Some((mut encoder, _, mut i)) = on_hardware(screen(w, h), 6_000_000, &mut pattern) else { return };
        let (mut seed, first) = (1, i);
        // The last is less than it can make this fit in, so frames have to go.
        for bitrate in [6_000_000, 2_000_000, 8_000_000, 200_000] {
            encoder.set_bitrate(bitrate).unwrap();
            let mut second = || {
                let mut bytes = 0;
                for _ in 0..30 {
                    let frame =
                        encoder.encode(&noise(w as usize, h as usize, &mut seed), false, i * 1000 / 30).unwrap();
                    i += 1;
                    if let Some(frame) = frame {
                        // Other than the one every 10 seconds.
                        assert!(!frame.keyframe || i - first > 250, "at {bitrate}, frame {i}");
                        bytes += frame.data.len() as u32;
                    }
                }
                bytes * 8
            };
            second();
            let sent = (0..3).map(|_| second()).sum::<u32>() / 3;
            assert!((bitrate / 2..bitrate / 2 * 3).contains(&sent), "sent {sent} aiming for {bitrate}");
        }
        assert!(encoder.on_hardware());
    }

    /// A [`Hardware`] whose driver is `answer`.
    fn fake(answer: impl Fn(Request) -> Option<Reply> + Send + 'static) -> Hardware {
        let ((requests, inbox), (outbox, replies)) = (channel(), channel());
        outbox.send(Reply::Ready).unwrap();
        std::thread::spawn(move || {
            for request in inbox {
                if let Some(reply) = answer(request) {
                    let _ = outbox.send(reply);
                }
            }
        });
        Hardware::new(requests, replies)
    }

    #[test]
    fn the_processor_carries_on_from_a_keyframe_when_it_fails() {
        for hangs in [false, true] {
            let format = screen(64, 64);
            let mut encoder = Encoder::with(format, 500_000, false).unwrap();
            encoder.hardware = Some(fake(move |request| match request.at_ms {
                99 if hangs => None,
                99 => Some(Reply::Failed("the driver went away".into())),
                _ => {
                    let encoded = Encoded { data: vec![1], keyframe: request.keyframe };
                    Some(Reply::Frame { encoded, made: 1, nv12: request.nv12 })
                }
            }));
            let i420 = picture(&mut TestPattern::new(64, 64), 0);
            let first = encoder.encode(&i420, false, 0).unwrap().unwrap();
            assert!(first.keyframe && encoder.on_hardware());
            assert!(!encoder.encode(&i420, false, 33).unwrap().unwrap().keyframe);
            // As far as the graphics card got, and told to change on the way.
            encoder.set_bitrate(400_000).unwrap();
            let next = encoder.encode(&i420, false, 99).unwrap().unwrap();
            assert!(next.keyframe && !encoder.on_hardware() && encoder.hardware.is_none());
            assert_eq!(Decoder::new().unwrap().decode(&next.data, None).unwrap(), Some((64, 64)));
            assert_eq!(encoder.bitrate(), 400_000);
        }
    }

    #[test]
    fn a_wrong_picture_is_caught() {
        let format = screen(320, 192);
        let mut pattern = TestPattern::new(320, 192);
        let i420 = picture(&mut pattern, 0);
        let frame = Encoder::with(format, 300_000, false).unwrap().encode(&i420, true, 0).unwrap().unwrap();
        let mut nv12 = Vec::new();
        i420_to_nv12(&i420, &mut nv12);
        assert_eq!(check(&frame.data, true, &nv12, format), Ok(()));
        assert!(check(&frame.data, false, &nv12, format).is_err());
        assert!(check(&frame.data, true, &nv12, screen(192, 320)).is_err());
        assert!(check(&[0, 0, 0, 1, 0x65, 1, 2, 3], true, &nv12, format).is_err());
        // Green, and rows that are a few pixels too long.
        assert!(check(&frame.data, true, &vec![0; nv12.len()], format).is_err());
        let sheared: Vec<u8> = (0..nv12.len()).map(|at| nv12[(at + at / 320 * 8) % (320 * 192)]).collect();
        assert!(check(&frame.data, true, &sheared, format).is_err());
    }

    #[test]
    fn colour_planes_are_interleaved() {
        let mut nv12 = Vec::new();
        i420_to_nv12(&[1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 20, 21], &mut nv12);
        assert_eq!(nv12, [1, 2, 3, 4, 5, 6, 7, 8, 10, 20, 11, 21]);
    }

    #[test]
    fn overspending_is_paid_back_with_skipped_frames() {
        // At 10 frames a second and twice the bitrate, about half of them go.
        let mut spending = Spending::default();
        let sent = (0..200).filter(|i| {
            let room = spending.allows(i * 100, 800_000);
            if room {
                spending.spent(20_000);
            }
            room
        });
        let sent = sent.count();
        assert!((110..130).contains(&sent), "{sent} of 200");
        // Slightly too much is let through, and so is one big frame.
        let mut spending = Spending::default();
        assert!((0..200).all(|i| {
            let room = spending.allows(i * 100, 800_000);
            spending.spent(if i == 100 { 40_000 } else { 10_500 });
            room
        }));
    }
}
