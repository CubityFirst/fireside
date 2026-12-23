//! The browser engine's decisions, apart from the Web Audio calls that carry them out (`web`), so
//! they can be tested anywhere.

use std::time::Duration;

use crate::{MOST_LATE, NoiseSuppression, SAMPLE_RATE, UNSAID};

/// Browsers queue the microphone's sound for Web Audio, up to about this long while all runs
/// smoothly, and don't say so.
const QUEUED: Duration = Duration::from_millis(20);

/// How many samples the microphone's sound takes to reach the worklet, going by the `latency` in
/// seconds the browser gives, if any: never fewer than that says. A figure that can't be true
/// doesn't silence anyone for good.
pub fn delay(latency: Option<f64>) -> usize {
    // Leaves out NaN too.
    let said = latency.filter(|&s| s >= 0.0).unwrap_or(UNSAID.as_secs_f64());
    let seconds = said.min(MOST_LATE.as_secs_f64()) + QUEUED.as_secs_f64();
    (seconds * f64::from(SAMPLE_RATE)).ceil() as usize
}

/// Numbers the sound a worklet hands over, so that what it captured before a change in what may be
/// sent is told from what it captured after, however long its messages wait. The page announces
/// each generation to the worklet, which starts a new frame and marks what follows with it. Only
/// sound of the latest is used, so once sending stops, whatever is still on its way is refused.
#[derive(Default)]
pub struct Generations {
    latest: u32,
    /// Its sound may be sent.
    allowed: bool,
    /// Samples of it that have arrived.
    arrived: usize,
    /// Samples the open microphone's sound takes to reach the worklet.
    delay: usize,
    /// The longest that was for any microphone this generation has sound of.
    longest: usize,
}

impl Generations {
    fn next(&mut self) -> u32 {
        self.latest += 1;
        self.arrived = 0;
        self.longest = self.delay;
        self.latest
    }

    /// Whether sound captured from now on may be sent. Returns the generation to announce if
    /// that's a change.
    pub fn allow(&mut self, allowed: bool) -> Option<u32> {
        (allowed != std::mem::replace(&mut self.allowed, allowed)).then(|| self.next())
    }

    /// A microphone was connected where there was none, or it was closed (with no `delay`).
    /// Returns the generation to announce.
    pub fn restart(&mut self, delay: usize) -> u32 {
        self.delay = delay;
        self.next()
    }

    /// Another microphone took over from the open one. The sound goes on as it was, but this one's
    /// may be older than what has arrived since sending was allowed.
    pub fn replaced(&mut self, delay: usize) {
        self.delay = delay;
        self.longest = self.longest.max(delay);
    }

    /// `len` samples of generation `id` arrived. How many of them, from the front, were captured
    /// before it was announced; `None` if they aren't to be used at all.
    pub fn accept(&mut self, id: u32, len: usize) -> Option<usize> {
        if id != self.latest {
            return None;
        }
        let refused = self.longest.saturating_sub(self.arrived).min(len);
        self.arrived = self.arrived.saturating_add(len);
        Some(refused)
    }
}

/// What the browser is asked to take out of the microphone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cleanup {
    pub echo_cancellation: bool,
    pub noise_suppression: bool,
}

impl Cleanup {
    pub fn new(echo_cancellation: bool, noise_suppression: NoiseSuppression) -> Self {
        Self { echo_cancellation, noise_suppression: noise_suppression.is_on() }
    }
}

/// What to do about an answer to a request for the microphone.
#[derive(Debug, PartialEq)]
pub enum Answer {
    /// Connect it, then let go of any that's open.
    Connect,
    /// Out of date: let go of it.
    Drop,
    /// There's no microphone. Say so.
    NoMicrophone,
    /// It can't be changed. Say so; the open one still works.
    NoChange,
}

