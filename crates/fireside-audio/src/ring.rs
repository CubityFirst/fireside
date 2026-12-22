//! A lock-free queue of samples from one audio callback to another, which can't wait on each
//! other: what the speakers play on its way to the echo canceller, and the microphone on its way
//! to your own ears while testing it.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// One thread writes and one reads. Breaking that garbles audio but nothing worse: every slot is
/// an atomic. Nothing here blocks or allocates after [`Ring::new`].
pub struct Ring {
    /// Samples as bits. The length is a power of two, so positions can wrap freely.
    slots: Box<[AtomicU32]>,
    /// Samples ever read and written.
    read: AtomicUsize,
    written: AtomicUsize,
}

impl Ring {
    /// Holds at least `capacity` samples.
    pub fn new(capacity: usize) -> Self {
        Self {
            slots: (0..capacity.next_power_of_two()).map(|_| AtomicU32::new(0)).collect(),
            read: AtomicUsize::new(0),
            written: AtomicUsize::new(0),
        }
    }

    /// Samples waiting to be read.
    pub fn len(&self) -> usize {
        self.written.load(Ordering::Acquire).wrapping_sub(self.read.load(Ordering::Acquire))
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Writer: queues all of `samples`, or none of them if they don't fit (nobody is reading), so
    /// interleaved channels can't slip.
    pub fn push(&self, samples: &[f32]) -> bool {
        if self.slots.len() - self.len() < samples.len() {
            return false;
        }
        let at = self.written.load(Ordering::Relaxed);
        for (i, s) in samples.iter().enumerate() {
            self.slots[at.wrapping_add(i) & (self.slots.len() - 1)].store(s.to_bits(), Ordering::Relaxed);
        }
        self.written.store(at.wrapping_add(samples.len()), Ordering::Release);
        true
    }

    /// Reader: fills all of `out`, or leaves it alone if there isn't enough yet.
    pub fn pop(&self, out: &mut [f32]) -> bool {
        if self.len() < out.len() {
            return false;
        }
        let at = self.read.load(Ordering::Relaxed);
        for (i, o) in out.iter_mut().enumerate() {
            *o = f32::from_bits(self.slots[at.wrapping_add(i) & (self.slots.len() - 1)].load(Ordering::Relaxed));
        }
        self.read.store(at.wrapping_add(out.len()), Ordering::Release);
        true
    }

    /// Reader: throws away the oldest `samples`.
    pub fn skip(&self, samples: usize) {
        let samples = samples.min(self.len());
        self.read.store(self.read.load(Ordering::Relaxed).wrapping_add(samples), Ordering::Release);
    }

    /// Reader: throws away everything queued.
    pub fn clear(&self) {
        self.skip(usize::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queues_in_order_across_the_wrap() {
        let ring = Ring::new(6); // Rounded up to 8.
        let mut out = [0.0; 3];
        assert!(!ring.pop(&mut out));
        for round in 0..10 {
            let base = round as f32 * 3.0;
            assert!(ring.push(&[base, base + 1.0, base + 2.0]));
            assert!(ring.pop(&mut out));
            assert_eq!(out, [base, base + 1.0, base + 2.0]);
        }
        assert!(ring.is_empty());
    }

    #[test]
    fn takes_all_or_nothing_when_full() {
        let ring = Ring::new(8);
        assert!(ring.push(&[1.0; 6]));
        assert!(!ring.push(&[2.0; 4]));
        assert_eq!(ring.len(), 6);
        ring.skip(4);
        assert!(ring.push(&[2.0; 4]));
        ring.clear();
        assert!(ring.is_empty());
    }

    #[test]
    fn one_thread_can_write_while_another_reads() {
        let ring = std::sync::Arc::new(Ring::new(64));
        let writer = std::thread::spawn({
            let ring = ring.clone();
            move || {
                for i in 0..20_000 {
                    while !ring.push(&[i as f32, -(i as f32)]) {
                        std::thread::yield_now();
                    }
                }
            }
        });
        let mut out = [0.0; 2];
        for i in 0..20_000 {
            while !ring.pop(&mut out) {
                std::thread::yield_now();
            }
            assert_eq!(out, [i as f32, -(i as f32)]);
        }
        writer.join().unwrap();
    }
}
