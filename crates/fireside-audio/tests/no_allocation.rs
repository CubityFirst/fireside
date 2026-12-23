//! Processing runs in the microphone's callback, where allocating can stall the audio. It does so
//! once, in a stream's very first frame, and never after: switching it on and off included.
//!
//! Strong noise suppression is the exception (see `enhance` for why): `tract`, which runs its
//! model, allocates in every block. Only while it runs, though, and not when it's switched off.
#![cfg(not(target_arch = "wasm32"))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use fireside_audio::NoiseSuppression::{Off, Standard, Strong};
use fireside_audio::enhance::Enhancer;
use fireside_audio::mixer::{Mixer, TICK_LEN};
use fireside_audio::strong;
use fireside_audio::{FRAME_SAMPLES, NoiseSuppression};

mod support;

thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
    /// Bytes allocated less those freed.
    static HELD: Cell<isize> = const { Cell::new(0) };
}

fn count(allocations: usize, bytes: isize) {
    ALLOCATED.set(ALLOCATED.get() + allocations);
    HELD.set(HELD.get() + bytes);
}

struct Counting;

// SAFETY: every call goes to the system allocator unchanged; this only counts them.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(1, layout.size() as isize);
        // SAFETY: the caller keeps `alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(0, -(layout.size() as isize));
        // SAFETY: the caller keeps `dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(1, size as isize - layout.size() as isize);
        // SAFETY: the caller keeps `realloc`'s contract.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Runs a new stream's callback on a thread of its own, as a device does, and returns what it
/// allocated in its first frame, after it, and while strong ran. `on` says what's switched on in
/// each frame.
fn allocated(channels: usize, on: impl Fn(usize) -> (bool, NoiseSuppression) + Send) -> (usize, usize, usize) {
    let said: Vec<f32> =
        support::speech(1, 115.0, 12.0).into_iter().flat_map(|s| std::iter::repeat_n(s, channels)).collect();
    let sound: Vec<f32> = support::speech(2, 210.0, 12.0).into_iter().flat_map(|s| [s, -0.5 * s]).collect();
    let ring = Mixer::new().played();
    // Made elsewhere, by the thread that opens the device.
    let mut enhancer = Enhancer::new(channels, ring.clone());
    assert!(enhancer.set_strong(strong::Strong::load(channels).unwrap().offline()).is_none());
    let callback = move || {
        let mut frame = Vec::with_capacity(FRAME_SAMPLES * channels);
        let (mut first, mut after, mut while_strong) = (0, 0, 0);
        let mut was = Off;
        for (i, (said, sound)) in
            said.chunks_exact(FRAME_SAMPLES * channels).zip(sound.as_chunks::<TICK_LEN>().0).enumerate()
        {
            ring.push(sound);
            frame.clear();
            frame.extend_from_slice(said);
            let (echo, noise) = on(i);
            let start = ALLOCATED.get();
            enhancer.process(&mut frame, echo, noise);
            // It takes one more frame to fade out.
            *match (i, was, noise) {
                (_, Strong, _) | (_, _, Strong) => &mut while_strong,
                (0, ..) => &mut first,
                _ => &mut after,
            } += ALLOCATED.get() - start;
            was = noise;
        }
        (first, after, while_strong)
    };
    std::thread::scope(|s| s.spawn(callback).join().unwrap())
}

#[test]
fn only_the_first_frame_allocates() {
    for channels in [1, 2] {
        // Both off, then each switched on, then every combination in turn.
        let on = |on| if on { Standard } else { Off };
        type Switches<'a> = &'a (dyn Fn(usize) -> (bool, NoiseSuppression) + Sync);
        let cases: [(&str, Switches); 6] = [
            ("noise suppression first", &|i| (i >= 200, on(i >= 50))),
            ("echo cancellation first", &|i| (i >= 50, on(i >= 200))),
            ("both from the start", &|_| (true, Standard)),
            ("on and off", &|i| (i / 40 % 2 == 1, on(i / 80 % 2 == 1))),
            // Heard after the first second.
            ("strong, then standard", &|i| (true, if (1..100).contains(&i) { Strong } else { Standard })),
            ("strong, then off", &|i| (i % 7 == 0, if (1..100).contains(&i) { Strong } else { Off })),
        ];
        for (what, on) in cases {
            let (first, after, while_strong) = allocated(channels, on);
            assert_eq!(after, 0, "{what}, {channels} channels");
            assert_eq!(while_strong > 0, what.starts_with("strong"), "{what}, {channels} channels");
            assert!(first > 0, "the counter works");
        }
    }
}

/// What it takes to keep strong noise suppression loaded, and to copy it for a stream.
#[test]
#[ignore = "a measurement, not a check"]
fn what_strong_holds() {
    let measure = |what: &str, make: &mut dyn FnMut()| {
        let (held, started) = (HELD.get(), std::time::Instant::now());
        make();
        println!("{what}: {:.1?}, {:.2} MB", started.elapsed(), (HELD.get() - held) as f64 / 1e6);
    };
    let mut loaded = None;
    measure("loading", &mut || loaded = Some(strong::Strong::load(1).unwrap()));
    let loaded = loaded.unwrap();
    for channels in [1, 2] {
        for _ in 0..3 {
            let mut copy = None;
            measure(&format!("a copy, {channels} channels"), &mut || {
                copy = Some(loaded.for_stream(channels, strong::Pace::default()))
            });
            let mut enhancer = Enhancer::new(channels, Mixer::new().played());
            assert!(enhancer.set_strong(copy.unwrap().offline()).is_none());
            let mut frame = vec![0.1; FRAME_SAMPLES * channels];
            enhancer.process(&mut frame, false, Standard);
            assert!(enhancer.set_strong(loaded.for_stream(channels, strong::Pace::default()).offline()).is_some());
            measure("  in its first two frames", &mut || {
                enhancer.process(&mut frame, false, Strong);
                enhancer.process(&mut frame, false, Strong);
            });
        }
    }
}
