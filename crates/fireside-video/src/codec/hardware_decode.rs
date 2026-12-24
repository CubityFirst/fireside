//! Decoding on the graphics card, on a thread of its own, for the same reasons as encoding: a
//! driver may take a second to start, and a broken one may never answer.
//!
//! A decoder can only begin at a keyframe, and the graphics card's first picture takes long enough
//! to notice. So it begins at one while OpenH264 goes on showing the stream, is given every frame
//! from there on, and takes over once it has caught up. Its first picture is compared with
//! OpenH264's before that.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::Duration;

use fireside_proto::video::Codec;

use super::hardware::looks_like;
use super::media_foundation_decode::Transform;
use super::nal;
use crate::convert;
use crate::media_foundation::Mf;

/// Longest to wait for a picture. Normally it takes a few milliseconds, but a game can keep the
/// graphics card busy.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);
/// Frames it may be behind before it's clear that it won't catch up.
const MOST_BEHIND: usize = 90;

/// A picture's brightness, a byte a pixel, and its size.
pub struct Luma {
    pub size: (u32, u32),
    pub plane: Vec<u8>,
}

enum Want {
    /// Nobody will see this picture, but later ones refer to it.
    Nothing,
    /// It should look like this.
    Check(Luma),
    /// The picture as RGBA, in this buffer.
    Rgba(Vec<u8>),
}

struct Job {
    data: Vec<u8>,
    want: Want,
}

enum Answer {
    Ready,
    /// The picture's size, if the frame gave one, and the buffer from [`Want::Rgba`].
    Decoded(Option<(u32, u32)>, Vec<u8>),
    Failed(String),
}

/// A hardware decoder. Dropping it doesn't wait for its thread.
pub struct Hardware {
    jobs: Sender<Job>,
    answers: Receiver<Answer>,
    ready: bool,
    /// Frames it was given and hasn't answered. `None` until it begins, at a keyframe.
    behind: Option<usize>,
}

const GONE: &str = "the decoder's thread ended";

impl Hardware {
    pub fn start(codec: Codec) -> Self {
        let (jobs, inbox) = channel();
        let (outbox, answers) = channel();
        let thread = std::thread::Builder::new().name("fireside-decoder".into());
        // If it can't start, `answers` is closed, and `caught_up` says so.
        let _ = thread.spawn(move || run(codec, &inbox, &outbox));
        Self::new(jobs, answers)
    }

    fn new(jobs: Sender<Job>, answers: Receiver<Answer>) -> Self {
        Self { jobs, answers, ready: false, behind: None }
    }

    /// Whether it has decoded every frame so far, so the next can be left to it. After an error
    /// this is no use any more.
    pub fn caught_up(&mut self) -> Result<bool, String> {
        loop {
            match self.answers.try_recv() {
                Ok(Answer::Ready) => self.ready = true,
                Ok(Answer::Decoded(Some(_), _)) => self.behind = self.behind.map(|n| n.saturating_sub(1)),
                Ok(Answer::Decoded(None, _)) => return Err("the graphics card holds pictures back".into()),
                Ok(Answer::Failed(why)) => return Err(why),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(GONE.into()),
            }
        }
        match self.behind {
            Some(MOST_BEHIND..) => Err("the graphics card can't keep up".into()),
            behind => Ok(behind == Some(0)),
        }
    }

    /// Whether it's ready, for one that doesn't have to catch up with anything. After an error this is
    /// no use any more.
    pub fn is_ready(&mut self) -> Result<bool, String> {
        self.caught_up()?;
        Ok(self.ready)
    }

    /// Whether it would begin at this frame, and [`Self::follow`] needs the picture it makes.
    pub fn begins_at(&self, data: &[u8]) -> bool {
        self.ready && self.behind.is_none() && nal::is_keyframe(data)
    }

    /// Hands it a frame that OpenH264 has shown, if it has begun or, with the picture, begins here.
    pub fn follow(&mut self, data: &[u8], picture: Option<Luma>) {
        let want = match (self.behind, picture) {
            (Some(_), _) => Want::Nothing,
            (None, Some(picture)) => Want::Check(picture),
            (None, None) => return,
        };
        // If its thread is gone, `caught_up` notices.
        let _ = self.jobs.send(Job { data: data.to_vec(), want });
        self.behind = Some(self.behind.unwrap_or(0) + 1);
    }

