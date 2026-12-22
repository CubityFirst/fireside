//! Times each pipeline stage on the generated test picture.
//!
//! ```text
//! cargo run --release -p fireside-video --example bench -- 1920 1080
//! ```

use std::time::Instant;

use fireside_video::codec::{Decoder, Encoder, bitrate_for};
use fireside_video::convert;
use fireside_video::synthetic::TestPattern;

fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse::<u32>().expect("width and height"));
    let (w, h) = (args.next().unwrap_or(1920), args.next().unwrap_or(1080));
    let (sw, sh) = (2560u32, 1440u32);
    let mut pattern = TestPattern::new(sw, sh);
    let frames: Vec<Vec<u8>> = (0..60).map(|i| pattern.render(i * 33)).collect();
    let mut enc = Encoder::new(w, h, 30, bitrate_for(w, h, 30, 8_000_000)).unwrap();
    let mut dec = Decoder::new().unwrap();
    let (mut scaled, mut i420, mut rgba) = (Vec::new(), Vec::new(), Vec::new());
    let (mut planes, mut small, mut t_preview) = (Vec::new(), Vec::new(), 0.0);
    let (pw, ph) = fireside_proto::video::fit_within(w, h, 640, 360);
    let (mut t_scale, mut t_conv, mut t_enc, mut t_dec, mut bytes) = (0.0, 0.0, 0.0, 0.0, 0usize);
    for (i, f) in frames.iter().enumerate() {
        let t = Instant::now();
        convert::scale(f, sw, sh, w, h, &mut scaled);
        t_scale += t.elapsed().as_secs_f64();
        let t = Instant::now();
        convert::bgra_to_i420(&scaled, w, h, w as usize * 4, &mut i420);
        t_conv += t.elapsed().as_secs_f64();
        let t = Instant::now();
        let out = enc.encode(&i420, false, i as u64 * 33).unwrap();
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
        "{sw}x{sh} -> {w}x{h}: scale {:.1} ms, convert {:.1} ms, encode {:.1} ms, preview {:.2} ms, decode+rgba {:.1} ms, {:.0} kbps at 30 fps",
        t_scale / n * 1e3,
        t_conv / n * 1e3,
        t_enc / n * 1e3,
        t_preview / n * 1e3,
        t_dec / n * 1e3,
        bytes as f64 * 8.0 / (n / 30.0) / 1000.0
    );
}
