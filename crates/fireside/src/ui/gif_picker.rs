//! The composer's GIF picker, on servers that offer GIF search (KLIPY).
//!
//! The server only hands over its KLIPY key; this client searches KLIPY and loads the previews
//! itself, which shows KLIPY your IP address and what you type. So the picker only searches
//! when "Show images from links" is on, or after you allow it for this session from the picker.
//! Sending a GIF sends its URL as an ordinary message, and everyone sees it through the usual
//! linked-image embed (or a link, for people with linked images off).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use fireside_core::Command;
use fireside_core::gifs::{Gif, GifPage, Request};
use fireside_proto::gifs::GifSearch;
use fireside_proto::{ChannelId, ClientMsg, ServerMsg};
use rune::{Align, El, ImageCache, ScrollSpec, Side, SurfaceFit, TextEdit, TextStyle, Tx, col, el, row, spacer, text};

use super::{embeds, widgets};
use crate::state::{State, Status, UserTab};
use crate::theme::{self, Palette};

/// Key of the GIF button, which the picker sits above.
pub const BUTTON: &str = "chat/gif";
const SEARCH: &str = "gif-picker/search";
/// KLIPY requires this as the search box's placeholder.
pub const PLACEHOLDER: &str = "Search KLIPY";
const WIDTH: f32 = 420.0;
const HEIGHT: f32 = 480.0;
const PAD: f32 = 8.0;
const GAP: f32 = 6.0;
const COLUMN: f32 = (WIDTH - 2.0 * PAD - GAP) / 2.0;
/// Tallest a preview is drawn; they're decoded no larger than this (at two pixels to the point).
const MAX_TILE: f32 = 320.0;

/// Decodes a preview or its placeholder no larger than its tile. Previews are small, but 24
/// animations at once add up, so big ones keep two frames decoded (see
/// [`embeds::DECODE_LIMITS`]).
fn decode(cache: &ImageCache, bytes: impl Into<Arc<[u8]>>) -> rune::Image {
    cache.load_scaled_with_limits(bytes, MAX_TILE, 2.0, embeds::DECODE_LIMITS)
}

/// GIF search state: what each server offers and the open picker.
#[derive(Default)]
pub struct GifUi {
    /// Servers that offered GIF search on this connection, by bookmark id.
    pub offers: HashMap<u64, GifSearch>,
    pub picker: Option<GifPicker>,
    /// "Search GIFs this session" was pressed while "Show images from links" is off.
    pub allowed_this_session: bool,
    /// Preview images by URL, while the picker is open.
    pub previews: HashMap<String, Preview>,
    /// Blurred stills that came with the results, by slug.
    pub placeholders: HashMap<String, rune::Image>,
    next_seq: u64,
}

pub struct GifPicker {
    /// Bookmark id of the server it was opened for, and the channel a GIF goes to. It closes once
    /// the message box writes elsewhere.
    pub server: u64,
    pub channel: ChannelId,
    pub search: TextEdit,
    /// The (trimmed) text of the newest request, so typing asks again only when it changes.
    pub asked: Option<String>,
    pub seq: u64,
    pub results: Results,
}

pub enum Results {
    /// Nothing asked yet (searching isn't allowed).
    Idle,
    /// The first page for `asked` is on its way. Earlier results stay up meanwhile.
    Loading {
        previous: Option<Shown>,
    },
    Shown(Shown),
    Failed(String),
}

/// Results on screen.
pub struct Shown {
    /// The search they're for; empty for trending.
    pub query: String,
    pub gifs: Vec<Gif>,
    pub page: u32,
    pub has_next: bool,
    /// The next page has been asked for.
    pub loading_more: bool,
}

pub enum Preview {
    Loading,
    Ready(rune::Image),
    Failed,
}

impl State {
    /// What the current server offers for GIF search, if anything.
    pub fn gif_offer(&self) -> Option<&GifSearch> {
        let server = self.current()?;
        (server.status == Status::Online).then(|| self.gifs.offers.get(&server.bookmark.id)).flatten()
    }

    /// Whether the picker may contact KLIPY.
    pub fn gifs_allowed(&self) -> bool {
        self.settings.show_link_images || self.gifs.allowed_this_session
    }

