//! Decoded avatars, server icons and custom emoji, by hash.
//!
//! The core hands over each one's bytes ([`Event::ImageReady`](fireside_core::Event::ImageReady))
//! and this keeps it decoded for drawing. Whoever the bytes came from, two things bound what
//! that costs:
//!
//! - A picture is decoded no larger than [`SIDE`] pixels, however large its file says it is. The
//!   decoder also refuses anything over the protocol's limits ([`LIMITS`]), in case a file's
//!   headers got it past [`validate`](fireside_proto::image::validate) by lying.
//! - Only so many stay decoded ([`MAX_KEPT`], [`MAX_BYTES`]). Past that, the ones drawn longest
//!   ago are let go, and asked of the core again
//!   ([`Command::WantImages`](fireside_core::Command::WantImages)) when something draws them.
//!   A screen that draws more than fit keeps them all, up to twice as many ([`HARD`]). Past
//!   that the largest go, and draw as if there were no picture.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;

use fireside_proto::ImageHash;
use fireside_proto::image::MAX_IMAGE_SIDE;
use rune::{ImageCache, ImageLimits};

/// Longest side a picture is decoded to, in pixels. The largest the app draws one is 80 points
/// (a profile card), which is this many pixels at two to the point.
const SIDE: u32 = 160;

/// Most pictures kept decoded, unless more are on screen.
const MAX_KEPT: usize = 2048;

/// Most memory they may take together, unless more are on screen. A still picture is at most a
/// seventh of a megabyte, so this is about a thousand of the largest.
const MAX_BYTES: usize = 128 * 1024 * 1024;

/// How many times [`MAX_KEPT`] and [`MAX_BYTES`] the pictures on screen may come to.
const HARD: usize = 2;

/// Most decoded pixels an animation keeps for all its frames; a longer one decodes each frame
/// as it plays instead.
const ANIMATION_BYTES: u64 = 2 * 1024 * 1024;

/// Most pictures waited for at once.
const MAX_ASKED: usize = 4096;

const MAX_PIXELS: u64 = MAX_IMAGE_SIDE as u64 * MAX_IMAGE_SIDE as u64;

/// What the decoder may read: a file no larger than the protocol allows, with room for formats
/// that take eight bytes a pixel while they decode.
const LIMITS: ImageLimits = ImageLimits::new()
    .with_max_side(MAX_IMAGE_SIDE)
    .with_max_pixels(MAX_PIXELS)
    .with_max_alloc(MAX_PIXELS * 8)
    .with_stream_animations_over(ANIMATION_BYTES);

/// Decodes an avatar, icon or emoji for drawing: scaled down to [`SIDE`], within [`LIMITS`].
fn decode(cache: &ImageCache, bytes: Arc<[u8]>) -> rune::Image {
    cache.load_scaled_with_limits(bytes, SIDE as f32, 1.0, LIMITS)
}

struct Kept {
    image: rune::Image,
    /// The size of its file, which an animation holds on to for the frames it has yet to decode.
    file: usize,
    /// The view pass that last drew it (see [`Pictures::begin_view`]); 0 if none has.
    drawn: Cell<u64>,
    /// The view pass it arrived during. Until the next one, nothing has had the chance to draw it.
    arrived: u64,
}

impl Kept {
    /// The memory it takes, as far as it has decoded.
    fn bytes(&self) -> usize {
        self.image.decoded_bytes() + if self.image.is_animated() { self.file } else { 0 }
    }
}

pub struct Pictures {
    kept: HashMap<ImageHash, Kept>,
    max_kept: usize,
    max_bytes: usize,
    /// Counts view passes, so what the screen shows now can be told from what it showed before.
    view: Cell<u64>,
    /// Pictures something drew that aren't here, each with the view pass that last wanted it.
    /// They've been asked of the core, or were let go for want of room, and aren't asked for
    /// again until they arrive or there's room.
    asked: RefCell<HashMap<ImageHash, u64>>,
    /// The view pass that last made room in `asked`.
    swept: Cell<u64>,
    /// Some pictures may still be decoding, so their size isn't counted yet.
    unsettled: bool,
    /// The screen drew more than fit, so some were let go while it showed them.
    crowded: bool,
}

impl Default for Pictures {
    fn default() -> Self {
        Self::with_limits(MAX_KEPT, MAX_BYTES)
    }
}