/// Asking the browser for the microphone, which takes as long as the person does to answer.
/// Meanwhile it may stop being wanted, or be wanted differently.
pub struct Requests {
    wanted: bool,
    /// What the switches say.
    asked: Cleanup,
    /// What the open microphone was opened with.
    open: Option<Cleanup>,
    /// The request being answered. One at a time, so there's never more than one question.
    waiting: Option<Cleanup>,
    /// A change that failed, not tried again until the switches move.
    refused: Option<Cleanup>,
    /// It couldn't be opened, or was taken away. Not asked for again until it stops being wanted
    /// or a new test starts.
    failed: bool,
}

impl Requests {
    pub fn new(asked: Cleanup) -> Self {
        Self { wanted: false, asked, open: None, waiting: None, refused: None, failed: false }
    }

    pub fn want(&mut self, wanted: bool) {
        self.wanted = wanted;
        self.failed &= wanted;
    }

    pub fn set_cleanup(&mut self, asked: Cleanup) {
        if asked != self.asked {
            self.asked = asked;
            self.refused = None;
        }
    }

    /// A test starts: ask even if it was refused before.
    pub fn retry(&mut self) {
        self.failed = false;
    }

    /// The microphone to ask for now, if any.
    pub fn next(&mut self) -> Option<Cleanup> {
        let asked = Some(self.asked);
        let needed = self.wanted && !self.failed && self.open != asked && self.refused != asked;
        if !needed || self.waiting.is_some() {
            return None;
        }
        self.waiting = asked;
        asked
    }

    /// The request was answered: with a microphone, or not (`ok`). `connectable`: there's
    /// something to connect it to.
    pub fn answered(&mut self, ok: bool, connectable: bool) -> Answer {
        let answer = self.waiting.take();
        if !self.wanted || answer != Some(self.asked) || (ok && !connectable) {
            return Answer::Drop;
        }
        if ok { Answer::Connect } else { self.fail() }
    }

    /// Connecting it failed after all.
    pub fn fail(&mut self) -> Answer {
        if self.open.is_some() {
            self.refused = Some(self.asked);
            Answer::NoChange
        } else {
            self.failed = true;
            Answer::NoMicrophone
        }
    }

    /// The one asked for is connected.
    pub fn opened(&mut self) {
        self.open = Some(self.asked);
    }

    pub fn closed(&mut self) {
        self.open = None;
        self.refused = None;
    }

    /// The browser took it away.
    pub fn lost(&mut self) {
        self.closed();
        self.failed = true;
    }
}

/// Setting up the page's audio, which both the microphone and the speakers need.
#[derive(Debug, Default, PartialEq)]
pub enum Setup {
    #[default]
    Idle,
    /// Being set up, or running.
    Started,
    /// Not tried again until nothing wants it, or a new test starts.
    Failed,
}

/// Who to tell that it couldn't be set up.
#[derive(Debug, PartialEq)]
pub struct Tell {
    pub microphone: bool,
    pub speakers: bool,
}

impl Setup {
    /// Whether to set it up now.
    pub fn start(&mut self) -> bool {
        let start = *self == Self::Idle;
        if start {
            *self = Self::Started;
        }
        start
    }

    /// Nothing wants it any more, or a test starts, which has to hear that it failed.
    pub fn retry(&mut self) {
        if *self == Self::Failed {
            *self = Self::Idle;
        }
    }