    /// Before a server event is applied: notes GIF offers, and forgets them when the
    /// connection goes (the server sends one again after the next welcome).
    pub fn note_gif_offer(&mut self, server: u64, event: &fireside_core::ServerEvent) {
        use fireside_core::ServerEvent;
        match event {
            ServerEvent::Message(ServerMsg::GifSearch(offer)) if offer.app_key.is_valid() => {
                self.gifs.offers.insert(server, offer.clone());
            }
            ServerEvent::Connecting
            | ServerEvent::Connected { .. }
            | ServerEvent::Disconnected { .. }
            | ServerEvent::Rejected(_) => {
                self.gifs.offers.remove(&server);
                if self.gifs.picker.as_ref().is_some_and(|p| p.server == server) {
                    self.forget_gif_picker();
                }
            }
            _ => {}
        }
    }

    pub fn toggle_gif_picker(&mut self, tx: &mut Tx) {
        let Some((server, channel)) = self.writing_in() else { return };
        if self.gifs.picker.is_some() {
            return self.close_gif_picker(tx);
        }
        if self.gif_offer().is_none() {
            return;
        }
        self.chat.picker = None;
        self.gifs.picker =
            Some(GifPicker { server, channel, search: TextEdit::new(""), asked: None, seq: 0, results: Results::Idle });
        tx.focus_when_shown(SEARCH, false);
        self.gif_poll();
    }

    pub fn close_gif_picker(&mut self, tx: &mut Tx) {
        self.forget_gif_picker();
        tx.focus(super::emoji_picker::COMPOSER, false);
    }

    pub(crate) fn forget_gif_picker(&mut self) {
        self.gifs.picker = None;
        self.gifs.placeholders.clear();
        let loading: Vec<String> =
            self.gifs.previews.drain().filter_map(|(url, p)| matches!(p, Preview::Loading).then_some(url)).collect();
        if !loading.is_empty() {
            self.command(Command::CancelLinkImages { urls: loading });
        }
    }

    /// "Search GIFs this session", from the picker.
    pub fn allow_gifs_this_session(&mut self) {
        self.gifs.allowed_this_session = true;
        self.gif_poll();
    }

    /// Runs after input: asks for results when the search text changed. The core waits for
    /// typing to pause before it actually searches, and drops superseded searches.
    pub fn gif_poll(&mut self) -> bool {
        if !self.gifs_allowed() {
            return false;
        }
        let Some(picker) = &self.gifs.picker else { return false };
        let query = picker.search.text.trim().to_owned();
        if picker.asked.as_deref() == Some(query.as_str()) {
            return false;
        }
        self.request_gifs(query, 1);
        true
    }

    /// Asks for the next page of what's shown.
    pub fn load_more_gifs(&mut self) {
        let Some(picker) = &mut self.gifs.picker else { return };
        let Results::Shown(shown) = &mut picker.results else { return };
        if !shown.has_next || shown.loading_more {
            return;
        }
        shown.loading_more = true;
        let (query, page) = (shown.query.clone(), shown.page + 1);
        self.request_gifs(query, page);
    }

    /// Asks again after a failure.
    pub fn retry_gifs(&mut self) {
        if let Some(picker) = &mut self.gifs.picker {
            picker.asked = None;
        }
        self.gif_poll();
    }

    fn request_gifs(&mut self, query: String, page: u32) {
        let Some(picker) = &self.gifs.picker else { return };
        let Some(search) = self.gifs.offers.get(&picker.server).cloned() else { return };
        self.gifs.next_seq += 1;
        let seq = self.gifs.next_seq;
        let server = picker.server;
        let picker = self.gifs.picker.as_mut().expect("checked above");
        picker.seq = seq;
        if page <= 1 {
            picker.asked = Some(query.clone());
            let previous = match std::mem::replace(&mut picker.results, Results::Idle) {
                Results::Shown(shown) => Some(shown),
                Results::Loading { previous } => previous,
                _ => None,
            };
            picker.results = Results::Loading { previous };
        }
        self.command(Command::SearchGifs(Request { server, search, query, page, seq }));
    }

