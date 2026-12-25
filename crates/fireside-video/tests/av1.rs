//! AV1 on this computer's graphics card, from a share to a viewer. Says nothing where there's no
//! encoder or decoder for it. In a process of its own, because it needs what the other tests turn
//! off for everyone.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use fireside_proto::video::{Codec, SCREEN_STREAM, VideoLimits};
use fireside_video::codec::Decoder;
use fireside_video::{
    Av1Viewers, EncodedFrame, FrameSink, Picture, PictureSink, Player, Resolution, ShareConfig, Sharer, SharerEvent,
};

struct Network(Sender<EncodedFrame>);

impl FrameSink for Network {
    fn ready(&mut self) -> bool {
        true
    }
    fn send(&mut self, frame: EncodedFrame) {
        let _ = self.0.send(frame);
    }
}

struct Screen(Sender<Option<Picture>>);

impl PictureSink for Screen {
    fn show(&mut self, picture: Picture) -> Option<Vec<u8>> {
        let _ = self.0.send(Some(picture));
        None
    }
    fn need_keyframe(&mut self) {
        let _ = self.0.send(None);
    }
}

/// The frames sent, up to and including the first that `done` says ends it.
fn until(frames: &Receiver<EncodedFrame>, mut done: impl FnMut(&EncodedFrame) -> bool) -> Vec<EncodedFrame> {
    let (mut seen, start) = (Vec::new(), Instant::now());
    loop {
        assert!(start.elapsed() < Duration::from_secs(20), "waited too long");
        let Ok(frame) = frames.recv_timeout(Duration::from_secs(5)) else { panic!("the share stopped") };
        seen.push(frame);
        if done(seen.last().unwrap()) {
            return seen;
        }
    }
}

fn in_order(frames: &[EncodedFrame], codec: Codec) {
    let seqs: Vec<u32> = frames.iter().filter(|f| f.header.codec == codec).map(|f| f.header.seq).collect();
    assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1), "{codec:?} has gaps: {seqs:?}");
}

#[test]
fn a_share_goes_over_to_av1_and_back() {
    let start = Instant::now();
    while !fireside_video::offers_av1(1280, 720) {
        if start.elapsed() > Duration::from_secs(5) {
            return eprintln!("no AV1 encoder here: nothing tested");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!fireside_video::offers_av1(640, 360), "not worth it");

    let (tx, frames) = channel();
    let (say, news) = channel();
    let limits = VideoLimits { max_width: 1920, max_height: 1080, max_fps: 60, max_bitrate: 6_000_000 };
    let mut config = ShareConfig { fps: 30, resolution: Resolution::P1080, limits };
    let on_event = move |event| drop(say.send(event));
    let sharer = Sharer::test_pattern(SCREEN_STREAM, 1920, 1080, config, Network(tx), on_event);
    let (shown, pictures) = channel();
    let player = Player::new(Screen(shown));
    player.offer_av1(true);
    let mut right = Decoder::new().unwrap();
    let play = |frame: &EncodedFrame| {
        player.push_later(
            frame.data.clone(),
            frame.header.codec,
            frame.header.keyframe,
            frame.header.captured_us,
            Duration::ZERO,
        );
    };

    let ready = Instant::now();
    let mut first = until(&frames, |f| {
        play(f);
        player.plays_av1() || ready.elapsed() > Duration::from_secs(10)
    });
    if !player.plays_av1() {
        return eprintln!("no AV1 decoder here: nothing tested");
    }
    assert!(first.iter().all(|f| f.header.codec == Codec::H264));
    assert!(first[0].header.keyframe && first[0].header.only);

    // Someone plays it, someone else doesn't: both, of the same pictures.
    sharer.set_av1_viewers(Av1Viewers::Some);
    let mut failed = None;
    first.extend(until(&frames, |f| {
        failed = news.try_iter().find_map(|event| match event {
            SharerEvent::Av1Failed(why) => Some(why),
            _ => None,
        });
        failed.is_some() || f.header.codec == Codec::Av1
    }));
    if let Some(why) = failed {
        return eprintln!("{why}: nothing more tested");
    }
    assert!(first.last().unwrap().header.keyframe, "AV1 starts with a keyframe");
    let mut both = first.split_off(first.len() - 1);
    both.extend(until(&frames, |f| {
        f.header.seq > first.last().unwrap().header.seq + 20 && f.header.codec == Codec::H264
    }));
    for codec in Codec::ALL {
        assert!(both.iter().filter(|f| f.header.codec == codec).count() >= 15, "{codec:?} goes on");
    }
    // Each viewer sees what was captured.
    while pictures.try_recv().is_ok() {}
    let mut h264 = std::collections::HashMap::new();
    for frame in first.iter().chain(&both) {
        if frame.header.codec == Codec::H264 {
            let mut rgba = Vec::new();
            right.decode(&frame.data, Some(&mut rgba)).unwrap();
            h264.insert(frame.header.captured_us, rgba);
        }
    }
    let mut compared = 0;
    for frame in both.iter().filter(|f| f.header.codec == Codec::Av1) {
        play(frame);
        let picture = pictures.recv_timeout(Duration::from_secs(5)).unwrap().expect("lost track");
        assert_eq!((picture.width, picture.height, picture.captured_us), (1920, 1080, frame.header.captured_us));
        let Some(other) = h264.get(&picture.captured_us) else { continue };
        let off: u64 = picture.rgba.iter().zip(other).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        assert!(off < 6 * other.len() as u64, "off by {}", off as f64 / other.len() as f64);
        compared += 1;
    }
    assert!(compared >= 15 && player.on_hardware());

    // Everyone plays it: H.264 ends.
    sharer.set_av1_viewers(Av1Viewers::All);
    std::thread::sleep(Duration::from_millis(500));
    let settled = until(&frames, |f| f.header.captured_us > fireside_video::capture::now_us() - 100_000);
    let mut alone =
        until(&frames, |f| f.header.codec == Codec::Av1 && f.header.seq > settled.last().unwrap().header.seq + 15);
    assert!(alone.iter().all(|f| f.header.codec == Codec::Av1 && !f.header.keyframe));
    let stats = sharer.stats();
    assert!(stats.av1 && !stats.h264 && stats.hardware);

    // Another size: the encoder is made again, and meanwhile H.264 is for everyone.
    config.resolution = Resolution::P720;
    sharer.set_config(config);
    let gone = until(&frames, |f| f.header.codec == Codec::H264);
    let back = gone.last().unwrap().header;
    assert!(back.keyframe && back.only && back.height == 720);
    let again = until(&frames, |f| f.header.codec == Codec::Av1);
    let returned = again.last().unwrap().header;
    assert!(returned.keyframe && returned.height == 720);

    // The last one who plays it leaves.
    sharer.set_av1_viewers(Av1Viewers::None);
    let mut after = until(&frames, |f| f.header.only && f.header.captured_us > returned.captured_us);
    let last = after.last().unwrap().header;
    assert!(last.codec == Codec::H264 && last.keyframe);
    after.extend(until(&frames, |f| f.header.codec == Codec::H264 && f.header.seq > last.seq + 5));
    assert!(sharer.stats().h264 && !sharer.stats().av1);
    for part in [settled, gone, again, after] {
        alone.extend(part);
    }
    let mut all = [first, both, alone].concat();
    all.sort_by_key(|f| f.header.seq);
    for codec in Codec::ALL {
        in_order(&all, codec);
    }
}
