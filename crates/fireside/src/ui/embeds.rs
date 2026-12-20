//! Images linked in chat messages, shown under the message.
//!
//! Fetching a link shows its host your IP address, so images only load on their own when the
//! "Show images from links" privacy setting is on. Otherwise each one is a placeholder that loads
//! that image when clicked. The core does the fetching ([`Command::FetchLinkImage`]); this module
//! keeps track of each URL and draws it.

use std::collections::HashMap;
use std::sync::Arc;

use fireside_core::Command;
use fireside_core::link_images::{ImageLink, image_links};
use rune::{El, Icon, ImageLimits, SurfaceFit, Tx, col, el, icon, row, text};

use super::widgets;
use crate::state::State;
use crate::theme::{self, Palette};

/// Largest an embed is drawn, in logical pixels. Smaller images keep their size.
pub const MAX_W: f32 = 400.0;
pub const MAX_H: f32 = 300.0;
const RADIUS: f32 = 8.0;

/// Decode budget for linked images: big enough for any photo worth embedding, small enough that a
/// tiny file claiming huge dimensions (or thousands of animation frames) can't eat the machine.
const DECODE_LIMITS: ImageLimits =
    ImageLimits::new().with_max_side(8192).with_max_pixels(40_000_000).with_max_alloc(192 * 1024 * 1024);

static IMAGE: Icon = Icon {
    name: "fireside-image",
    view: 24.0,
    body: r#"<path fill="currentColor" d="M21 19V5c0-1.1-.9-2-2-2H5c-1.1 0-2 .9-2 2v14c0 1.1.9 2 2 2h14c1.1 0 2-.9 2-2zM8.5 13.5l2.5 3.01L14.5 12l4.5 6H5l3.5-4.5z"/>"#,
};

/// Where one linked image is.
pub enum LinkImage {
    Loading,
    /// Handed to Rune's image cache; it may still be decoding.
    Ready(rune::Image),
    Failed(String),
}

/// Every linked image asked for this run, by URL. A URL that isn't here hasn't been allowed.
#[derive(Default)]
pub struct Embeds {
    pub images: HashMap<String, LinkImage>,
}

impl State {
    /// Fetches one linked image (a click on its placeholder, or automatically when allowed).
    pub fn load_link_image(&mut self, url: &str) {
        if matches!(self.embeds.images.get(url), Some(LinkImage::Loading | LinkImage::Ready(_))) {
            return;
        }
        self.embeds.images.insert(url.to_owned(), LinkImage::Loading);
        self.command(Command::FetchLinkImage { url: url.to_owned() });
    }

    /// With "Show images from links" on, fetches every image linked in the messages loaded so far
    /// that hasn't been asked for yet. Runs when messages arrive and when the setting turns on.
    pub fn want_link_images(&mut self) {
        if !self.settings.show_link_images {
            return;
        }
        let mut wanted: Vec<String> = Vec::new();
        for message in self.servers.iter().flat_map(|s| s.messages.values()).flatten() {
            for link in image_links(&message.body) {
                if !self.embeds.images.contains_key(&link.url) && !wanted.contains(&link.url) {
                    wanted.push(link.url);
                }
            }
        }
        for url in wanted {
            self.load_link_image(&url);
        }
    }

    /// The core's answer to [`Command::FetchLinkImage`].
    pub fn link_image_ready(&mut self, url: String, result: Result<Arc<[u8]>, String>) {
        let entry = match (result, &self.image_cache) {
            (Ok(bytes), Some(cache)) => LinkImage::Ready(cache.load_with_limits(bytes, DECODE_LIMITS)),
            (Ok(_), None) => LinkImage::Failed("images aren't available yet".into()),
            (Err(e), _) => LinkImage::Failed(e),
        };
        self.embeds.images.insert(url, entry);
    }

    pub fn set_show_link_images(&mut self, on: bool) {
        self.settings.show_link_images = on;
        if let Some(path) = &self.settings_path
            && let Err(e) = self.settings.save(path)
        {
            tracing::error!("saving settings: {e:#}");
        }
        self.want_link_images();
    }
}

/// The embeds for a message's image links, or `None` if it has none.
pub fn under_message(s: &State, message: i64, body: &str, p: &Palette) -> Option<El> {
    let links = image_links(body);
    if links.is_empty() {
        return None;
    }
    let mut list = col().w_full().gap(6.0).pt(4.0);
    for (i, link) in links.iter().enumerate() {
        // In a row so each embed keeps its own width instead of stretching.
        list = list.child(row().w_full().child(embed(s, format!("msg-{message}/embed-{i}"), link, p)));
    }
    Some(list)
}