    /// The core's answer to [`Command::SearchGifs`].
    pub fn gifs_ready(&mut self, seq: u64, result: Result<GifPage, String>) {
        let Some(picker) = &mut self.gifs.picker else { return };
        if picker.seq != seq {
            return;
        }
        let query = picker.asked.clone().unwrap_or_default();
        let next = match (result, std::mem::replace(&mut picker.results, Results::Idle)) {
            // A further page: add it to what's shown.
            (Ok(page), Results::Shown(mut shown)) if shown.loading_more => {
                shown.gifs.extend(page.gifs);
                shown.page = page.page;
                shown.has_next = page.has_next;
                shown.loading_more = false;
                Results::Shown(shown)
            }
            (Ok(page), _) => Results::Shown(Shown {
                query,
                gifs: page.gifs,
                page: page.page,
                has_next: page.has_next,
                loading_more: false,
            }),
            (Err(e), Results::Shown(mut shown)) if shown.loading_more => {
                // Keep what's there; the button offers the page again.
                shown.loading_more = false;
                tracing::debug!("next page of GIFs failed: {e}");
                Results::Shown(shown)
            }
            (Err(e), _) => Results::Failed(e),
        };
        picker.results = next;
        self.want_gif_previews();
    }

    /// Fetches previews for the GIFs shown and forgets the rest.
    fn want_gif_previews(&mut self) {
        let Some(GifPicker { results: Results::Shown(shown), .. }) = &self.gifs.picker else { return };
        let wanted: HashSet<String> = shown.gifs.iter().map(|g| g.preview.url.clone()).collect();
        let placeholders: Vec<(String, Arc<[u8]>)> = shown
            .gifs
            .iter()
            .filter(|g| !self.gifs.placeholders.contains_key(&g.slug))
            .filter_map(|g| Some((g.slug.clone(), g.placeholder.clone()?)))
            .collect();
        let slugs: HashSet<&str> = shown.gifs.iter().map(|g| g.slug.as_str()).collect();
        self.gifs.placeholders.retain(|slug, _| slugs.contains(slug.as_str()));
        if let Some(cache) = &self.image_cache {
            for (slug, bytes) in placeholders {
                self.gifs.placeholders.insert(slug, decode(cache, bytes));
            }
        }
        let mut stale = Vec::new();
        self.gifs.previews.retain(|url, p| {
            let keep = wanted.contains(url);
            if !keep && matches!(p, Preview::Loading) {
                stale.push(url.clone());
            }
            keep
        });
        if !stale.is_empty() {
            self.command(Command::CancelLinkImages { urls: stale });
        }
        for url in wanted {
            if !self.gifs.previews.contains_key(&url) {
                self.gifs.previews.insert(url.clone(), Preview::Loading);
                self.command(Command::FetchLinkImage { url });
            }
        }
    }

    /// A linked image arrived; takes it if it's a preview the picker asked for.
    pub fn gif_preview_ready(&mut self, url: &str, result: &Result<Arc<[u8]>, String>) {
        let Some(Preview::Loading) = self.gifs.previews.get(url) else { return };
        let preview = match (result, &self.image_cache) {
            (Ok(bytes), Some(cache)) => Preview::Ready(decode(cache, bytes.clone())),
            _ => Preview::Failed,
        };
        self.gifs.previews.insert(url.to_owned(), preview);
    }

    /// Sends the `index`th GIF shown to the channel the picker was opened in and closes it. Not if
    /// that isn't the one on screen any more, or you may no longer write there.
    pub fn send_gif(&mut self, index: usize, tx: &mut Tx) {
        let Some(GifPicker { server, channel, results: Results::Shown(shown), .. }) = &self.gifs.picker else {
            return;
        };
        let Some(gif) = shown.gifs.get(index).cloned() else { return };
        let (server, channel, query) = (*server, *channel, shown.query.clone());
        if !self.writes_to(server, channel) || self.current().is_none_or(|s| s.status != Status::Online) {
            return;
        }
        // Slow mode: nothing goes out until the countdown ends, and the picker stays open.
        if self.slow_mode_wait(crate::slow_mode::now_ms()).is_some() {
            return;
        }
        self.slow_mode_sent(&gif.full.url);
        // A GIF sent while replying is the reply.
        let (reply_to, answered) = self.take_reply();
        let msg = ClientMsg::SendText {
            channel,
            body: gif.full.url.clone(),
            pings: answered.into_iter().collect(),
            role_pings: Vec::new(),
            reply_to,
            attachments: Vec::new(),
        };
        self.command(Command::Send { server, msg });
        // Sent from further back: go to where it lands.
        self.show_latest();
        // Like a typed message, it ends the indicator others see.
        self.typing_sent = None;
        if let Some(search) = self.gifs.offers.get(&server).cloned() {
            self.command(Command::GifSent { search, slug: gif.slug, query });
        }
        self.close_gif_picker(tx);
    }
}

