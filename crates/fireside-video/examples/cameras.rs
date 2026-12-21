//! Lists cameras, and with `--grab <n>` turns camera `n` on for a moment to report what it sends.
//!
//! cargo run -p fireside-video --release --example cameras
//! cargo run -p fireside-video --release --example cameras -- --grab 0

use std::time::{Duration, Instant};

use fireside_video::camera;
use fireside_video::capture::Next;

fn main() {
    let cameras = match camera::list() {
        Ok(cameras) => cameras,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    if cameras.is_empty() {
        println!("no cameras");
    }
    for (i, c) in cameras.iter().enumerate() {
        println!("{i}: {} ({})", c.name, c.id.0);
    }
    let args: Vec<String> = std::env::args().collect();
    let Some(n) = args.iter().position(|a| a == "--grab").and_then(|i| args.get(i + 1)?.parse::<usize>().ok()) else {
        return;
    };
    let Some(device) = cameras.get(n) else {
        eprintln!("no camera {n}");
        std::process::exit(1);
    };
    let started = Instant::now();
    let capture = camera::start(&device.id, 1280, 720, 30).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    println!("opened in {:?}", started.elapsed());
    let mut frames = 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Next::Frame(frame) = capture.slot().wait(Duration::from_millis(200)) {
            if frames == 0 {
                let mean = frame.bgra.iter().map(|&b| b as u64).sum::<u64>() / frame.bgra.len().max(1) as u64;
                println!(
                    "first frame {}x{} after {:?}, mean byte {mean}",
                    frame.width,
                    frame.height,
                    started.elapsed()
                );
            }
            frames += 1;
            capture.slot().recycle(frame.bgra);
        }
    }
    println!("{frames} frames in 2 s");
}
