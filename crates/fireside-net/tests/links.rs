//! Voice over simulated links, before and after. Time is simulated too, so load doesn't matter.

#[path = "../sim/mod.rs"]
#[allow(dead_code)]
mod sim;

use std::time::Duration;

use sim::{Load, Outcome, Scenario, Sending, run};

fn both(scenario: Scenario) -> [Outcome; 2] {
    [Sending::Before, Sending::After].map(|sending| run(Scenario { sending, ..scenario }))
}

#[test]
fn random_loss_does_not_make_voice_late() {
    for (rtt, loss) in [(40, 0.01), (40, 0.03), (100, 0.01), (100, 0.03)] {
        let s = Scenario { rtt: Duration::from_millis(rtt), loss, ..Scenario::default() };
        let [before, after] = both(s);
        assert!(after.in_time() > 1.0 - loss - 0.01, "{rtt} ms, {loss}: {}", after.in_time());
        assert!(after.in_time() >= before.in_time() - 0.005, "{rtt} ms, {loss}");
    }
    let [before, _] = both(Scenario { loss: 0.03, ..Scenario::default() });
    assert!(before.in_time() < 0.9, "the simulation no longer shows the problem: {}", before.in_time());
}

#[test]
fn high_bitrates_are_not_dropped() {
    let s = Scenario { bitrate: 510_000, link: 20_000_000, ..Scenario::default() };
    let after = run(s);
    assert!(after.delivered() > 0.999, "{}", after.delivered());
}

#[test]
fn voice_does_not_pile_up_on_a_link_too_slow_for_it() {
    let [before, after] = both(Scenario { link: 300_000, ..Scenario::default() });
    // The link's own queue is 200 ms of it.
    assert!(after.percentile(1.0) < Duration::from_millis(400), "{:?}", after.percentile(1.0));
    assert!(before.percentile(0.5) > Duration::from_secs(1), "{:?}", before.percentile(0.5));
}

#[test]
fn a_slow_link_is_not_kept_overloaded() {
    for (rtt, buffer) in [(40, 50), (100, 50), (100, 200)] {
        let [rtt, buffer] = [rtt, buffer].map(Duration::from_millis);
        let [before, after] = both(Scenario { link: 300_000, rtt, buffer, ..Scenario::default() });
        assert!(after.overflow < before.overflow + 0.05, "{rtt:?}: {} then {}", before.overflow, after.overflow);
    }
}

#[test]
fn transfers_and_video_leave_voice_as_it_was() {
    for link in [300_000, 1_000_000] {
        for load in [Load::Transfer, Load::Video(2_500_000)] {
            let rtt = Duration::from_millis(40);
            let [before, after] = both(Scenario { link, load, rtt, speakers: 2, ..Scenario::default() });
            assert!(after.percentile(0.5) <= before.percentile(0.5) + Duration::from_millis(10), "{link} {load:?}");
            assert!(after.delivered() > before.delivered() - 0.01, "{link} {load:?}: {}", after.delivered());
            assert!(after.load_rate() > before.load_rate() * 0.95, "{link} {load:?}: {}", after.load_rate());
        }
    }
}

/// With this much voice, one packet's worth handed to QUIC at a time lets the file overtake the rest.
#[test]
fn a_transfer_does_not_overtake_several_speakers() {
    for (bitrate, link, rtt, loss) in
        [(510_000, 5_000_000, 20, 0.0), (510_000, 5_000_000, 20, 0.01), (64_000, 1_000_000, 40, 0.03)]
    {
        let rtt = Duration::from_millis(rtt);
        let [before, after] = both(Scenario { bitrate, link, rtt, loss, load: Load::Transfer, ..Scenario::default() });
        let name = format!("{bitrate} on {link}, {loss}");
        assert!(after.in_time() > before.in_time() - 0.02, "{name}: {} then {}", before.in_time(), after.in_time());
        assert!(after.delivered() > before.delivered() - 0.01, "{name}: {}", after.delivered());
    }
}

#[test]
fn another_connection_keeps_its_share_of_the_link() {
    let rtt = Duration::from_millis(40);
    let s = Scenario { link: 1_000_000, load: Load::Rival, rtt, speakers: 2, ..Scenario::default() };
    let [before, after] = both(s);
    assert!(after.load_rate() > before.load_rate() * 0.9, "{} then {}", before.load_rate(), after.load_rate());
}
