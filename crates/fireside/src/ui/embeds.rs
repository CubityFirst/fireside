//! Images linked in chat messages, shown under the message.
//!
//! Fetching a link shows its host your IP address, so images only load on their own when the
//! "Show images from links" privacy setting is on. Otherwise each one is a placeholder that loads
//! that image when clicked. The core does the fetching ([`Command::FetchLinkImage`]); this module
//! keeps track of each URL and draws it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use fireside_core::link_images::{ImageLink, image_links};
use fireside_core::{Command, ServerEvent};
use fireside_proto::ServerMsg;
use rune::{El, Icon, ImageCache, ImageLimits, SurfaceFit, Tx, col, el, icon, row, text};

use super::widgets;
use crate::state::State;
use crate::theme::{self, Palette};

/// Largest an embed is drawn, in logical pixels. Smaller images keep their size.
pub const MAX_W: f32 = 400.0;
pub const MAX_H: f32 = 300.0;
const RADIUS: f32 = 8.0;

/// How large a linked image's file may say it is: big enough for any photo worth embedding, small
/// enough that a tiny file claiming huge dimensions can't eat the machine while it decodes. What
/// stays decoded is far smaller (see [`decode`]), and an animation with more frames than fit in
/// two megabytes keeps two of them decoded and decodes the rest as it plays.
pub(crate) const DECODE_LIMITS: ImageLimits = ImageLimits::new()
    .with_max_side(8192)
    .with_max_pixels(40_000_000)
    .with_max_alloc(192 * 1024 * 1024)
    .with_stream_animations_over(2 * 1024 * 1024);

/// Pixels to the point a linked image is decoded at, for sharp screens.
pub(crate) const DECODE_SCALE: f32 = 2.0;

/// Decodes a linked image no larger than it's drawn: scaled down to fit the embed box, so a
/// forty-megapixel photo costs what a small one does for as long as its message is loaded.
pub(crate) fn decode(cache: &ImageCache, bytes: impl Into<Arc<[u8]>>) -> rune::Image {
    cache.load_resized_with_limits(bytes, [MAX_W, MAX_H], DECODE_SCALE, SurfaceFit::Fit, DECODE_LIMITS)
}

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

/// Linked images asked for, by URL. A URL that isn't here hasn't been allowed.
#[derive(Default)]
pub struct Embeds {
    pub images: HashMap<String, LinkImage>,
    /// URLs loaded by a click, which stay shown when automatic loading is turned off.
    clicked: HashSet<String>,
}

impl State {
    /// Loads one linked image because the user clicked its placeholder.
    pub fn load_link_image(&mut self, url: &str) {
        self.embeds.clicked.insert(url.to_owned());
        self.request_link_image(url);
    }

    fn request_link_image(&mut self, url: &str) {
        if matches!(self.embeds.images.get(url), Some(LinkImage::Loading | LinkImage::Ready(_))) {
            return;
        }
        self.embeds.images.insert(url.to_owned(), LinkImage::Loading);
        self.command(Command::FetchLinkImage { url: url.to_owned() });
    }

    /// After a server event that [`scan_for`] picked out.
    pub fn scan_link_images(&mut self, server: usize, scan: Scan) {
        match scan {
            Scan::Nothing => {}
            Scan::Message { channel, id } => {
                // Only if it was kept, and as it was kept: messages for channels without loaded
                // history are dropped, as is one that's already there. It isn't always the last.
                let kept = self
                    .servers
                    .get(server)
                    .and_then(|s| s.messages.get(&channel))
                    .and_then(|list| list.binary_search_by_key(&id, |m| m.id).ok().map(|at| &list[at]));
                if let Some(message) = kept.filter(|_| self.settings.show_link_images) {
                    for link in image_links(&message.body) {
                        if !self.embeds.images.contains_key(&link.url) {
                            self.request_link_image(&link.url);
                        }
                    }
                }
            }
            Scan::All => self.want_link_images(),
        }
    }

    /// Goes over every loaded message: forgets images no message links to any more, and with
    /// "Show images from links" on, fetches the ones not asked for yet.
    pub fn want_link_images(&mut self) {
        if !self.settings.show_link_images && self.embeds.images.is_empty() {
            return;
        }
        let linked: HashSet<String> = self
            .servers
            .iter()
            .flat_map(|s| s.messages.values())
            .flatten()
            .flat_map(|m| image_links(&m.body))
            .map(|l| l.url)
            .collect();
        self.forget_link_images(|url| linked.contains(url));
        self.embeds.clicked.retain(|url| linked.contains(url));
        if !self.settings.show_link_images {
            return;
        }
        let wanted: Vec<String> = linked.into_iter().filter(|u| !self.embeds.images.contains_key(u)).collect();
        for url in wanted {
            self.request_link_image(&url);
        }
    }