    /// Whoever wanted it is told, so that a microphone test doesn't wait for one that never comes.
    pub fn fail(&mut self, wants_microphone: bool, wants_speakers: bool) -> Tell {
        *self = Self::Failed;
        Tell { microphone: wants_microphone, speakers: wants_speakers }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_from_before_a_change_is_refused() {
        let mut g = Generations::default();
        assert_eq!(g.accept(0, 960), Some(0), "nothing was announced, and nothing may be sent");
        let muted = g.restart(480);
        assert_eq!(g.allow(false), None, "no change");
        let talking = g.allow(true).unwrap();
        // One from before that waited, then new ones, which start with sound that was still on
        // its way from the microphone.
        assert_eq!(g.accept(muted, 960), None);
        assert_eq!(g.accept(talking, 300), Some(300));
        assert_eq!(g.accept(talking, 960), Some(180));
        assert_eq!(g.accept(talking, 960), Some(0));
        // Let go: what's still on its way was marked before the worklet heard of it.
        let muted = g.allow(false).unwrap();
        assert_eq!(g.accept(talking, 960), None);
        // Pressed again at once.
        let again = g.allow(true).unwrap();
        assert_eq!(g.accept(talking, 960), None);
        assert_eq!(g.accept(muted, 200), None);
        assert_eq!(g.accept(again, 960), Some(480));
    }

    #[test]
    fn sound_from_a_closed_microphone_is_refused() {
        let mut g = Generations::default();
        // A test, which closes the microphone as it ends. Then it opens again for a call.
        let test = g.restart(480);
        g.restart(0);
        let call = g.allow(true).unwrap();
        let opened = g.restart(480);
        assert_eq!(g.accept(test, 960), None);
        assert_eq!(g.accept(call, 960), None);
        assert_eq!(g.accept(opened, 960), Some(480), "it can start with some from the test");
    }

    #[test]
    fn a_replacement_goes_by_its_own_delay() {
        let ms = |ms: usize| ms * 48;
        // Pressed with 10 ms of delay, and replaced 15 ms later by one with 50.
        let mut g = Generations::default();
        g.restart(ms(10));
        let pressed = g.allow(true).unwrap();
        assert_eq!(g.accept(pressed, ms(15)), Some(ms(10)));
        g.replaced(ms(50));
        assert_eq!(g.accept(pressed, ms(20)), Some(ms(20)), "all from before the press");
        assert_eq!(g.accept(pressed, ms(20)), Some(ms(15)));
        assert_eq!(g.accept(pressed, ms(20)), Some(0));
        // Much later there's no gap.
        assert_eq!(g.accept(pressed, ms(100)), Some(0));
        g.replaced(ms(90));
        assert_eq!(g.accept(pressed, ms(20)), Some(0));
        // The next press goes by it too.
        g.allow(false);
        let pressed = g.allow(true).unwrap();
        assert_eq!(g.accept(pressed, ms(100)), Some(ms(90)));
        // One that's quicker, while the other's sound is still on its way.
        g.allow(false);
        let pressed = g.allow(true).unwrap();
        g.replaced(ms(10));
        assert_eq!(g.accept(pressed, ms(100)), Some(ms(90)));
        g.allow(false);
        let pressed = g.allow(true).unwrap();
        assert_eq!(g.accept(pressed, ms(100)), Some(ms(10)));
    }

    #[test]
    fn delays_are_believable() {
        let ms = |ms: usize| ms * 48;
        // Rounding may add a sample, never take one.
        let about = |latency, expected| (expected..=expected + 1).contains(&delay(latency));
        assert!(about(Some(0.01), ms(30)));
        assert!(about(Some(0.6), ms(620)), "whatever it says");
        assert!(about(Some(0.010_001), ms(30) + 1), "whole samples");
        assert!(about(Some(0.0), ms(20)));
        for nonsense in [None, Some(f64::NAN), Some(-1.0), Some(f64::NEG_INFINITY)] {
            assert!(about(nonsense, ms(40)), "{nonsense:?}");
        }
        for nonsense in [2.1, 1e9, f64::MAX, f64::INFINITY] {
            assert!(about(Some(nonsense), ms(2020)), "{nonsense}");
        }
    }

    #[test]
    fn a_very_slow_replacement_waits_as_long_as_it_says() {
        let mut g = Generations::default();
        g.restart(delay(Some(0.01)));
        g.replaced(delay(Some(0.6)));
        let pressed = g.allow(true).unwrap();
        let refused: usize = (0..50).map(|_| g.accept(pressed, 960).unwrap()).sum();
        assert!(refused >= 28_800, "{refused}");
        assert_eq!(g.accept(pressed, 960), Some(0), "and no longer");
    }

    /// A made-up browser: a worklet that messages take a while to reach and to come back from,
    /// and microphones with delays of their own, driven at random. Time is in samples.
    #[test]
    fn nothing_captured_when_it_mustnt_be_is_accepted() {
        const TICK: usize = 960;
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut random = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as usize % below
        };
        let (mut sent, mut whole) = (0, 0);
        for _ in 0..450 {
            let mut g = Generations::default();
            // A microphone: how late it really is, and what the browser says makes of it.
            let most = std::cell::Cell::new(0);
            let microphone = |random: &mut dyn FnMut(usize) -> usize| {
                let (said, really) = match random(40) {
                    0 => (Some(f64::INFINITY), random(96_000)),
                    1 => ([None, Some(f64::NAN), Some(-1.0)][random(3)], random(960)),
                    2..8 => {
                        let d = random(40_000);
                        (Some(d as f64 / 48_000.0), d)
                    }
                    _ => {
                        let d = random(6000);
                        (Some(d as f64 / 48_000.0), d)
                    }
                };
                most.set(most.get().max(delay(said)));
                (delay(said), really + random(960))
            };
            // On the page: since when sending has been allowed, and the open microphone.
            let mut since: Option<usize> = None;
            let mut mic: Option<usize> = None;
            // On their way: (arrives, generation) and (arrives, generation, when captured).
            let mut to_worklet: Vec<(usize, u32)> = Vec::new();
            let mut to_page: Vec<(usize, u32, Vec<usize>)> = Vec::new();
            // In the worklet.
            let (mut generation, mut frame) = (0, Vec::new());
            let slow = 1 + random(8000);
            let mut act = 0;
            // Everything happens on steps of 60 samples.
            for now in (0..150 * TICK).step_by(60) {
                let mut announce = |id: u32, after: usize| {
                    let arrives = to_worklet.last().map_or(0, |m| m.0).max(now + after);
                    to_worklet.push((arrives, id));
                };
                if now >= act {
                    act = now + if random(3) == 0 { random(600) } else { random(20_000) };
                    match (random(6), mic) {
                        (0, Some(_)) => {
                            mic = None;
                            announce(g.restart(0), random(slow));
                        }
                        (1, Some(_)) => {
                            let (delay, really) = microphone(&mut random);
                            mic = Some(really);
                            g.replaced(delay);
                        }
                        (0 | 1, None) => {
                            let (delay, really) = microphone(&mut random);
                            mic = Some(really);
                            announce(g.restart(delay), random(slow));
                        }
                        _ => {
                            since = if since.is_some() { None } else { Some(now) };
                            announce(g.allow(since.is_some()).expect("a change"), random(slow));
                        }
                    }
                }
                while to_worklet.first().is_some_and(|m| m.0 <= now) {
                    generation = to_worklet.remove(0).1;
                    frame.clear();
                }
                if let Some(delay) = mic {
                    frame.extend((now..now + 60).map(|heard| heard as isize - delay as isize));
                }
                if (now + 60) % TICK == 0 && !frame.is_empty() {
                    let arrives = to_page.last().map_or(0, |m| m.0).max(now + 60 + random(slow));
                    let captured = frame.drain(..).map(|at| at.max(0) as usize).collect();
                    to_page.push((arrives, generation, captured));
                }
                while to_page.first().is_some_and(|m| m.0 <= now) {
                    let (_, id, captured) = to_page.remove(0);
                    let Some(refused) = g.accept(id, captured.len()) else { continue };
                    let Some(since) = since else { continue };
                    let accepted = &captured[refused..];
                    assert!(accepted.iter().all(|&at| at >= since), "captured before it was allowed");
                    sent += accepted.len();
                    // Allowed for longer than any delay: whole, microphone replaced or not.
                    if captured.iter().all(|&at| at >= since + most.get()) {
                        assert!(refused == 0 || mic.is_none() || g.arrived <= most.get() + TICK);
                        whole += usize::from(refused == 0);
                    }
                }
            }
        }
        assert!(sent > 5_000_000 && whole > 2_000, "sent {sent}, {whole} whole");
    }