impl Pictures {
    fn with_limits(max_kept: usize, max_bytes: usize) -> Self {
        Self {
            kept: HashMap::new(),
            max_kept,
            max_bytes,
            view: Cell::new(1),
            asked: RefCell::default(),
            swept: Cell::new(0),
            unsettled: false,
            crowded: false,
        }
    }

    /// The picture for `hash`, if it's decoded (or decoding). Counts as drawing it.
    pub fn get(&self, hash: &ImageHash) -> Option<&rune::Image> {
        let kept = self.kept.get(hash)?;
        kept.drawn.set(self.view.get());
        Some(&kept.image)
    }

    /// Whether to ask the core for `hash`, which something wants to draw and isn't here: true
    /// the first time, and not again until it has arrived.
    pub fn ask(&self, hash: ImageHash) -> bool {
        let view = self.view.get();
        let mut asked = self.asked.borrow_mut();
        if let Some(wanted) = asked.get_mut(&hash) {
            *wanted = view;
            return false;
        }
        if asked.len() >= MAX_ASKED {
            // Forgets the ones nothing draws any more, once a view pass. The rest stay: asking
            // for them again would bring nothing new.
            if self.swept.replace(view) == view {
                return false;
            }
            asked.retain(|_, wanted| *wanted + 1 >= view);
            if asked.len() >= MAX_ASKED {
                return false;
            }
        }
        asked.insert(hash, view);
        true
    }

    /// Decodes the picture for `hash` and keeps it, making room if it needs to.
    pub fn load(&mut self, cache: &ImageCache, hash: ImageHash, bytes: impl Into<Arc<[u8]>>) {
        let bytes = bytes.into();
        let file = bytes.len();
        self.insert(hash, decode(cache, bytes), file);
    }

    fn insert(&mut self, hash: ImageHash, image: rune::Image, file: usize) {
        self.asked.get_mut().remove(&hash);
        self.kept.insert(hash, Kept { image, file, drawn: Cell::new(0), arrived: self.view.get() });
        self.trim();
    }

    /// The start of a view pass. Pictures drawn from here on are the ones on screen.
    pub fn begin_view(&self) {
        self.view.set(self.view.get() + 1);
    }

    /// Run every so often: pictures count for what they take once they've decoded, and ones
    /// let go for want of room can come back once the screen draws fewer.
    pub fn settle(&mut self) {
        if self.unsettled || self.crowded {
            self.trim();
        }
    }