    /// Decodes the next frame, once it has caught up, and converts it to `rgba` if there is one.
    /// `None` if that gave no picture. After an error this is no use any more.
    pub fn decode(&mut self, data: &[u8], rgba: Option<&mut Vec<u8>>) -> Result<Option<(u32, u32)>, String> {
        let want = rgba.as_ref().map_or(Want::Nothing, |_| Want::Rgba(Vec::new()));
        let (want, rgba) = match (want, rgba) {
            (Want::Rgba(_), Some(rgba)) => (Want::Rgba(std::mem::take(rgba)), Some(rgba)),
            (want, _) => (want, None),
        };
        self.jobs.send(Job { data: data.to_vec(), want }).map_err(|_| GONE)?;
        match self.answers.recv_timeout(ANSWER_TIMEOUT) {
            Ok(Answer::Decoded(size, made)) => {
                if let Some(rgba) = rgba {
                    *rgba = made;
                }
                Ok(size)
            }
            Ok(Answer::Failed(why)) => Err(why),
            Err(RecvTimeoutError::Timeout) => Err("the graphics card took too long over a picture".into()),
            Ok(Answer::Ready) | Err(RecvTimeoutError::Disconnected) => Err(GONE.into()),
        }
    }
}

/// There's nothing to compare an AV1 stream with, so a small picture that's always the same comes
/// first.
fn test_av1(transform: &mut Transform) -> Result<(), String> {
    /// A keyframe of 320x192: four bars, 80 pixels each, from dark to light.
    const BARS: &[u8] = include_bytes!("bars.obu");
    let mut nv12 = Vec::new();
    let size = transform.decode(BARS, Some(&mut nv12))?;
    let right: Vec<u8> = (0..320 * 192).map(|at| 40 + (at % 320 / 80) as u8 * 50).collect();
    let same = size == Some((320, 192)) && looks_like(&nv12, &right, (320, 192));
    if same { Ok(()) } else { Err("makes the wrong picture".into()) }
}

