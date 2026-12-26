//! A connection whose network drops out, over a simulated link. Time is simulated too.

#[path = "../sim/mod.rs"]
#[allow(dead_code)]
mod sim;

use std::time::Duration;

use sim::{Outage, after_outage};

const MS: Duration = Duration::from_millis(1);
const DOWN: [bool; 2] = [true, false];
const UP: [bool; 2] = [false, true];
const BOTH: [bool; 2] = [true; 2];

/// Every combination of these outages, round trips in milliseconds, and people talking.
fn cases(secs: &[u64], rtts: &[u64], ways: [bool; 2]) -> Vec<Outage> {
    let mut cases = Vec::new();
    for &secs in secs {
        for &rtt in rtts {
            for speakers in [[0, 0], [3, 1]] {
                cases.push(Outage {
                    length: MS * 1000 * secs as u32,
                    rtt: MS * rtt as u32,
                    ways,
                    speakers,
                    ..Outage::default()
                });
            }
        }
    }
    cases
}

fn all_soon(cases: Vec<Outage>) {
    for o in cases {
        let after = after_outage(o);
        // A wait between nudges, one to be answered, and the lost packet's own way there. What was said
        // can take another nudge, for QUIC to be sure that it was lost.
        let wait = Duration::from_secs(1).max(o.rtt * 3);
        let within = |took: Option<Duration>, limit| took.is_some_and(|t| t <= limit + o.rtt * 3);
        for n in 0..2 {
            assert!(within(after.said[n], wait * 2), "{o:?}: {after:?}");
            assert!(o.speakers[n] == 0 || within(after.voice[n], wait), "{o:?}: {after:?}");
        }
    }
}

#[test]
fn everything_works_again_soon_after_the_network_is_back() {
    all_soon(cases(&[2, 5, 10, 20, 27], &[30, 200, 600], BOTH));
}

#[test]
fn also_when_nothing_reached_you() {
    all_soon(cases(&[2, 10, 20, 27], &[30, 200, 600], DOWN));
}

#[test]
fn also_when_nothing_of_yours_got_through() {
    all_soon(cases(&[2, 10, 20, 27], &[30, 200, 600], UP));
}

#[test]
fn also_when_packets_get_lost_once_its_back() {
    // How many of 120 took over 3 seconds.
    let slow = |nudges| -> usize {
        let after = |seed| {
            let ways = [BOTH, DOWN, UP][seed as usize % 3];
            let after = after_outage(Outage { ways, nudges, loss: 0.2, seed, rtt: MS * 200, ..Outage::default() });
            [after.said, after.voice].concat().into_iter().filter(|t| t.is_none_or(|t| t > MS * 3000)).count()
        };
        (1..=30).map(after).sum()
    };
    let (without, with) = (slow([false; 2]), slow(BOTH));
    assert!(with <= 12 && with * 4 < without, "{with}, {without} without nudges");
}

/// quinn tries larger packets early on, and doesn't mention those to what decides how much may be sent.
#[test]
fn also_while_quic_tries_larger_packets() {
    for secs in [11, 26] {
        let o = Outage { at: MS * 620, seed: 621, rtt: MS * 200, ways: UP, speakers: [0, 1], ..Outage::default() };
        let after = after_outage(Outage { length: Duration::from_secs(secs), ..o });
        assert!(after.voice[1].is_some_and(|t| t < MS * 2600), "{secs} s: {after:?}");
    }
}

#[test]
fn one_that_never_answers_is_left_alone_after_a_minute() {
    let nudges = sim::nudges_without_an_answer();
    assert!((50..=65).contains(&nudges), "{nudges}");
}

/// Why neither end does it unless the other does too.
#[test]
fn nudging_one_that_doesnt_only_holds_it_up() {
    // An app that talks to an old server: more often it hears nothing again before the connection ends.
    let never = |client| {
        let lost = |secs| {
            let length = Duration::from_secs(secs);
            after_outage(Outage { length, nudges: [false, client], ..Outage::default() }).voice[0].is_none()
        };
        (24..=28).filter(|secs| lost(*secs)).count()
    };
    let (without, with) = (never(false), never(true));
    assert!(with > without, "no longer: {with}, {without} without nudges");
    // A server with an old app: what you say arrives later.
    let late = |server| {
        let o = Outage { rtt: MS * 200, speakers: [1, 1], nudges: [server, false], ..Outage::default() };
        after_outage(o).voice[1].unwrap()
    };
    let (without, with) = (late(false), late(true));
    assert!(with > without + MS * 3000, "no longer: {with:?}, {without:?} without nudges");
}

#[test]
fn without_nudges_it_takes_about_as_long_again() {
    let after = after_outage(Outage { nudges: [false; 2], ..Outage::default() });
    assert!(after.voice[0].is_none_or(|t| t > Duration::from_secs(4)), "the simulation no longer shows it: {after:?}");
}

/// Only the keep-alive's packets: a nudge costs a phone battery, and two ends could keep each other at it.
#[test]
fn a_connection_that_works_is_left_alone() {
    for (rtt, exchanges) in [(MS * 30, 0), (MS * 30, 40), (MS * 600, 40)] {
        let packets = |nudges| sim::packets_in_five_minutes(rtt, exchanges, nudges);
        let (without, with) = (packets(false), packets(true));
        assert!(with <= without + without / 50 + 2, "{rtt:?}, {exchanges} exchanges: {with} packets, not {without}");
    }
}
