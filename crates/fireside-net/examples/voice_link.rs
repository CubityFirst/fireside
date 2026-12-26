//! Voice over simulated links, with quinn's defaults and with this crate:
//! `cargo run -p fireside-net --example voice_link`

#[path = "../sim/mod.rs"]
#[allow(dead_code)]
mod sim;

use std::time::Duration;

use sim::{Load, Outcome, Scenario, Sending, run};

/// Each row is this many runs with different losses, taken together.
const RUNS: u64 = 4;

fn main() {
    let ms = Duration::from_millis;
    let base = Scenario::default();
    let mut groups: Vec<(&str, Vec<(String, Scenario)>)> = Vec::new();

    let mut rows = Vec::new();
    for rtt in [40, 100] {
        for loss in [0.0, 0.01, 0.03] {
            let name = format!("{rtt} ms, {:.0}% loss", loss * 100.0);
            rows.push((name, Scenario { rtt: ms(rtt), loss, ..base }));
        }
    }
    groups.push(("Enough bandwidth (10 Mbps), 5 speakers at 64 kbps", rows));

    let mut rows = Vec::new();
    for rtt in [40, 100] {
        for (link, buffer) in
            [(300_000, 50), (300_000, 200), (300_000, 1000), (500_000, 50), (500_000, 200), (1_000_000, 200)]
        {
            for loss in [0.0, 0.03] {
                let name = format!("{rtt} ms, {} kbps, {buffer} ms queue, {:.0}% loss", link / 1000, loss * 100.0);
                rows.push((name, Scenario { rtt: ms(rtt), link, buffer: ms(buffer), loss, ..base }));
            }
        }
    }
    groups.push(("Slow links, 5 speakers at 64 kbps (needs about 450 kbps)", rows));

    let mut rows = Vec::new();
    for (speakers, bitrate, link, rtt) in [
        (2, 64_000, 300_000, 40),
        (5, 64_000, 1_000_000, 40),
        (5, 64_000, 1_000_000, 100),
        (5, 64_000, 5_000_000, 100),
        (5, 510_000, 5_000_000, 20),
        (5, 510_000, 50_000_000, 40),
    ] {
        for (load, what) in
            [(Load::Transfer, "file"), (Load::Video(2_500_000), "2.5 Mbps video"), (Load::Rival, "other's file")]
        {
            for loss in [0.0, 0.01] {
                let [voice, link_kbps] = [bitrate, link].map(|b| b / 1000);
                let name =
                    format!("{speakers}x{voice}k, {link_kbps} kbps, {rtt} ms, {what}, {:.0}% loss", loss * 100.0);
                rows.push((name, Scenario { speakers, bitrate, link, load, loss, rtt: ms(rtt), ..base }));
            }
        }
    }
    groups.push(("Sharing the link, 200 ms queue", rows));

    let mut rows = Vec::new();
    for (speakers, bitrate) in [(1, 64_000), (1, 510_000), (5, 510_000), (10, 64_000)] {
        for loss in [0.0, 0.01, 0.03] {
            let name = format!("{speakers} at {} kbps, {:.0}% loss", bitrate / 1000, loss * 100.0);
            rows.push((name, Scenario { speakers, bitrate, loss, link: 20_000_000, ..base }));
        }
    }
    rows.push(("5 at 510 kbps on 1 Mbps".to_owned(), Scenario { bitrate: 510_000, link: 1_000_000, ..base }));
    rows.push(("5 at 64 kbps, 1 s outage".to_owned(), Scenario { outage: ms(1000), ..base }));
    rows.push(("5 at 64 kbps, 5 s outage".to_owned(), Scenario { outage: ms(5000), ..base }));
    groups.push(("Other voice, 100 ms, 20 Mbps unless it says", rows));

    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(4);
    for (title, rows) in groups {
        println!("\n{title}");
        println!("{:56}{:^45} {:^45}", "", "before", "after");
        let columns = "in time  arrived    p50    p99    max  load  drop";
        println!("{:56}{columns} | {columns}", "");
        let mut jobs = rows.iter().map(|(_, s)| (*s, None)).collect::<Vec<_>>();
        let per_thread = jobs.len().div_ceil(threads);
        std::thread::scope(|scope| {
            for jobs in jobs.chunks_mut(per_thread) {
                scope.spawn(move || {
                    for (s, done) in jobs {
                        *done =
                            Some([Sending::Before, Sending::After].map(|sending| several(Scenario { sending, ..*s })));
                    }
                });
            }
        });
        for ((name, _), (_, done)) in rows.iter().zip(jobs) {
            let [before, after] = done.unwrap().map(|o| describe(&o));
            println!("{name:56}{before} | {after}");
        }
    }
    println!("\nTimes are ms later than on an empty link. In time: at most 40. Load: Mbps. Drop: packets");
    println!("the link had no room for.");
}

fn several(s: Scenario) -> Outcome {
    let mut all = Outcome::default();
    for seed in 1..=RUNS {
        let one = run(Scenario { seed, ..s });
        all.sent += one.sent;
        all.delays.extend(one.delays);
        all.load += one.load;
        all.overflow += one.overflow / RUNS as f64;
        all.length += one.length;
    }
    all.delays.sort();
    all
}

fn describe(o: &Outcome) -> String {
    let ms = |p| o.percentile(p).as_millis();
    format!(
        "{:6.1}% {:7.1}% {:6} {:6} {:6} {:5.2} {:4.1}%",
        o.in_time() * 100.0,
        o.delivered() * 100.0,
        ms(0.5),
        ms(0.99),
        ms(1.0),
        o.load_rate() / 1e6,
        o.overflow * 100.0
    )
}
