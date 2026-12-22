//! Processing runs in the microphone's callback, where allocating can stall the audio. It does so
//! once, in a stream's very first frame, and never after: switching it on and off included.
#![cfg(not(target_arch = "wasm32"))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use fireside_audio::FRAME_SAMPLES;
use fireside_audio::enhance::Enhancer;
use fireside_audio::mixer::{Mixer, TICK_LEN};

mod support;

thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every call goes to the system allocator unchanged; this only counts them.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.set(ALLOCATED.get() + 1);
        // SAFETY: the caller keeps `alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller keeps `dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATED.set(ALLOCATED.get() + 1);
        // SAFETY: the caller keeps `realloc`'s contract.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Runs a new stream's callback on a thread of its own, as a device does, and returns what it
/// allocated in its first frame and after it. `on` says what's switched on in each frame.
fn allocated(channels: usize, on: impl Fn(usize) -> (bool, bool) + Send) -> (usize, usize) {
    let said: Vec<f32> =
        support::speech(1, 115.0, 12.0).into_iter().flat_map(|s| std::iter::repeat_n(s, channels)).collect();
    let sound: Vec<f32> = support::speech(2, 210.0, 12.0).into_iter().flat_map(|s| [s, -0.5 * s]).collect();
    let ring = Mixer::new().played();
    // Made elsewhere, by the thread that opens the device.
    let mut enhancer = Enhancer::new(channels, ring.clone());
    let callback = move || {
        let mut frame = Vec::with_capacity(FRAME_SAMPLES * channels);
        let start = ALLOCATED.get();
        let mut first = 0;
        for (i, (said, sound)) in
            said.chunks_exact(FRAME_SAMPLES * channels).zip(sound.as_chunks::<TICK_LEN>().0).enumerate()
        {
            ring.push(sound);
            frame.clear();
            frame.extend_from_slice(said);
            let (echo, noise) = on(i);
            enhancer.process(&mut frame, echo, noise);
            if i == 0 {
                first = ALLOCATED.get() - start;
            }
        }
        (first, ALLOCATED.get() - start - first)
    };
    std::thread::scope(|s| s.spawn(callback).join().unwrap())
}

#[test]
fn only_the_first_frame_allocates() {
    for channels in [1, 2] {
        // Both off, then each switched on, then every combination in turn.
        for (what, on) in [
            ("noise suppression first", (|i| (i >= 200, i >= 50)) as fn(usize) -> (bool, bool)),
            ("echo cancellation first", |i| (i >= 50, i >= 200)),
            ("both from the start", |_| (true, true)),
            ("on and off", |i| (i / 40 % 2 == 1, i / 80 % 2 == 1)),
        ] {
            let (first, after) = allocated(channels, on);
            assert_eq!(after, 0, "{what}, {channels} channels");
            assert!(first > 0, "the counter works");
        }
    }
}