    /// Browsers only have the one: both levels ask for it.
    #[test]
    fn every_level_is_on_or_off_here() {
        assert_eq!(Cleanup::new(true, NoiseSuppression::Off), ECHO);
        for level in [NoiseSuppression::Standard, NoiseSuppression::Strong] {
            assert_eq!(Cleanup::new(true, level), BOTH);
        }
    }

    const BOTH: Cleanup = Cleanup { echo_cancellation: true, noise_suppression: true };
    const ECHO: Cleanup = Cleanup { echo_cancellation: true, noise_suppression: false };

    fn open() -> Requests {
        let mut r = Requests::new(BOTH);
        assert_eq!(r.next(), None, "not wanted");
        r.want(true);
        assert_eq!(r.next(), Some(BOTH));
        assert_eq!(r.next(), None, "one question at a time");
        assert_eq!(r.answered(true, true), Answer::Connect);
        r.opened();
        assert_eq!(r.next(), None);
        r
    }

    #[test]
    fn a_change_undone_before_its_answer_is_dropped() {
        let mut r = open();
        r.set_cleanup(ECHO);
        assert_eq!(r.next(), Some(ECHO));
        r.set_cleanup(BOTH);
        assert_eq!(r.next(), None);
        assert_eq!(r.answered(true, true), Answer::Drop);
        assert_eq!(r.next(), None, "the open one is already right");
        // Changed for good.
        r.set_cleanup(ECHO);
        assert_eq!(r.next(), Some(ECHO));
        assert_eq!(r.answered(true, true), Answer::Connect);
        r.opened();
        assert_eq!(r.next(), None);
    }

