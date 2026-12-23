//! The sound of screen shares is mixed in the speakers' callback, where allocating or waiting can
//! stall the audio: starting, playing, losing packets and going quiet do neither there.
#![cfg(not(target_arch = "wasm32"))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Duration;

use fireside_audio::codec::Encoder;
use fireside_audio::mixer::{Mixer, TICK_LEN};
use fireside_audio::stream_sound::now_us;
use fireside_audio::{FRAME_SAMPLES, LocalUser};

thread_local! {
    /// Allocations and frees on this thread.
    static TOUCHED: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every call goes to the system allocator unchanged; this only counts them.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        TOUCHED.set(TOUCHED.get() + 1);
        // SAFETY: the caller keeps `alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        TOUCHED.set(TOUCHED.get() + 1);
        // SAFETY: the caller keeps `dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        TOUCHED.set(TOUCHED.get() + 1);
        // SAFETY: the caller keeps `realloc`'s contract.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn mixing_stream_sounds_never_allocates() {
    let mut mixer = Mixer::new();
    mixer.play_stream_sounds(true);
    let sounds = mixer.stream_sounds();
    let sound = sounds.open(LocalUser::default());
    // Leaves while the callback runs: freed by whoever dropped it.
    let mut brief = Some(sounds.open(LocalUser::default()));
    let mut encoder = Encoder::stereo(128_000);
    let tone: Vec<f32> = (0..FRAME_SAMPLES).map(|i| 0.3 * (i as f32 * 0.065).sin()).collect();
    let (ask, asked) = std::sync::mpsc::sync_channel::<()>(0);
    let (answer, answers) = std::sync::mpsc::sync_channel::<(usize, f32)>(0);
    let callback = std::thread::spawn(move || {
        let mut out = [0.0; TICK_LEN];
        while asked.recv().is_ok() {
            let before = TOUCHED.get();
            mixer.render(&mut out);
            let touched = TOUCHED.get() - before;
            answer.send((touched, out.iter().fold(0.0, |m, s| s.abs().max(m)))).unwrap();
        }
    });
    let (mut touched, mut loudest) = (0, 0.0f32);
    for i in 0..100u16 {
        let captured = now_us() as u64;
        encoder.encode(&tone, 1, |opus| {
            // Some never come, and it goes quiet for a while.
            if i % 9 != 5 && !(50..70).contains(&i) {
                sound.push(i, captured, opus);
                if let Some(brief) = &brief {
                    brief.push(i, captured, opus);
                }
            }
        });
        if i == 80 {
            brief = None;
        }
        ask.send(()).unwrap();
        let (new, peak) = answers.recv().unwrap();
        touched += new;
        loudest = loudest.max(peak);
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(ask);
    callback.join().unwrap();
    assert!(loudest > 0.1, "nothing was heard: {loudest}");
    assert!(sound.stats().lost > 0);
    assert_eq!(touched, 0, "the callback allocated or freed");
}