fn run(codec: Codec, inbox: &Receiver<Job>, outbox: &Sender<Answer>) {
    let failed = |why| drop(outbox.send(Answer::Failed(why)));
    let mf = match Mf::start() {
        Ok(mf) => mf,
        Err(e) => return failed(e),
    };
    let mut transform = match Transform::open(&mf, codec) {
        Ok(transform) => transform,
        Err(e) => return failed(e),
    };
    if codec == Codec::Av1
        && let Err(e) = test_av1(&mut transform)
    {
        return failed(format!("{} {e}", transform.name));
    }
    if outbox.send(Answer::Ready).is_err() {
        return;
    }
    let mut nv12 = Vec::new();
    for Job { data, want } in inbox {
        let pixels = (!matches!(want, Want::Nothing)).then_some(&mut nv12);
        let size = match transform.decode(&data, pixels) {
            Ok(size) => size,
            Err(e) => return failed(format!("{} failed: {e}", transform.name)),
        };
        let mut buffer = Vec::new();
        match (want, size) {
            (Want::Check(right), _) => {
                let luma = right.plane.len();
                if size != Some(right.size) || !looks_like(&nv12[..luma], &right.plane, right.size) {
                    return failed(format!("{} makes the wrong picture", transform.name));
                }
                tracing::info!("decoding {}x{} with {}", right.size.0, right.size.1, transform.name);
            }
            (Want::Rgba(mut rgba), Some((w, h))) => {
                convert::nv12_to_rgba(&nv12, w, h, &mut rgba);
                buffer = rgba;
            }
            (Want::Rgba(rgba), None) => buffer = rgba,
            (Want::Nothing, _) => {}
        }
        if outbox.send(Answer::Decoded(size, buffer)).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::super::{Decoder, Encoder};
    use super::*;
    use crate::synthetic::TestPattern;

    /// Frames of a moving picture, the first of them a keyframe.
    fn stream(w: u32, h: u32, count: u64) -> Vec<Vec<u8>> {
        let mut pattern = TestPattern::new(w, h);
        let mut encoder = Encoder::new(w, h, 30, 8_000_000).unwrap();
        let mut i420 = Vec::new();
        let frames = (0..count).filter_map(|i| {
            convert::bgra_to_i420(&pattern.render(i * 33), w, h, w as usize * 4, &mut i420);
            encoder.encode(&i420, i == 0, i * 33).unwrap().map(|frame| frame.data)
        });
        frames.collect()
    }

    /// A decoder that has moved to the graphics card, with `frames` played to it over and over.
    /// `None`, and the test has nothing to say, on a computer that can't.
    fn on_hardware(frames: &[Vec<u8>]) -> Option<Decoder> {
        let (mut decoder, mut rgba, start) = (Decoder::new().unwrap(), Vec::new(), Instant::now());
        loop {
            for frame in frames {
                assert!(decoder.decode_with(frame, Some(&mut rgba), true).unwrap().is_some(), "every frame shows");
                if decoder.given_up || start.elapsed() > Duration::from_secs(20) {
                    eprintln!("no hardware decoder here: nothing tested");
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            // Only now, so that it goes on from the end of a round.
            if decoder.on_hardware() {
                return Some(decoder);
            }
        }
    }

    #[test]
    fn shows_what_openh264_shows_through_changes_of_size() {
        let first = stream(1280, 720, 12);
        let Some(mut decoder) = on_hardware(&first) else { return };
        // Sizes that aren't whole blocks, bigger and smaller, and back.
        let rest = [stream(1920, 1080, 6), stream(1000, 776, 6), stream(606, 1080, 6), stream(1280, 720, 6)];
        for frames in rest {
            let (mut right, mut seen, mut wanted) = (Decoder::new().unwrap(), Vec::new(), Vec::new());
            for (i, frame) in frames.iter().enumerate() {
                let size = right.decode(frame, Some(&mut wanted)).unwrap();
                // One that isn't shown still counts for the next.
                let shown = i != 3;
                let got = decoder.decode_with(frame, shown.then_some(&mut seen), true).unwrap();
                assert_eq!(got, size, "frame {i}");
                if shown {
                    assert_eq!(seen.len(), wanted.len(), "{size:?}, frame {i}");
                    // They round colours differently.
                    let off: u64 = seen.iter().zip(&wanted).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
                    assert!(off < 2 * seen.len() as u64, "{size:?}, frame {i}: {}", off as f64 / seen.len() as f64);
                }
            }
            assert!(decoder.on_hardware());
        }
    }

    #[test]
    fn a_pause_holds_no_av1_picture_back() {
        let mf = Mf::start().unwrap();
        let Ok(mut transform) = Transform::open(&mf, Codec::Av1) else {
            return eprintln!("no hardware decoder for AV1 here: nothing tested");
        };
        for pause in [0, 0, 2500, 0] {
            std::thread::sleep(Duration::from_millis(pause));
            assert_eq!(test_av1(&mut transform), Ok(()), "after {pause} ms");
        }
    }

    #[test]
    fn garbage_only_costs_the_picture() {
        let frames = stream(1280, 720, 6);
        let Some(mut decoder) = on_hardware(&frames) else { return };
        assert!(decoder.decode_with(&[0, 0, 0, 1, 0x41, 0xff, 0x00, 0x13, 0x37], None, true).is_err());
        for frame in &frames {
            assert_eq!(decoder.decode_with(frame, None, true).unwrap(), Some((1280, 720)));
        }
        assert!(decoder.on_hardware());
    }

    #[test]
    fn turning_it_off_goes_on_from_a_keyframe() {
        let frames = stream(1280, 720, 4);
        let Some(mut decoder) = on_hardware(&frames) else { return };
        assert!(decoder.decode_with(&frames[1], None, false).is_err());
        for frame in &frames {
            assert_eq!(decoder.decode_with(frame, None, false).unwrap(), Some((1280, 720)));
            assert!(!decoder.on_hardware());
        }
    }

    #[test]
    fn small_pictures_stay_on_the_processor() {
        let mut decoder = Decoder::new().unwrap();
        for frame in stream(854, 480, 3) {
            decoder.decode_with(&frame, None, true).unwrap();
        }
        assert!(decoder.hardware.is_none());
    }

    /// A [`Hardware`] whose driver is `answer`, given how many frames came before.
    fn fake(answer: impl Fn(usize, Job) -> Option<Answer> + Send + 'static) -> Hardware {
        let ((jobs, inbox), (outbox, answers)) = (channel(), channel());
        outbox.send(Answer::Ready).unwrap();
        std::thread::spawn(move || {
            for (i, job) in inbox.into_iter().enumerate() {
                if let Some(answer) = answer(i, job) {
                    let _ = outbox.send(answer);
                }
            }
        });
        Hardware::new(jobs, answers)
    }

    fn decoded(job: Job) -> Option<Answer> {
        Some(Answer::Decoded(Some((64, 64)), if let Want::Rgba(rgba) = job.want { rgba } else { Vec::new() }))
    }

    /// Waits until the graphics card has decoded all it was given.
    fn catch_up(decoder: &mut Decoder) {
        let start = Instant::now();
        while !decoder.hardware.as_mut().unwrap().caught_up().unwrap() {
            assert!(start.elapsed() < Duration::from_secs(20), "it never catches up");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn it_takes_over_only_from_a_keyframe_and_once_caught_up() {
        let frames = stream(64, 64, 8);
        let mut decoder = Decoder::new().unwrap();
        // Slow over its first picture, as real ones are.
        let (finish, finished) = channel();
        decoder.hardware = Some(fake(move |i, job| {
            if i == 0 {
                assert!(matches!(&job.want, Want::Check(luma) if luma.plane.len() == 64 * 64));
                finished.recv().unwrap();
            }
            decoded(job)
        }));
        let play = |decoder: &mut Decoder, frame: &[u8]| {
            assert_eq!(decoder.decode_with(frame, None, true).unwrap(), Some((64, 64)));
            (decoder.on_hardware(), decoder.hardware.as_ref().unwrap().behind)
        };
        // Someone who joined earlier: no keyframe since it got ready.
        let mut early = Decoder::new().unwrap();
        early.decode(&frames[0], None).unwrap();
        early.hardware = Some(fake(|_, job| decoded(job)));
        early.decode_with(&frames[1], None, true).unwrap();
        assert_eq!(early.hardware.as_ref().unwrap().behind, None);

        // The first `caught_up` hears that it's ready, and that frame is a keyframe.
        assert_eq!(play(&mut decoder, &frames[0]), (false, Some(1)));
        assert_eq!(play(&mut decoder, &frames[1]), (false, Some(2)));
        assert_eq!(play(&mut decoder, &frames[2]), (false, Some(3)));
        finish.send(()).unwrap();
        catch_up(&mut decoder);
        assert!(play(&mut decoder, &frames[3]).0);
    }

    #[test]
    fn openh264_carries_on_from_a_keyframe_when_it_fails() {
        let frames = stream(64, 64, 4);
        for (hangs, at_keyframe) in [(false, false), (true, false), (false, true)] {
            let mut decoder = Decoder::new().unwrap();
            decoder.hardware = Some(fake(move |i, job| match i {
                2 if hangs => None,
                2 => Some(Answer::Failed("the driver went away".into())),
                _ => decoded(job),
            }));
            decoder.decode_with(&frames[0], None, true).unwrap();
            catch_up(&mut decoder);
            decoder.decode_with(&frames[1], None, true).unwrap();
            assert!(decoder.on_hardware());
            if !at_keyframe {
                assert!(decoder.decode_with(&frames[2], None, true).is_err(), "asks for a keyframe");
            }
            for frame in &frames {
                assert_eq!(decoder.decode_with(frame, None, true).unwrap(), Some((64, 64)));
            }
            assert!(!decoder.on_hardware() && decoder.given_up);
        }
    }

    #[test]
    fn one_that_cant_keep_up_or_holds_pictures_back_never_takes_over() {
        let frames = stream(64, 64, 2);
        for holds_back in [false, true] {
            let mut decoder = Decoder::new().unwrap();
            decoder.hardware = Some(fake(move |_, _| holds_back.then(|| Answer::Decoded(None, Vec::new()))));
            let start = Instant::now();
            for frame in frames.iter().cycle() {
                assert_eq!(decoder.decode_with(frame, None, true).unwrap(), Some((64, 64)));
                assert!(!decoder.on_hardware());
                if decoder.given_up {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(20), "it never gives up");
            }
        }
    }
}