    /// Lets go of pictures until what's kept fits: the ones drawn longest ago first, but none
    /// that the latest view pass drew (it would only be asked for again) or that arrived since
    /// (nothing has had the chance to draw it). If those alone come to more than [`HARD`] times
    /// what fits, the largest of them go too, and stay away while the screen is that full.
    fn trim(&mut self) {
        let on_screen = self.view.get();
        let mut bytes: usize = 0;
        self.unsettled = false;
        for kept in self.kept.values() {
            bytes = bytes.saturating_add(kept.bytes());
            self.unsettled |= !kept.image.is_ready() && kept.image.error().is_none();
        }
        let (max_kept, max_bytes) = (self.max_kept, self.max_bytes);
        let fits = |count: usize, bytes: usize, times: usize| {
            count <= max_kept.saturating_mul(times) && bytes <= max_bytes.saturating_mul(times)
        };
        if !fits(self.kept.len(), bytes, 1) {
            let mut idle: Vec<(u64, ImageHash)> = self
                .kept
                .iter()
                .filter(|(_, kept)| kept.drawn.get() != on_screen && kept.arrived != on_screen)
                .map(|(hash, kept)| (kept.drawn.get(), *hash))
                .collect();
            idle.sort_unstable();
            for (_, hash) in idle {
                if fits(self.kept.len(), bytes, 1) {
                    break;
                }
                if let Some(kept) = self.kept.remove(&hash) {
                    bytes = bytes.saturating_sub(kept.bytes());
                }
            }
        }
        if fits(self.kept.len(), bytes, 1) {
            // There's room again for whatever was let go while the screen was too full.
            if std::mem::take(&mut self.crowded) {
                self.asked.get_mut().clear();
            }
            return;
        }
        if fits(self.kept.len(), bytes, HARD) {
            return;
        }
        self.crowded = true;
        let mut largest: Vec<(usize, ImageHash)> = self.kept.iter().map(|(hash, kept)| (kept.bytes(), *hash)).collect();
        largest.sort_unstable_by(|a, b| b.cmp(a));
        let asked = self.asked.get_mut();
        for (size, hash) in largest {
            if fits(self.kept.len(), bytes, HARD) {
                break;
            }
            self.kept.remove(&hash);
            bytes = bytes.saturating_sub(size);
            // Noted as waited for, so drawing it doesn't bring it straight back. With no room
            // to note it, it isn't asked for either (see `ask`).
            if asked.len() < MAX_ASKED {
                asked.insert(hash, on_screen);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache() -> ImageCache {
        ImageCache::new(Arc::new(|| {}))
    }

    fn hash(n: u32) -> ImageHash {
        let mut hash = [0; 32];
        hash[..4].copy_from_slice(&n.to_be_bytes());
        hash
    }

    fn png(n: u32, w: u32, h: u32) -> Vec<u8> {
        // A different colour each, so the cache doesn't share one decode between them.
        let [r, g, b, _] = n.to_le_bytes();
        let rgba: Vec<u8> = [r, g, b, 255].repeat((w * h) as usize);
        rune::encode_png_rgba8(w, h, &rgba).expect("encoding a test picture")
    }

    /// Adds picture `n`, `side` by `side` pixels, and waits for it to decode.
    fn add(pictures: &mut Pictures, cache: &ImageCache, n: u32, side: u32) {
        let image = decode(cache, png(n, side, side).into());
        image.wait().expect("decoding a test picture");
        pictures.insert(hash(n), image, 0);
    }

    /// Which of the first `n` pictures are kept.
    fn kept(pictures: &Pictures, n: u32) -> Vec<u32> {
        (0..n).filter(|n| pictures.kept.contains_key(&hash(*n))).collect()
    }

    #[test]
    fn pictures_are_decoded_small() {
        let cache = cache();
        // As large as the protocol lets a picture be: decoded, it fits the drawing size.
        let big = decode(&cache, png(1, MAX_IMAGE_SIDE, MAX_IMAGE_SIDE).into());
        assert_eq!(big.wait(), Ok([SIDE, SIDE]));
        assert!(big.decoded_bytes() <= (SIDE * SIDE * 4) as usize * 4 / 3 + 16, "{} bytes", big.decoded_bytes());
        // One that isn't square keeps its shape, and small ones aren't enlarged.
        assert_eq!(decode(&cache, png(2, 1024, 256).into()).wait(), Ok([SIDE, SIDE / 4]));
        assert_eq!(decode(&cache, png(3, 48, 48).into()).wait(), Ok([48, 48]));
    }

    #[test]
    fn the_decoder_refuses_what_the_protocol_does() {
        let cache = cache();
        let wide = png(1, MAX_IMAGE_SIDE + 1, 4);
        // The header check would have stopped this; a file that lied to it gets no further.
        assert!(fireside_proto::image::validate(&wide).is_err());
        assert!(decode(&cache, wide.into()).wait().is_err());
    }

    #[test]
    fn lets_go_of_the_ones_drawn_longest_ago() {
        let cache = cache();
        let mut pictures = Pictures::with_limits(4, usize::MAX);
        for n in 0..4 {
            add(&mut pictures, &cache, n, 8);
        }
        // A view pass draws the first two; the next draws only the second.
        pictures.begin_view();
        assert!(pictures.get(&hash(0)).is_some() && pictures.get(&hash(1)).is_some());
        pictures.begin_view();
        assert!(pictures.get(&hash(1)).is_some());
        // More arrive. The ones never drawn go first, then the one drawn longest ago.
        add(&mut pictures, &cache, 4, 8);
        assert_eq!(kept(&pictures, 5), [0, 1, 3, 4]);
        add(&mut pictures, &cache, 5, 8);
        assert_eq!(kept(&pictures, 6), [0, 1, 4, 5]);
        add(&mut pictures, &cache, 6, 8);
        assert_eq!(kept(&pictures, 7), [1, 4, 5, 6]);
        // What's left is on screen or hasn't had the chance to be, so one more is one too many
        // rather than a picture let go only to be loaded again.
        add(&mut pictures, &cache, 7, 8);
        assert_eq!(kept(&pictures, 8), [1, 4, 5, 6, 7]);
        // The next view pass draws two of them, which frees the rest to go.
        pictures.begin_view();
        assert!(pictures.get(&hash(1)).is_some() && pictures.get(&hash(7)).is_some());
        add(&mut pictures, &cache, 8, 8);
        assert_eq!(kept(&pictures, 9), [1, 6, 7, 8]);
        assert!(!pictures.crowded);
    }

    #[test]
    fn counts_what_pictures_take_once_decoded() {
        let cache = cache();
        let one = decode(&cache, png(100, 32, 32).into());
        one.wait().unwrap();
        assert!(one.decoded_bytes() >= 32 * 32 * 4);
        // Room for three pictures of 32 by 32 pixels: a fourth pushes the first out.
        let mut pictures = Pictures::with_limits(usize::MAX, 3 * one.decoded_bytes());
        for n in 0..4 {
            pictures.begin_view();
            add(&mut pictures, &cache, n, 32);
        }
        assert_eq!(kept(&pictures, 4), [1, 2, 3]);
        assert!(!pictures.unsettled, "all had decoded");
        // Small ones take less, so more of them fit.
        let mut pictures = Pictures::with_limits(usize::MAX, 3 * one.decoded_bytes());
        for n in 0..20 {
            pictures.begin_view();
            add(&mut pictures, &cache, n, 8);
        }
        assert_eq!(pictures.kept.len(), 20);
    }

    #[test]
    fn never_keeps_more_than_twice_what_fits() {
        let cache = cache();
        let mut pictures = Pictures::with_limits(2, usize::MAX);
        // Five arrive at once, each larger than the last.
        for n in 0..4 {
            add(&mut pictures, &cache, n, 8 + n);
        }
        assert_eq!(kept(&pictures, 4), [0, 1, 2, 3], "twice what fits, since none could have been drawn yet");
        add(&mut pictures, &cache, 4, 12);
        // The largest went, and isn't asked for again: it would only go again.
        assert_eq!(kept(&pictures, 5), [0, 1, 2, 3]);
        assert!(pictures.get(&hash(4)).is_none());
        assert!(!pictures.ask(hash(4)));
        // The same goes for a screen that draws them all.
        pictures.begin_view();
        for n in 0..4 {
            assert!(pictures.get(&hash(n)).is_some());
        }
        add(&mut pictures, &cache, 5, 4);
        assert_eq!(kept(&pictures, 6), [0, 1, 2, 5]);
        pictures.settle();
        assert!(!pictures.ask(hash(3)) && !pictures.ask(hash(4)));
        // Once the screen draws fewer, the rest go, and what was let go can come back.
        pictures.begin_view();
        assert!(pictures.get(&hash(0)).is_some());
        pictures.settle();
        assert_eq!(pictures.kept.len(), 2);
        assert!(pictures.kept.contains_key(&hash(0)));
        assert!(pictures.ask(hash(3)) && pictures.ask(hash(4)));
    }

    #[test]
    fn asks_once_for_a_missing_picture() {
        let cache = cache();
        let mut pictures = Pictures::default();
        assert!(pictures.get(&hash(1)).is_none());
        assert!(pictures.ask(hash(1)), "asked the first time it's missed");
        pictures.begin_view();
        assert!(!pictures.ask(hash(1)), "and not again while waiting");
        add(&mut pictures, &cache, 1, 8);
        assert!(pictures.get(&hash(1)).is_some());
        // Let go later, it's asked for again.
        pictures.kept.clear();
        assert!(pictures.ask(hash(1)));
    }

    #[test]
    fn waits_for_only_so_many_pictures() {
        let pictures = Pictures::default();
        for n in 0..MAX_ASKED as u32 {
            assert!(pictures.ask(hash(n)));
        }
        // No room for another while the screen still wants all of those.
        assert!(!pictures.ask(hash(u32::MAX)));
        pictures.begin_view();
        for n in 0..MAX_ASKED as u32 {
            assert!(!pictures.ask(hash(n)));
        }
        assert!(!pictures.ask(hash(u32::MAX)));
        // Two view passes on, it wants only the first ten: the rest are forgotten.
        for _ in 0..2 {
            pictures.begin_view();
            for n in 0..10 {
                assert!(!pictures.ask(hash(n)));
            }
        }
        assert!(pictures.ask(hash(u32::MAX)));
        assert_eq!(pictures.asked.borrow().len(), 11);
        assert!(pictures.ask(hash(500)), "one of the forgotten, wanted again");
    }
}