/// The GIF button, on servers that offer GIF search.
pub fn button(s: &State, enabled: bool, p: &Palette) -> Option<El> {
    s.gif_offer()?;
    let open = s.gifs.picker.as_ref().is_some_and(|p| s.writes_to(p.server, p.channel));
    let badge =
        el().px(5.0).py(1.0).radius(4.0).border(1.5, if open { p.text } else { p.muted }).child(
            text("GIF").font(TextStyle::new(11.0, 800.0)).color(if open { p.text } else { p.muted }).single_line(),
        );
    let b = el()
        .key(BUTTON)
        .role("button")
        .label("GIFs")
        .help("GIFs")
        .size(38.0, 34.0)
        .center()
        .radius(8.0)
        .fill(if open { p.selected } else { rune::Color::TRANSPARENT })
        .hover_fill(p.hover)
        .layer_opacity(if enabled { 1.0 } else { 0.4 })
        .child(badge);
    Some(if enabled { b.on_press(|s: &mut State, tx: &mut Tx| s.toggle_gif_picker(tx)) } else { b })
}

/// The open picker, and a transparent layer behind it that closes it on an outside press.
pub fn picker(s: &State, p: &Palette, max_h: f32) -> Vec<El> {
    let Some(picker) = &s.gifs.picker else { return Vec::new() };
    if !s.writes_to(picker.server, picker.channel) {
        return Vec::new();
    }
    let allowed = s.gifs_allowed();

    let search = widgets::input(&picker.search, SEARCH, "Search GIFs", PLACEHOLDER, p)
        .single_line()
        .disabled(!allowed)
        .on_edit(|s: &mut State| &mut s.gifs.picker.as_mut().expect("picker open").search)
        .on_submit(|s: &mut State, tx: &mut Tx| {
            // Return sends the first result, like the emoji picker.
            if matches!(&s.gifs.picker, Some(GifPicker { results: Results::Shown(sh), .. }) if !sh.gifs.is_empty()) {
                s.send_gif(0, tx);
            }
        });

    let body = if allowed { results(s, picker, p) } else { privacy_notice(p) };
    let footer = row()
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(6.0)
        .center_y()
        .child(spacer())
        .child(text("Powered by KLIPY").font(TextStyle::new(11.0, 600.0)).color(p.faint).single_line());

    let panel = col()
        .key("gif-picker")
        .w(WIDTH)
        .h(HEIGHT.min(max_h))
        .radius(12.0)
        .fill(p.sidebar)
        .border(1.0, p.separator)
        .clip_rounded(12.0)
        .on_escape(|s: &mut State, tx: &mut Tx| s.close_gif_picker(tx))
        .child(el().w_full().padding(PAD).child(search))
        .child(el().w_full().h(1.0).fill(p.separator))
        .child(body)
        .child(el().w_full().h(1.0).fill(p.separator))
        .child(footer)
        .anchored(BUTTON, Side::Top, Align::End, 8.0);
    let scrim = el()
        .key("gif-picker/scrim")
        .size(8000.0, 8000.0)
        .anchored_backdrop(BUTTON)
        .on_press(|s: &mut State, tx: &mut Tx| s.close_gif_picker(tx));
    vec![scrim, panel]
}

/// Shown instead of results while "Show images from links" is off.
fn privacy_notice(p: &Palette) -> El {
    col()
        .key("gif-picker/privacy")
        .w_full()
        .grow(1.0)
        .shrink()
        .padding(24.0)
        .gap(12.0)
        .center()
        .child(text("GIFs come from KLIPY").font(theme::TITLE).color(p.text).single_line())
        .child(
            text(
                "Searching sends what you type to KLIPY, and loading the GIFs shows KLIPY your IP address. \
                 \"Show images from links\" is off in your Privacy settings, so nothing has been sent yet.",
            )
            .font(theme::LABEL)
            .color(p.muted)
            .w_full()
            .wrap()
            .align(Align::Center),
        )
        .child(
            row()
                .gap(8.0)
                .pt(4.0)
                .child(
                    widgets::button("gif-picker/allow", "Search GIFs this session", widgets::Kind::Primary, p)
                        .on_press(|s: &mut State| s.allow_gifs_this_session()),
                )
                .child(
                    widgets::button("gif-picker/privacy-settings", "Privacy settings", widgets::Kind::Secondary, p)
                        .on_press(|s: &mut State, tx: &mut Tx| {
                            s.close_gif_picker(tx);
                            s.open_user_settings(UserTab::Privacy);
                        }),
                ),
        )
}