    /// The core's answer to [`Command::FetchLinkImage`].
    pub fn link_image_ready(&mut self, url: String, result: Result<Arc<[u8]>, String>) {
        self.gif_preview_ready(&url, &result);
        // Not waiting for it any more (automatic loading was turned off, or its message is gone).
        if !matches!(self.embeds.images.get(&url), Some(LinkImage::Loading)) {
            return;
        }
        let entry = match (result, &self.image_cache) {
            (Ok(bytes), Some(cache)) => LinkImage::Ready(decode(cache, bytes)),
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
        if !on {
            // Back to placeholders, except for images loaded by a click.
            let clicked = std::mem::take(&mut self.embeds.clicked);
            self.forget_link_images(|url| clicked.contains(url));
            self.embeds.clicked = clicked;
        }
        self.want_link_images();
    }

    /// Forgets every linked image `keep` rejects, cancelling fetches for them that haven't
    /// started, so nothing goes out for an image that won't be shown.
    fn forget_link_images(&mut self, keep: impl Fn(&str) -> bool) {
        let mut queued = Vec::new();
        self.embeds.images.retain(|url, image| {
            let kept = keep(url);
            if !kept && matches!(image, LinkImage::Loading) {
                queued.push(url.clone());
            }
            kept
        });
        if !queued.is_empty() {
            self.command(Command::CancelLinkImages { urls: queued });
        }
    }
}

/// What a server event means for linked images.
pub enum Scan {
    Nothing,
    /// One new message: look at just that one.
    Message {
        channel: fireside_proto::ChannelId,
        id: i64,
    },
    /// Messages were replaced, edited or removed: go over all of them.
    All,
}

/// Decided before the event is applied, since applying it moves it.
pub fn scan_for(event: &ServerEvent) -> Scan {
    match event {
        ServerEvent::Message(ServerMsg::Text(m)) => Scan::Message { channel: m.channel, id: m.id },
        // An edit can add links and drop others.
        ServerEvent::Message(
            ServerMsg::History { .. }
            | ServerMsg::HistoryBefore { .. }
            | ServerMsg::HistoryAround { .. }
            | ServerMsg::ChannelsUpdated(_)
            | ServerMsg::MessageEdited(_),
        )
        | ServerEvent::Connected { .. } => Scan::All,
        _ => Scan::Nothing,
    }
}

/// Whether a message is nothing but one image link whose image is showing (a sent GIF, say),
/// so the link text can give way to the picture.
pub fn image_only(s: &State, body: &str) -> bool {
    let body = body.trim();
    let links = image_links(body);
    let [link] = links.as_slice() else { return false };
    link.url == body
        && matches!(s.embeds.images.get(&link.url), Some(LinkImage::Ready(image)) if image.error().is_none() && image.size().is_some())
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
            // The size its file gives, not the smaller one it was decoded at.
            match image.intrinsic_size() {
                Some([w, h]) => picture(key, link, image, w.round() as u32, h.round() as u32, p),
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
    fn turning_it_off_keeps_only_clicked_images() {
        use fireside_core::IdentitySummary;
        use fireside_core::store::{Bookmark, Settings};

        let me = IdentitySummary {
            uid: "u".into(),
            nickname: "me".into(),
            security_level: 0,
            avatar: None,
            profile: Default::default(),
        };
        let mut s = State::new(me, Vec::new(), Settings::default(), None, None, None);
        let bookmark = Bookmark { id: 1, name: "s".into(), address: "a".into(), fingerprint: None };
        s.servers.push(crate::state::Server::new(bookmark));
        let message = |id, body: &str| fireside_proto::TextMessage {
            id,
            channel: 1,
            author_uid: "x".into(),
            author_nickname: "x".into(),
            body: body.into(),
            sent_at: 0,
            pings: Vec::new(),
            mass: None,
            role_pings: Vec::new(),
            reply: None,
            edited_at: None,
            pinned: None,
            reactions: Vec::new(),
            attachments: Vec::new(),
        };
        s.servers[0]
            .messages
            .insert(1, vec![message(1, "https://a.test/auto.png"), message(2, "https://a.test/click.png")]);

        // Off: nothing loads by itself; a click loads that one.
        s.want_link_images();
        assert!(s.embeds.images.is_empty());
        s.load_link_image("https://a.test/click.png");
        // On: the rest load.
        s.set_show_link_images(true);
        assert!(matches!(s.embeds.images.get("https://a.test/auto.png"), Some(LinkImage::Loading)));
        // Off again: back to a placeholder, and a late answer for it is ignored.
        s.set_show_link_images(false);
        s.link_image_ready("https://a.test/auto.png".into(), Err("late".into()));
        assert!(!s.embeds.images.contains_key("https://a.test/auto.png"));
        assert!(s.embeds.images.contains_key("https://a.test/click.png"));
        // A message that's gone takes its image with it.
        s.servers[0].messages.clear();
        s.want_link_images();
        assert!(s.embeds.images.is_empty());

        // With it on, a new message loads its images, but not one the app drops (its channel's
        // history isn't loaded).
        s.set_show_link_images(true);
        s.servers[0].messages.insert(1, Vec::new());
        s.servers[0].session = Some(1);
        let text = |m| fireside_core::Event::Server { server: 1, event: ServerEvent::Message(ServerMsg::Text(m)) };
        s.apply(text(message(3, "https://a.test/new.png")));
        assert!(s.embeds.images.contains_key("https://a.test/new.png"));
        s.apply(text(fireside_proto::TextMessage { channel: 2, ..message(4, "https://a.test/elsewhere.png") }));
        assert!(!s.embeds.images.contains_key("https://a.test/elsewhere.png"));

        // One that arrives after a newer one loads its images too. One that's already there is
        // dropped, along with whatever else it says now.
        s.apply(text(message(6, "https://a.test/newer.png")));
        s.apply(text(message(5, "https://a.test/late.png")));
        assert_eq!(s.servers[0].messages[&1].iter().map(|m| m.id).collect::<Vec<_>>(), [3, 5, 6]);
        assert!(s.embeds.images.contains_key("https://a.test/late.png"));
        for id in [5, 6] {
            s.apply(text(message(id, "https://a.test/again.png")));
        }
        assert!(!s.embeds.images.contains_key("https://a.test/again.png"));
        // Off, a late one doesn't load either.
        s.settings.show_link_images = false;
        s.apply(text(message(4, "https://a.test/off.png")));
        assert!(!s.embeds.images.contains_key("https://a.test/off.png"));
        s.settings.show_link_images = true;

        // So do the messages around one you jump to.
        let far = ServerMsg::HistoryAround {
            channel: 1,
            message: 1,
            messages: vec![message(1, "https://a.test/far.png")],
            start: true,
            end: false,
        };
        let far = fireside_core::Event::Server { server: 1, event: ServerEvent::Message(far) };
        s.selected = Some(0);
        s.servers[0].text_channel = Some(1);
        s.servers[0].protocol = fireside_proto::PROTOCOL_VERSION;
        s.servers[0].channels = {
            let mut demo = crate::offline_state();
            crate::demo(&mut demo);
            demo.servers.remove(0).channels
        };
        s.jump_to(1, 1, &mut Tx::default());
        s.apply(far);
        assert!(s.embeds.images.contains_key("https://a.test/far.png"));
    }

    #[test]
    fn animated_gifs_animate() {
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let image = decode(&cache, two_frame_gif());
        assert_eq!(image.wait(), Ok([1, 1]));
        assert!(image.is_animated());
        assert_eq!(image.frame_count(), 2);
    }

    #[test]
    fn large_images_are_decoded_at_the_size_they_show() {
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let png = rune::encode_png_rgba8(3000, 1000, &[40, 80, 120, 255].repeat(3000 * 1000)).unwrap();
        let image = decode(&cache, png);
        // Twice the 400 by 300 box, for sharp screens, and no more.
        assert_eq!(image.wait(), Ok([800, 267]));
        assert!(image.decoded_bytes() < 1024 * 1024, "{} bytes", image.decoded_bytes());
        // It's still laid out by the size its file gives.
        assert_eq!(image.intrinsic_size(), Some([3000.0, 1000.0]));
        // Small ones are left as they are.
        let png = rune::encode_png_rgba8(120, 80, &[40, 80, 120, 255].repeat(120 * 80)).unwrap();
        let image = decode(&cache, png);
        assert_eq!(image.wait(), Ok([120, 80]));
        assert_eq!(image.intrinsic_size(), Some([120.0, 80.0]));
    }
}
