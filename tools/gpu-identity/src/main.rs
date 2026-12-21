//! Terminal front end: `gpu-identity [target-level]`. Ctrl+C stops; running again resumes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use gpu_identity::{Paths, Report, expected_secs, human, search};

fn main() -> anyhow::Result<()> {
    let paths = Paths::locate()?;
    let id = paths.load_identity()?;
    let level = id.security_level();
    let target: u8 = match std::env::args().nth(1) {
        Some(arg) => arg.parse().context("target level must be a number")?,
        None => level + 2,
    };
    println!("Identity {} at level {level}, target {target}", id.uid());
    println!("({})", paths.identity.display());
    if level >= target {
        println!("Already there.");
        return Ok(());
    }
    println!("Restart Fireside afterwards to pick up the new level.\n");

    let stop = Arc::new(AtomicBool::new(false));
    ctrlc::set_handler({
        let stop = stop.clone();
        move || stop.store(true, Ordering::Relaxed)
    })?;

    let started = Instant::now();
    let mut last_report = Instant::now();
    let mut best = level;
    let reached = search(&paths, target, &stop, |report| match report {
        Report::Gpu(name) => println!("GPU: {name}"),
        Report::SelfTest(n) => println!("Self-test passed: {n} GPU hits matched the CPU."),
        Report::Improved { level, counter } => {
            best = level;
            println!("  level {level} at counter {counter}  (saved, {:.0?} elapsed)", started.elapsed());
        }
        Report::Progress { rate, .. } => {
            if last_report.elapsed() >= Duration::from_secs(5) {
                let eta = expected_secs(target, rate).map_or_else(String::new, human);
                println!("{:.2} GH/s, best {best}, expected time to level {target}: {eta}", rate / 1e9);
                last_report = Instant::now();
            }
        }
    })?;
    if reached >= target {
        println!("Reached level {reached}. Restart Fireside to use it.");
    } else {
        println!("Stopped at level {reached}. Run again to carry on from here.");
    }
    Ok(())
}