fn message(key: &str, line: String, p: &Palette) -> El {
    col()
        .key(key.to_owned())
        .w_full()
        .grow(1.0)
        .shrink()
        .padding(24.0)
        .gap(12.0)
        .center()
        .child(text(line).font(theme::BODY).color(p.muted).w_full().wrap().align(Align::Center))
}

fn results(s: &State, picker: &GifPicker, p: &Palette) -> El {
    let shown = match &picker.results {
        Results::Idle => return message("gif-picker/idle", String::new(), p),
        Results::Loading { previous: None } => return message("gif-picker/loading", "Loading GIFs…".into(), p),
        Results::Failed(reason) => {
            return message("gif-picker/error", format!("Couldn't load GIFs: {reason}"), p).child(
                widgets::button("gif-picker/retry", "Try again", widgets::Kind::Secondary, p)
                    .on_press(|s: &mut State| s.retry_gifs()),
            );
        }
        Results::Loading { previous: Some(shown) } | Results::Shown(shown) => shown,
    };
    let loading = matches!(picker.results, Results::Loading { .. });
    if shown.gifs.is_empty() && !loading {
        return message("gif-picker/empty", format!("No GIFs match \u{201c}{}\u{201d}.", shown.query), p);
    }
    let title = if shown.query.is_empty() {
        "TRENDING GIFS".to_owned()
    } else {
        format!("GIFS FOR \u{201c}{}\u{201d}", shown.query.to_uppercase())
    };

    // Two columns, each GIF going into the shorter one, so they keep their shapes.
    let mut columns = [col().w(COLUMN).gap(GAP), col().w(COLUMN).gap(GAP)];
    let mut heights = [0.0f32; 2];
    for (i, gif) in shown.gifs.iter().enumerate() {
        let (w, h) = (gif.preview.width.max(1) as f32, gif.preview.height.max(1) as f32);
        let tile_h = (COLUMN * h / w).clamp(60.0, MAX_TILE).round();
        let c = if heights[1] < heights[0] { 1 } else { 0 };
        heights[c] += tile_h + GAP;
        let column = std::mem::replace(&mut columns[c], col());
        columns[c] = column.child(tile(s, i, gif, tile_h, p));
    }
    let [left, right] = columns;
    let mut list = col()
        .w_full()
        .px(PAD)
        .pb(PAD)
        .gap(GAP)
        .layer_opacity(if loading { 0.5 } else { 1.0 })
        .child(text(title).font(theme::SECTION).color(p.faint).px(4.0).pt(8.0).pb(2.0).single_line().truncate_fade())
        .child(row().w_full().gap(GAP).child(left).child(right));
    if shown.has_next {
        let more = if shown.loading_more {
            el().w_full().h(34.0).center().child(text("Loading…").font(theme::LABEL).color(p.faint))
        } else {
            row()
                .w_full()
                .child(spacer())
                .child(
                    widgets::button("gif-picker/more", "More GIFs", widgets::Kind::Secondary, p)
                        .on_press(|s: &mut State| s.load_more_gifs()),
                )
                .child(spacer())
        };
        list = list.child(more);
    }
    col().key("gif-picker/grid").w_full().grow(1.0).shrink().scroll(ScrollSpec::default()).child(list)
}

fn tile(s: &State, index: usize, gif: &Gif, h: f32, p: &Palette) -> El {
    let label = if gif.title.is_empty() { "GIF".to_owned() } else { gif.title.clone() };
    let mut t = el()
        .key(format!("gif-picker/gif-{index}"))
        .role("button")
        .label(format!("Send {label}"))
        .help(label)
        .size(COLUMN, h)
        .radius(6.0)
        .fill(p.surface)
        .clip_rounded(6.0)
        .on_press(move |s: &mut State, tx: &mut Tx| s.send_gif(index, tx));
    let ready = |image: &rune::Image| image.error().is_none() && image.size().is_some();
    let shown = match s.gifs.previews.get(&gif.preview.url) {
        Some(Preview::Ready(image)) if ready(image) => Some(image),
        _ => s.gifs.placeholders.get(&gif.slug).filter(|i| ready(i)),
    };
    if let Some(image) = shown {
        t = t.pixels_fit(image.pixels(), SurfaceFit::Fill);
    }
    t
}