    #[test]
    fn a_failed_change_is_said_once_and_tried_when_asked_again() {
        let mut r = open();
        r.set_cleanup(ECHO);
        r.next();
        assert_eq!(r.answered(false, true), Answer::NoChange);
        assert_eq!(r.next(), None);
        r.set_cleanup(ECHO);
        assert_eq!(r.next(), None, "nothing moved");
        r.set_cleanup(BOTH);
        assert_eq!(r.next(), None, "the open one still has these");
        r.set_cleanup(ECHO);
        assert_eq!(r.next(), Some(ECHO));
        // A failure nobody is waiting for any more isn't worth a word.
        r.set_cleanup(BOTH);
        assert_eq!(r.answered(false, true), Answer::Drop);
    }

    #[test]
    fn a_microphone_no_longer_wanted_is_dropped() {
        let mut r = Requests::new(BOTH);
        r.want(true);
        r.next();
        r.want(false);
        assert_eq!(r.answered(true, true), Answer::Drop);
        r.want(true);
        assert_eq!(r.next(), Some(BOTH));
        assert_eq!(r.answered(true, false), Answer::Drop, "nothing to connect it to");
        assert_eq!(r.next(), Some(BOTH));
    }

    #[test]
    fn a_refused_microphone_is_asked_for_again_by_a_test() {
        let mut r = Requests::new(BOTH);
        r.want(true);
        r.next();
        assert_eq!(r.answered(false, true), Answer::NoMicrophone);
        assert_eq!(r.next(), None);
        r.retry();
        assert_eq!(r.next(), Some(BOTH));
        r.answered(true, true);
        r.opened();
        r.lost();
        assert_eq!(r.next(), None);
        r.want(false);
        r.want(true);
        assert_eq!(r.next(), Some(BOTH));
    }

    #[test]
    fn a_test_always_hears_that_audio_failed() {
        let mut setup = Setup::default();
        assert!(setup.start());
        assert!(!setup.start(), "once is enough");
        // In a call and muted: only the speakers. A test then has to hear it too.
        assert_eq!(setup.fail(false, true), Tell { microphone: false, speakers: true });
        assert!(!setup.start());
        setup.retry();
        assert!(setup.start());
        assert_eq!(setup.fail(true, true), Tell { microphone: true, speakers: true });
        // One that started while it was being set up.
        setup.retry();
        assert!(setup.start());
        setup.retry();
        assert_eq!(setup, Setup::Started, "still on its way");
        assert_eq!(setup.fail(true, false), Tell { microphone: true, speakers: false });
    }
}
