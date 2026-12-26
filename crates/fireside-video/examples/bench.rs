//! Times each pipeline stage on the generated test picture, encoding and decoding on the processor
//! and then on the graphics card if it can, there in AV1 too.
//!
//! ```text
//! cargo run --release -p fireside-video --example bench -- 1920 1080
//! ```

use std::time::{Duration, Instant};

use fireside_video::codec::{
    Av1Decoder, Av1Encoder, Av1Outcome, Decoder, Encoder, bitrate_for, set_hardware_decoding, set_hardware_encoding,
};
use fireside_video::convert;
use fireside_video::synthetic::TestPattern;

fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse::<u32>().expect("width and height"));
    let (w, h) = (args.next().unwrap_or(1920), args.next().unwrap_or(1080));
    let (sw, sh) = (2560u32, 1440u32);
    let mut pattern = TestPattern::new(sw, sh);
    let frames: Vec<Vec<u8>> = (0..60).map(|i| pattern.render(i * 33)).collect();
    for hardware in [false, true] {
        set_hardware_encoding(hardware);
        set_hardware_decoding(hardware);
        let mut enc = Encoder::new(w, h, 30, bitrate_for(w, h, 30, 8_000_000)).unwrap();
        if hardware && !warm_up(&mut enc) {
            println!("graphics card: can't encode this");
            return;
        }
        run(&mut enc, &frames, (sw, sh), (w, h));
    }
    if let Err(e) = av1(&frames, (sw, sh), (w, h)) {
        println!("graphics card, AV1: {e}");
    }
}

/// Encodes and decodes in AV1.
fn av1(frames: &[Vec<u8>], (sw, sh): (u32, u32), (w, h): (u32, u32)) -> Result<(), String> {
    let bitrate = bitrate_for(w, h, 30, 8_000_000);
    let (mut enc, mut dec) = (Av1Encoder::start(w, h, 30, bitrate), Av1Decoder::start());
    let start = Instant::now();
    let black = vec![16; (w * h * 3 / 2) as usize];
    while matches!(enc.encode(&black, true, 0, bitrate)?, Av1Outcome::NotReady) || !dec.is_ready()? {
        if start.elapsed() > Duration::from_secs(20) {
            return Err("took too long to start".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let (mut scaled, mut i420, mut rgba) = (Vec::new(), Vec::new(), Vec::new());
    let (mut t_enc, mut t_dec, mut bytes) = (0.0, 0.0, 0usize);
    for (i, f) in frames.iter().enumerate() {
        convert::scale(f, sw, sh, w, h, &mut scaled);
        convert::bgra_to_i420(&scaled, w, h, w as usize * 4, &mut i420);
        let t = Instant::now();
        let out = enc.encode(&i420, i == 0, 1000 + i as u64 * 33, bitrate)?;
        t_enc += t.elapsed().as_secs_f64();
        if let Av1Outcome::Done(Some(out)) = out {
            bytes += out.data.len();
            let t = Instant::now();
            dec.decode(&out.data, Some(&mut rgba))?;
            t_dec += t.elapsed().as_secs_f64();
        }
    }
    let n = frames.len() as f64;
    println!(
        "graphics card, AV1: {w}x{h}: encode {:.1} ms, decode+rgba {:.1} ms, {:.0} kbps at 30 fps",
        t_enc / n * 1e3,
        t_dec / n * 1e3,
        bytes as f64 * 8.0 / (n / 30.0) / 1000.0
    );
    Ok(())
}

/// Encodes until the graphics card has taken over. `false` if it doesn't.
fn warm_up(enc: &mut Encoder) -> bool {
    let (w, h) = enc.size();
    let black = vec![16; (w * h * 3 / 2) as usize];
    let start = Instant::now();
    while !enc.on_hardware() && start.elapsed() < Duration::from_secs(20) {
        enc.encode(&black, false, 0).unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    enc.on_hardware()
}

/// The same for decoding, with one keyframe over and over.
fn warm_up_decoder(dec: &mut Decoder, enc: &mut Encoder) -> bool {
    let (w, h) = enc.size();
    let key = enc.encode(&vec![128; (w * h * 3 / 2) as usize], true, 500).unwrap().unwrap();
    let start = Instant::now();
    while !dec.on_hardware() && start.elapsed() < Duration::from_secs(20) {
        dec.decode(&key.data, None).unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    dec.on_hardware()
}

fn run(enc: &mut Encoder, frames: &[Vec<u8>], (sw, sh): (u32, u32), (w, h): (u32, u32)) {
    let mut dec = Decoder::new().unwrap();
    if enc.on_hardware() && !warm_up_decoder(&mut dec, enc) {
        println!("graphics card: can't decode this, so the processor does");
    }
    let (mut scaled, mut i420, mut rgba) = (Vec::new(), Vec::new(), Vec::new());
    let (mut planes, mut small, mut t_preview) = (Vec::new(), Vec::new(), 0.0);
    let (pw, ph) = fireside_proto::video::fit_within(w, h, 640, 360);
    let (mut t_scale, mut t_mirror, mut t_conv, mut t_enc, mut t_dec, mut bytes) = (0.0, 0.0, 0.0, 0.0, 0.0, 0usize);
    for (i, f) in frames.iter().enumerate() {
        let t = Instant::now();
        convert::scale(f, sw, sh, w, h, &mut scaled);
        t_scale += t.elapsed().as_secs_f64();
        let t = Instant::now();
        convert::mirror(&mut scaled, w, w as usize * 4);
        t_mirror += t.elapsed().as_secs_f64();
        let t = Instant::now();
        convert::bgra_to_i420(&scaled, w, h, w as usize * 4, &mut i420);
        t_conv += t.elapsed().as_secs_f64();
        let t = Instant::now();
        let out = enc.encode(&i420, i == 0, 1000 + i as u64 * 33).unwrap();
        t_enc += t.elapsed().as_secs_f64();
        let t = Instant::now();
        convert::i420_to_small_rgba(&i420, (w, h), (pw, ph), &mut planes, &mut small);
        t_preview += t.elapsed().as_secs_f64();
        if let Some(out) = out {
            bytes += out.data.len();
            let t = Instant::now();
            dec.decode(&out.data, Some(&mut rgba)).unwrap();
            t_dec += t.elapsed().as_secs_f64();
        }
    }
    let n = frames.len() as f64;
    println!(
        "{}: {sw}x{sh} -> {w}x{h}: scale {:.1} ms, mirror {:.2} ms, convert {:.1} ms, encode {:.1} ms, preview {:.2} ms, decode+rgba {:.1} ms, {:.0} kbps at 30 fps",
        if enc.on_hardware() { "graphics card" } else { "processor" },
        t_scale / n * 1e3,
        t_mirror / n * 1e3,
        t_conv / n * 1e3,
        t_enc / n * 1e3,
        t_preview / n * 1e3,
        t_dec / n * 1e3,
        bytes as f64 * 8.0 / (n / 30.0) / 1000.0
    );
}