#[cfg(test)]
mod tests {
    use fireside_core::ServerEvent;
    use fireside_core::gifs::Media;
    use fireside_proto::gifs::AppKey;
    use rune::{Env, Runtime};

    use super::*;

    fn offer() -> GifSearch {
        GifSearch { app_key: AppKey("k".repeat(64)), content_filter: None }
    }

    fn gif(i: usize) -> Gif {
        let media = |size: &str| Media {
            url: format!("https://static.klipy.com/ii/{i}/{size}.gif"),
            width: 220,
            height: 160,
            size: 1000,
        };
        Gif {
            slug: format!("gif-{i}"),
            title: format!("GIF {i}"),
            preview: media("sm"),
            full: media("md"),
            placeholder: None,
        }
    }

    fn page(range: std::ops::Range<usize>, n: u32, has_next: bool) -> GifPage {
        GifPage { gifs: range.map(gif).collect(), page: n, has_next }
    }

    fn state_with_offer() -> State {
        let mut s = crate::offline_state();
        crate::demo(&mut s);
        s.select_text_channel(1);
        let id = s.servers[0].bookmark.id;
        s.note_gif_offer(id, &ServerEvent::Message(ServerMsg::GifSearch(offer())));
        s
    }

    fn open(s: &mut State) {
        let mut rt = Runtime::new(
            std::mem::replace(s, crate::offline_state()),
            crate::ui::view,
            (1240.0, 780.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.click(BUTTON);
        rt.frame(0.0);
        *s = rt.state;
    }

    #[test]
    fn button_only_on_servers_that_offer_it() {
        let has_button = |s: State| {
            let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
            rt.frame(0.0);
            rt.find(BUTTON).is_some()
        };
        let mut s = crate::offline_state();
        crate::demo(&mut s);
        s.select_text_channel(1);
        assert!(!has_button(s), "no offer, no button");
        assert!(has_button(state_with_offer()));
        // Gone with the connection, and a bad key from the server is ignored.
        let mut s = state_with_offer();
        let id = s.servers[0].bookmark.id;
        s.note_gif_offer(id, &ServerEvent::Disconnected { reason: "x".into() });
        let bad = GifSearch { app_key: AppKey("../x?".into()), content_filter: None };
        s.note_gif_offer(id, &ServerEvent::Message(ServerMsg::GifSearch(bad)));
        assert!(!has_button(s));
    }

    #[test]
    fn privacy_off_asks_before_searching() {
        let mut s = state_with_offer();
        s.settings.show_link_images = false;
        open(&mut s);
        let picker = s.gifs.picker.as_ref().expect("open");
        assert!(matches!(picker.results, Results::Idle), "nothing asked while not allowed");
        assert!(picker.asked.is_none());
        s.allow_gifs_this_session();
        let picker = s.gifs.picker.as_ref().unwrap();
        assert_eq!(picker.asked.as_deref(), Some(""), "trending once allowed");
        assert!(matches!(picker.results, Results::Loading { previous: None }));
    }

    #[test]
    fn typing_asks_again_only_when_the_text_changes() {
        let mut s = state_with_offer();
        s.settings.show_link_images = true;
        open(&mut s);
        let first = s.gifs.picker.as_ref().unwrap().seq;
        assert!(!s.gif_poll(), "same text, no new request");
        s.gifs.picker.as_mut().unwrap().search = TextEdit::new("  cat ");
        assert!(s.gif_poll());
        let picker = s.gifs.picker.as_ref().unwrap();
        assert_eq!(picker.asked.as_deref(), Some("cat"));
        assert!(picker.seq > first);
        assert!(!s.gif_poll());
        // An answer for an older request is ignored.
        s.gifs_ready(first, Ok(page(0..3, 1, false)));
        assert!(matches!(s.gifs.picker.as_ref().unwrap().results, Results::Loading { .. }));
    }

    #[test]
    fn results_pages_and_previews() {
        let mut s = state_with_offer();
        s.settings.show_link_images = true;
        open(&mut s);
        let seq = s.gifs.picker.as_ref().unwrap().seq;
        s.gifs_ready(seq, Ok(page(0..4, 1, true)));
        let Results::Shown(shown) = &s.gifs.picker.as_ref().unwrap().results else { panic!("shown") };
        assert_eq!(shown.gifs.len(), 4);
        assert_eq!(s.gifs.previews.len(), 4, "each preview is asked for");
        let url = "https://static.klipy.com/ii/0/sm.gif".to_owned();
        s.gif_preview_ready(&url, &Err("nope".into()));
        assert!(matches!(s.gifs.previews.get(&url), Some(Preview::Failed)));

        s.load_more_gifs();
        let seq = s.gifs.picker.as_ref().unwrap().seq;
        s.gifs_ready(seq, Ok(page(4..6, 2, false)));
        let Results::Shown(shown) = &s.gifs.picker.as_ref().unwrap().results else { panic!("shown") };
        assert_eq!(shown.gifs.len(), 6);
        assert!(!shown.has_next);

        // A new search replaces them; previews no longer shown are dropped.
        s.gifs.picker.as_mut().unwrap().search = TextEdit::new("dog");
        s.gif_poll();
        let seq = s.gifs.picker.as_ref().unwrap().seq;
        s.gifs_ready(seq, Ok(page(10..11, 1, false)));
        assert_eq!(s.gifs.previews.len(), 1);
        s.gifs.picker.as_mut().unwrap().search = TextEdit::new("zzzz");
        s.gif_poll();
        let seq = s.gifs.picker.as_ref().unwrap().seq;
        s.gifs_ready(seq, Err("KLIPY answered 500".into()));
        assert!(matches!(&s.gifs.picker.as_ref().unwrap().results, Results::Failed(e) if e.contains("500")));
    }

    #[test]
    fn picking_sends_unless_slow_mode_says_wait() {
        let run = |slow: bool| {
            let mut s = state_with_offer();
            s.settings.show_link_images = true;
            if slow {
                // Not an admin, posted 5 seconds into a 30 second slow mode.
                s.servers[0].users[0].roles.clear();
                s.servers[0].channels[2].slow_mode_secs = 30;
                let now = crate::slow_mode::now_ms();
                s.slow_mode.sent((1, 1), "hi".into(), now - 5_000);
                s.slow_mode.echoed((1, 1), None, now - 5_000);
            }
            open(&mut s);
            let seq = s.gifs.picker.as_ref().unwrap().seq;
            s.gifs_ready(seq, Ok(page(0..2, 1, false)));
            let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
            rt.frame(0.0);
            rt.click("gif-picker/gif-1");
            rt.frame(0.0);
            rt.state.gifs.picker.is_some()
        };
        assert!(!run(false), "picking a GIF sends it and closes the picker");
        assert!(run(true), "during a slow mode countdown nothing is sent");
    }

    /// Sent while looking at older messages, a GIF takes you to the latest, where it is.
    #[test]
    fn a_gif_sent_from_further_back_shows_the_latest() {
        let mut s = state_with_offer();
        s.settings.show_link_images = true;
        open(&mut s);
        let seq = s.gifs.picker.as_ref().unwrap().seq;
        s.gifs_ready(seq, Ok(page(0..2, 1, false)));
        s.servers[0].detached.insert(1, 0);
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        s.send_gif(1, &mut Tx::default());
        assert!(!s.detached());
        let sent: Vec<ClientMsg> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|c| match c {
                Command::Send { msg, .. } => Some(msg),
                _ => None,
            })
            .collect();
        assert!(matches!(sent[0], ClientMsg::SendText { channel: 1, .. }), "{sent:?}");
        assert_eq!(sent[1..], [ClientMsg::FetchHistory { channel: 1 }]);
    }

    #[test]
    fn disconnecting_closes_the_picker() {
        let mut s = state_with_offer();
        s.settings.show_link_images = true;
        open(&mut s);
        let id = s.servers[0].bookmark.id;
        s.note_gif_offer(id, &ServerEvent::Disconnected { reason: "gone".into() });
        assert!(s.gifs.picker.is_none());
        assert!(s.gif_offer().is_none());
    }
}