fn embed(s: &State, key: String, link: &ImageLink, p: &Palette) -> El {
    match s.embeds.images.get(&link.url) {
        None => placeholder(key, link, p),
        Some(LinkImage::Loading) => notice(key, link, format!("Loading image from {}…", link.host), p),
        Some(LinkImage::Failed(reason)) => failed(key, link, reason, p),
        Some(LinkImage::Ready(image)) => {
            if let Some(e) = image.error() {
                return failed(key, link, &format!("couldn't decode it ({e})"), p);
            }
            match image.size() {
                Some([w, h]) => picture(key, link, image, w, h, p),
                None => notice(key, link, format!("Loading image from {}…", link.host), p),
            }
        }
    }
}

/// Fits `w`×`h` inside the embed box, keeping its aspect ratio and never enlarging it.
pub fn fit(w: u32, h: u32) -> (f32, f32) {
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    let scale = (MAX_W / w).min(MAX_H / h).min(1.0);
    ((w * scale).max(1.0).round(), (h * scale).max(1.0).round())
}

fn open(url: &str) -> impl Fn(&mut State, &mut Tx) + 'static {
    let url = url.to_owned();
    move |_: &mut State, tx: &mut Tx| widgets::open_url(tx, &url)
}

fn picture(key: String, link: &ImageLink, image: &rune::Image, w: u32, h: u32, p: &Palette) -> El {
    let (dw, dh) = fit(w, h);
    let mut help = format!("Open {} in your browser", link.url);
    if image.is_animated() {
        help.push_str(" · animated");
    }
    el().key(key)
        .role("link")
        .label(format!("Image from {}", link.host))
        .help(help)
        .size(dw, dh)
        .radius(RADIUS)
        .fill(p.surface)
        .pixels_fit(image.pixels(), SurfaceFit::Fill)
        .clip_rounded(RADIUS)
        .on_press(open(&link.url))
}

/// A compact bar for an image that isn't shown.
fn bar(key: String, glyph_color: rune::Color, p: &Palette) -> El {
    row()
        .key(key)
        .max_w(MAX_W)
        .h(38.0)
        .px(12.0)
        .gap(10.0)
        .center_y()
        .radius(RADIUS)
        .fill(p.surface)
        .child(icon(&IMAGE, 18.0).color(glyph_color))
}

/// Not loaded because "Show images from links" is off. Clicking loads this one image.
fn placeholder(key: String, link: &ImageLink, p: &Palette) -> El {
    let url = link.url.clone();
    bar(key, p.muted, p)
        .role("button")
        .label(format!("Load image from {}", link.host))
        .help(format!("{}\nLoading it shows {} your IP address.", link.url, link.host))
        .hover_fill(p.raised)
        .child(text(format!("Image from {}", link.host)).font(theme::LABEL).color(p.text).shrink().truncate_fade())
        .child(text("— click to load").font(theme::LABEL).color(p.faint).single_line())
        .on_press(move |s: &mut State| s.load_link_image(&url))
}

fn notice(key: String, link: &ImageLink, message: String, p: &Palette) -> El {
    bar(key, p.faint, p)
        .help(link.url.clone())
        .child(text(message).font(theme::LABEL).color(p.faint).shrink().truncate_fade())
}

/// Couldn't fetch or decode. Clicking opens the link in the browser instead.
fn failed(key: String, link: &ImageLink, reason: &str, p: &Palette) -> El {
    bar(key, p.danger, p)
        .role("link")
        .label(format!("Open {} in your browser", link.url))
        .help(format!("Couldn't load it: {reason}\n{}\nClick to open it in your browser", link.url))
        .hover_fill(p.raised)
        .child(
            text(format!("Couldn't load image from {}", link.host))
                .font(theme::LABEL)
                .color(p.muted)
                .shrink()
                .truncate_fade(),
        )
        .child(text("— open link").font(theme::LABEL).color(p.faint).single_line())
        .on_press(open(&link.url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_inside_the_box_keeping_aspect() {
        assert_eq!(fit(1600, 900), (400.0, 225.0));
        assert_eq!(fit(600, 1200), (150.0, 300.0));
        assert_eq!(fit(120, 80), (120.0, 80.0), "small images aren't enlarged");
        assert_eq!(fit(0, 0), (1.0, 1.0));
    }

    /// A 1×1, two-frame looping GIF, built by hand.
    fn two_frame_gif() -> Vec<u8> {
        let mut gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff".to_vec();
        gif.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x00\x00\x00");
        for data in [[0x44u8, 0x01], [0x4c, 0x01]] {
            gif.extend_from_slice(b"\x21\xf9\x04\x00\x0a\x00\x00\x00");
            gif.extend_from_slice(b"\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02");
            gif.extend_from_slice(&data);
            gif.push(0);
        }
        gif.push(0x3b);
        gif
    }

    #[test]
    fn animated_gifs_animate() {
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let image = cache.load_with_limits(two_frame_gif(), DECODE_LIMITS);
        assert_eq!(image.wait(), Ok([1, 1]));
        assert!(image.is_animated());
        assert_eq!(image.frame_count(), 2);
    }
}
