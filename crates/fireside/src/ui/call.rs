//! The call view: everyone in your voice channel as tiles (cameras, screen shares, and a picture
//! for people with neither), or one stream large with the rest in a strip below it. The large
//! stream can also go full screen or into its own window. Plus the camera dialog, and the camera
//! controls in the voice panel and channel list.

use fireside_core::store::LocalUser;
#[cfg(not(target_arch = "wasm32"))]
use fireside_core::video::{CAMERA_FRAME_RATES, Resolution, ShareSound};
use fireside_proto::video::ShareSource;
use fireside_proto::{SessionId, UserInfo};
use rune::{Color, Cx, Drag, El, Phase, Pixels, SharedWindowSpec, SurfaceFit, Tx, col, el, icon, row, spacer, text};

use super::live::{bitrate, live_badge};
#[cfg(not(target_arch = "wasm32"))]
use super::screen_share::my_share_picture;
#[cfg(target_arch = "wasm32")]
pub use super::screen_share::{camera_picker, cameras_row, video_buttons};
use super::server::BESIDE;
use super::widgets::{Kind, button, icon_button, user_picture};
#[cfg(not(target_arch = "wasm32"))]
use super::widgets::{segment, segments, wide_button};
use crate::icons;
use crate::state::{Server, State};
use crate::theme::{self, Palette, palette};
use crate::video::{FeedKey, POPOUT_KEY, noun};

/// Title bar and the call view's header, above the tiles.
const ABOVE: f32 = super::TITLEBAR_HEIGHT + 48.0;
const GAP: f32 = 10.0;
/// Tiles in the strip under a stream shown large.
const STRIP_W: f32 = 192.0;
const STRIP_H: f32 = 108.0;
const STRIP_MIN_W: f32 = 96.0;
/// The volume slider beside a stream's title.
const VOLUME_W: f32 = 96.0;
/// How wide a stream has to be shown for that.
const ROOM_FOR_VOLUME: f32 = 480.0;
/// Background behind video.
pub(super) fn stage_fill() -> Color {
    rune::oklch(0.12, 0.0, 0.0)
}

/// Whether `u` is talking right now (others from voice packets, yourself from the mic).
fn speaking(s: &State, server: &Server, u: &UserInfo) -> bool {
    if server.session == Some(u.session) { s.local_speaking } else { server.speaking.contains(&u.session) }
}

// ---------------------------------------------------------------------------------------------
// Tiles

/// One tile in the call view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tile {
    /// Someone else's camera or screen share.
    Stream { session: SessionId, stream: u8 },
    /// One of your cameras that's on (index into `video.cameras`).
    #[cfg(not(target_arch = "wasm32"))]
    MyCamera(usize),
    /// Your own screen share.
    #[cfg(not(target_arch = "wasm32"))]
    MyShare,
    /// Someone with no camera on.
    Person(SessionId),
}

/// Everyone in your voice channel on `server`, as tiles: each person's cameras (or their
/// picture), then their screen share.
fn tiles(s: &State, server: &Server) -> Vec<Tile> {
    let Some(channel) = server.my_voice_channel() else { return Vec::new() };
    let id = server.bookmark.id;
    let mut tiles = Vec::new();
    for u in server.users.iter().filter(|u| u.voice_channel == Some(channel)) {
        let here = server.session == Some(u.session);
        let before = tiles.len();
        if here {
            #[cfg(not(target_arch = "wasm32"))]
            let mine = s.video.cameras.iter().enumerate().filter(|(_, c)| c.server == id);
            #[cfg(not(target_arch = "wasm32"))]
            tiles.extend(mine.map(|(i, _)| Tile::MyCamera(i)));
        } else {
            let mut cameras: Vec<u8> =
                s.video.streams_of(id, u.session).filter(|st| st.source.is_camera()).map(|st| st.stream).collect();
            cameras.sort_unstable();
            tiles.extend(cameras.into_iter().map(|stream| Tile::Stream { session: u.session, stream }));
        }
        if tiles.len() == before {
            tiles.push(Tile::Person(u.session));
        }
        if here {
            // From this device's own state, so it comes and goes with the share, not a round trip later.
            #[cfg(not(target_arch = "wasm32"))]
            if s.video.sharing.as_ref().is_some_and(|sh| sh.server == id) {
                tiles.push(Tile::MyShare);
            }
        } else if let Some(share) = s.video.share_of(id, u.session) {
            tiles.push(Tile::Stream { session: u.session, stream: share.stream });
        }
    }
    tiles
}

/// Columns for `n` tiles of 16:9 in a `w` x `h` area, and the tile size: whatever makes the
/// tiles biggest.
fn grid_size(n: usize, w: f32, h: f32) -> (usize, f32, f32) {
    let n = n.max(1);
    let mut best = (1, 0.0, 0.0);
    for cols in 1..=n {
        let rows = n.div_ceil(cols);
        let tw = ((w - GAP * (cols - 1) as f32) / cols as f32)
            .min((h - GAP * (rows - 1) as f32) / rows as f32 * 16.0 / 9.0)
            .max(80.0);
        if tw > best.1 {
            best = (cols, tw, tw * 9.0 / 16.0);
        }
    }
    best
}

fn tile_el(s: &State, server: &Server, tile: Tile, size: (f32, f32), p: &Palette) -> El {
    let id = server.bookmark.id;
    let base = |key: String| el().key(key).size(size.0, size.1).radius(10.0).fill(p.chrome).clip_rounded(10.0);
    let small = size.1 < 140.0;
    match tile {
        Tile::Person(session) => {
            let Some(u) = server.user(session) else { return base(format!("tile-{session}")) };
            let talking = speaking(s, server, u);
            let picture = if small { 40.0 } else { 72.0 };
            base(format!("tile-{session}"))
                .center()
                .outline(if talking { 2.0 } else { 0.0 }, 0.0, p.live)
                .child(user_picture(s, u, picture, false, p))
                .child(name_overlay(&u.nickname, None, p))
        }
        #[cfg(not(target_arch = "wasm32"))]
        Tile::MyCamera(i) => {
            let Some(camera) = s.video.cameras.get(i) else { return base(format!("tile-me-{i}")) };
            let me = server.session.and_then(|me| server.user(me));
            let talking = me.is_some_and(|u| speaking(s, server, u));
            let nick = me.map_or("You", |u| u.nickname.as_str());
            let label = if s.video.cameras.iter().filter(|c| c.server == id).count() > 1 {
                format!("{nick} · {}", camera.name)
            } else {
                nick.to_owned()
            };
            video_tile(base(format!("tile-me-{}", camera.stream)), &camera.self_view, me, &label, talking, s, p)
                .help(format!("Your camera: {}", camera.name))
        }
        #[cfg(not(target_arch = "wasm32"))]
        Tile::MyShare => {
            let tile = base("tile-my-share".into());
            let Some(share) = &s.video.sharing else { return tile };
            if share.has_picture() {
                let sound = matches!(share.sound(), ShareSound::Waiting | ShareSound::On { .. });
                let (label, with) =
                    if sound { ("Your share, with sound", " and its sound") } else { ("Your share", "") };
                return my_share_picture(tile, share)
                    .help(format!("You're sharing {}{with}", share.name))
                    .child(name_overlay(label, Some(&icons::SCREEN_SHARE), p));
            }
            tile.center().fill(stage_fill()).child(
                col()
                    .gap(8.0)
                    .center()
                    .child(icon(&icons::SCREEN_SHARE, if small { 22.0 } else { 34.0 }).color(p.live))
                    .child(text("You're sharing your screen").font(theme::LABEL).color(p.muted).single_line()),
            )
        }
        Tile::Stream { session, stream } => {
            let key = (id, session, stream);
            let user = server.user(session);
            let nick = user.map_or("Someone", |u| u.nickname.as_str());
            let Some(st) = s.video.stream(id, session, stream) else { return base(format!("tile-{session}-{stream}")) };
            let focused = s.video.is_focused(key);
            let tile = if st.source.is_camera() {
                let talking = user.is_some_and(|u| speaking(s, server, u));
                match s.video.feeds.get(&key) {
                    Some(feed) => {
                        video_tile(base(format!("tile-{session}-{stream}")), &feed.pixels, user, nick, talking, s, p)
                    }
                    None => base(format!("tile-{session}-{stream}")).center().child(name_overlay(nick, None, p)),
                }
            } else {
                // Screens are only received once someone picks them: a placeholder until then.
                let what = noun(st.source);
                base(format!("tile-{session}-{stream}")).center().fill(stage_fill()).child(
                    col()
                        .gap(8.0)
                        .center()
                        .child(live_badge(p))
                        .child(text(format!("{nick}'s {what}")).font(theme::LABEL).color(p.text).single_line())
                        .child(
                            text(if focused { "Showing" } else { "Press to watch" })
                                .font(theme::LABEL)
                                .color(p.faint)
                                .single_line(),
                        ),
                )
            };
            let what = noun(st.source);
            tile.role("button")
                .label(format!("Show {nick}'s {what} large"))
                .help(format!("Show {nick}'s {what} large"))
                .outline(if focused { 2.0 } else { 0.0 }, 0.0, p.accent)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    s.focus_stream(session, stream)
                })
        }
    }
}

/// A camera picture filling the tile, or the person's picture until the first frame arrives.
fn video_tile(
    tile: El,
    pixels: &Pixels,
    user: Option<&UserInfo>,
    label: &str,
    talking: bool,
    s: &State,
    p: &Palette,
) -> El {
    let tile = tile.outline(if talking { 2.0 } else { 0.0 }, 0.0, p.live);
    if pixels.size().0 == 0 {
        let mut waiting = col().gap(8.0).center();
        if let Some(u) = user {
            waiting = waiting.child(user_picture(s, u, 56.0, false, p));
        }
        return tile.center().child(waiting).child(name_overlay(label, Some(&icons::VIDEOCAM), p));
    }
    tile.fill(stage_fill()).pixels_fit(pixels, SurfaceFit::Fill).child(name_overlay(label, Some(&icons::VIDEOCAM), p))
}

/// A name in a dark pill in the tile's bottom-left corner.
fn name_overlay(label: &str, glyph: Option<&'static rune::Icon>, p: &Palette) -> El {
    let mut pill = row().gap(5.0).center_y().px(8.0).h(24.0).radius(6.0).fill(Color::BLACK.alpha(0.55));
    if let Some(glyph) = glyph {
        pill = pill.child(icon(glyph, 14.0).color(p.text));
    }
    pill = pill.child(text(label.to_owned()).font(theme::LABEL).color(p.text).single_line().truncate_fade().shrink());
    col().absolute(0.0, 0.0).w_full().h_full().padding(8.0).child(spacer()).child(row().w_full().child(pill.shrink()))
}

// ---------------------------------------------------------------------------------------------
// The call view

/// In the call's header: leaves the call view, not the call.
fn back_button(server: &Server, p: &Palette) -> El {
    let help = server
        .behind_call()
        .map_or("Close the call view".to_owned(), |c| format!("Back to {}", crate::voice_chat::name(c)));
    icon_button("call/back", &icons::HASH, &help, p.muted, p).on_press(|s: &mut State, tx: &mut Tx| {
        tx.instant();
        s.back_from_call()
    })
}

/// The call view in `server`'s main area, while it's open there. `beside` is what shares it (its
/// chat), and how wide that is.
pub fn view(s: &State, server: &Server, window: (f32, f32), beside: Option<(El, f32)>, p: &Palette) -> Option<El> {
    if !s.call_visible() || s.current().is_none_or(|c| c.bookmark.id != server.bookmark.id) {
        return None;
    }
    let channel = server.my_voice_channel().and_then(|id| server.channel(id));
    let people = server.users.iter().filter(|u| u.voice_channel == channel.map(|c| c.id)).count();
    let mut header = row()
        .key("call/header")
        .w_full()
        .h(48.0)
        .pl(16.0)
        .pr(8.0)
        .gap(10.0)
        .center_y()
        .child(icon(&icons::SPEAKER, 18.0).color(p.muted))
        .child(
            text(channel.map_or("Voice", |c| c.name.as_str()).to_owned())
                .font(theme::TITLE)
                .color(p.text)
                .single_line()
                .truncate_fade()
                .shrink(),
        )
        .child(
            text(match people {
                1 => "Just you".to_owned(),
                n => format!("{n} people"),
            })
            .font(theme::LABEL)
            .color(p.faint)
            .single_line()
            .truncate_fade()
            .grow(1.0)
            .shrink(),
        );
    #[cfg(not(target_arch = "wasm32"))]
    {
        header = header
            .child(camera_button(s, false, p).key("call/camera"))
            .child(super::screen_share::share_button(s, false, p).key("call/share-screen"));
    }
    header = header.children(super::voice_chat::call_button(s, server, p)).child(back_button(server, p));

    let tiles = tiles(s, server);
    let (w, h) = (
        (window.0 - BESIDE - beside.as_ref().map_or(0.0, |(_, w)| *w) - 2.0 * 16.0).max(200.0),
        (window.1 - ABOVE - 2.0 * 16.0).max(150.0),
    );
    let body = match s.video.focus_on(server.bookmark.id) {
        Some(focus) => {
            let key = focus.key;
            let strip: Vec<Tile> = tiles
                .into_iter()
                .filter(|t| !matches!(t, Tile::Person(_)))
                .filter(|t| !matches!(t, Tile::Stream { session, stream } if (server.bookmark.id, *session, *stream) == key))
                .collect();
            // Smaller where the chat leaves less room for them. Past that, the strip scrolls.
            let n = strip.len().max(1) as f32;
            let tw = ((w + 8.0 - GAP * (n - 1.0)) / n).clamp(STRIP_MIN_W, STRIP_W);
            let strip: Vec<El> =
                strip.into_iter().map(|t| tile_el(s, server, t, (tw, tw * STRIP_H / STRIP_W), p)).collect();
            let mut body =
                col().grow(1.0).shrink().gap(GAP).child(stage(s, key, false, false, (w + 2.0 * 16.0, 0.0), p));
            if !strip.is_empty() {
                body = body.child(
                    row()
                        .key("call/strip")
                        .w_full()
                        // With room for the outline around whoever's talking.
                        .h(tw * STRIP_H / STRIP_W + 4.0)
                        .py(2.0)
                        .scroll_x()
                        .scroll_x_wheel(true)
                        .scroll_edge_fade(24.0)
                        .gap(GAP)
                        .px(12.0)
                        .children(strip),
                );
            }
            body.pb(12.0)
        }
        None => {
            let (cols, tw, th) = grid_size(tiles.len(), w, h);
            let rows: Vec<El> = tiles
                .chunks(cols)
                .map(|chunk| {
                    let cells: Vec<El> = chunk.iter().map(|&t| tile_el(s, server, t, (tw, th), p)).collect();
                    row().gap(GAP).children(cells)
                })
                .collect();
            col().key("call/grid").grow(1.0).shrink().center().gap(GAP).padding(16.0).children(rows)
        }
    };
    let mut below = row().w_full().grow(1.0).shrink().child(body.h_full());
    if let Some((beside, _)) = beside {
        below = below.child(beside);
    }
    Some(col().key("call").grow(1.0).shrink().h_full().fill(p.bg).child(header).child(below))
}

// ---------------------------------------------------------------------------------------------
// One stream large

/// The focused stream filling the whole main window (full screen). `trailing` keeps the header
/// clear of the window's caption buttons, which show until the window is really full screen.
pub fn theater(s: &State, window: f32, trailing: f32, p: &Palette) -> Option<El> {
    if !s.video.theater {
        return None;
    }
    let focus = s.video.focus.as_ref()?;
    Some(stage(s, focus.key, true, false, (window, trailing), p))
}

/// View function of the pop-out window.
pub fn popout_view(s: &State, cx: &mut Cx<State>) -> El {
    let p = palette();
    // Only while popped out: brought back or switched, the main window shows it instead.
    match s.video.focus.as_ref().filter(|f| f.popped_out) {
        Some(focus) => stage(s, focus.key, cx.is_full_screen(), true, (cx.window_size().0, 0.0), &p),
        None => col()
            .w_full()
            .h_full()
            .center()
            .gap(14.0)
            .fill(p.bg)
            .child(text("Nothing to show here.").font(theme::TITLE).color(p.muted))
            .child(
                button("popout/close", "Close", Kind::Secondary, &p)
                    .on_press(|_: &mut State, tx: &mut Tx| tx.close_window()),
            ),
    }
}

fn open_popout(s: &mut State, tx: &mut Tx) {
    let Some(focus) = &mut s.video.focus else { return };
    if focus.popped_out {
        tx.focus_window(POPOUT_KEY);
        return;
    }
    focus.popped_out = true;
    s.video.theater = false;
    tx.set_full_screen(false);
    let spec = SharedWindowSpec::new(POPOUT_KEY, "Fireside stream", (1280.0, 760.0), popout_view).on_close(
        |s: &mut State, _: &mut Tx| {
            if let Some(focus) = &mut s.video.focus {
                focus.popped_out = false;
            }
        },
    );
    tx.open_shared_window(spec);
}

/// Full screen on or off for whichever window the stream is in.
fn toggle_full(s: &mut State, tx: &mut Tx) {
    if tx.window_key() == Some(POPOUT_KEY) {
        tx.toggle_full_screen();
    } else {
        s.video.theater = !s.video.theater;
        tx.set_full_screen(s.video.theater);
    }
}

fn leave_full(s: &mut State, tx: &mut Tx) {
    if tx.window_key() != Some(POPOUT_KEY) {
        s.video.theater = false;
    }
    tx.set_full_screen(false);
}

/// Header with who and how, then the picture. `room` is how wide all of it is, and how much of the
/// header's end to keep free.
fn stage(s: &State, key: FeedKey, full: bool, popout: bool, (room, trailing): (f32, f32), p: &Palette) -> El {
    let (server_id, session, stream) = key;
    let server = s.servers.iter().find(|sv| sv.bookmark.id == server_id);
    let nick = server.and_then(|sv| sv.user(session)).map_or("Someone", |u| u.nickname.as_str());
    let source = s.video.stream(server_id, session, stream).map_or(ShareSource::Screen, |st| st.source);
    let what = noun(source);
    let feed = s.video.feeds.get(&key);
    let failed = feed.and_then(|f| f.failed.as_deref());
    let stats = match feed.and_then(|f| f.stats.as_ref()) {
        _ if failed.is_some() => String::new(),
        Some(st) if st.frames > 0 => {
            let mut line = format!("{}×{} · {:.0} fps · {}", st.width, st.height, st.fps, bitrate(st.bitrate));
            if let Some(ms) = st.latency_ms {
                line += &format!(" · {ms:.0} ms behind");
            }
            line
        }
        _ => "Connecting…".to_owned(),
    };
    let badge = if source.is_camera() { icon(&icons::VIDEOCAM, 20.0).color(p.text) } else { live_badge(p) };
    let mut header = row()
        .key("stage/header")
        .w_full()
        .h(48.0)
        .pl(16.0)
        .pr(16.0 + trailing)
        .gap(10.0)
        .center_y()
        .child(badge)
        .child(text(format!("{nick}'s {what}")).font(theme::TITLE).color(p.text).single_line().truncate_fade().shrink())
        .child(text(stats).font(theme::LABEL).color(p.faint).single_line().truncate_fade().grow(1.0).shrink());
    let volume = stream_volume(s, key, nick, room < ROOM_FOR_VOLUME, p).filter(|_| failed.is_none());
    // Beside the chat in a small window there's only room for it on a line of its own.
    let (volume, below) = if room < ROOM_FOR_VOLUME { (None, volume) } else { (volume, None) };
    header = header.children(volume);
    // A browser page has only the one window.
    if !popout && cfg!(not(target_arch = "wasm32")) {
        header = header.child(
            icon_button("stage/pop-out", &icons::POP_OUT, "Open in a new window", p.muted, p).on_press(open_popout),
        );
    }
    let (full_icon, full_help) =
        if full { (&icons::FULLSCREEN_EXIT, "Exit full screen") } else { (&icons::FULLSCREEN, "Full screen") };
    let close_help = if source.is_camera() { "Back to everyone" } else { "Stop watching" };
    header =
        header.child(icon_button("stage/full-screen", full_icon, full_help, p.muted, p).on_press(toggle_full)).child(
            icon_button("stage/stop", &icons::CLOSE, close_help, p.muted, p).on_press(|s: &mut State, tx: &mut Tx| {
                let popout = tx.window_key() == Some(POPOUT_KEY);
                leave_full(s, tx);
                s.unfocus();
                if popout {
                    tx.close_window();
                }
            }),
        );

    let waiting = failed.map_or_else(|| format!("Waiting for {nick}'s {what}…"), str::to_owned);
    let picture = match feed.filter(|f| f.pixels.size().0 > 0) {
        Some(feed) => el()
            .key("stage/video")
            .role("img")
            .label(format!("{nick}'s {what}"))
            // Out of the layout: its own height would push the page past the bottom of a short window.
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .pixels_fit(&feed.pixels, SurfaceFit::Fit),
        None => el()
            .w_full()
            .grow(1.0)
            .shrink()
            .center()
            .padding(24.0)
            .child(text(waiting).font(theme::BODY).color(p.faint).wrap()),
    };
    let mut stage =
        col().key("stage").grow(1.0).shrink().w_full().h_full().fill(stage_fill()).child(header).children(below).child(
            el().w_full()
                .grow(1.0)
                .shrink()
                .px(if full { 0.0 } else { 12.0 })
                .pb(if full { 0.0 } else { 12.0 })
                .child(col().w_full().h_full().child(picture)),
        );
    if full {
        stage = stage.on_escape(leave_full);
    }
    stage
}

/// Mute and volume (0 to 200%) for a stream's sound, if it has any. `line`: on a line of its own.
fn stream_volume(s: &State, key: FeedKey, nick: &str, line: bool, p: &Palette) -> Option<El> {
    if !s.video.stream(key.0, key.1, key.2).is_some_and(|st| st.sound) {
        return None;
    }
    let server = s.servers.iter().find(|sv| sv.bookmark.id == key.0)?;
    let deafened = server.session.and_then(|me| server.user(me)).is_some_and(|u| u.voice.deafened());
    let now = s.stream_volume(key);
    let silent = now.muted || now.volume == 0.0;
    let percent = format!("{:.0}%", now.volume * 100.0);
    let (glyph, help) = match (silent, deafened) {
        (_, true) => (&icons::SPEAKER_OFF, "You're deafened, so you don't hear this either".to_owned()),
        (true, _) => (&icons::SPEAKER_OFF, format!("Unmute the sound of {nick}'s share")),
        (false, _) => (&icons::SPEAKER, format!("Mute the sound of {nick}'s share (their voice stays)")),
    };
    let mute = icon_button("stage/mute", glyph, &help, if silent || deafened { p.danger } else { p.muted }, p)
        .on_press(move |s: &mut State| {
            let mut volume = s.stream_volume(key);
            volume.muted = !volume.muted;
            if volume.volume == 0.0 {
                volume = Default::default();
            }
            s.set_stream_volume(key, volume, true)
        });
    let fraction = if now.muted { 0.0 } else { (now.volume / 2.0).clamp(0.0, 1.0) };
    let slider = row()
        .key("stage/volume")
        .role("slider")
        .label(format!("Volume of {nick}'s share"))
        .help(format!("Volume of {nick}'s share: {percent}"))
        .w(VOLUME_W)
        .h(32.0)
        .center_y()
        .child(el().grow(fraction).h(4.0).radius(2.0).fill(p.accent))
        .child(el().size(14.0, 14.0).radius(7.0).fill(p.text))
        .child(el().grow(1.0 - fraction).h(4.0).radius(2.0).fill(p.raised))
        .on_drag(move |s: &mut State, d: &mut Drag, _: &mut Tx| {
            let volume = 2.0 * (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
            // In steps of 5%, so 100% is easy to find.
            let volume = LocalUser { muted: false, volume: (volume * 20.0).round() / 20.0 };
            s.set_stream_volume(key, volume, d.phase == Phase::Up)
        });
    let label = text(if now.muted { "Muted".into() } else { percent }).font(theme::LABEL).color(p.muted).single_line();
    let controls = row().center_y().gap(6.0);
    Some(if line {
        controls.w_full().px(12.0).pb(8.0).child(mute).child(slider.grow(1.0).shrink()).child(label.w(44.0))
    } else {
        controls.child(mute).child(slider).child(label.w(44.0))
    })
}

// ---------------------------------------------------------------------------------------------
// Voice panel and channel list

/// The voice panel's Camera and Screen buttons.
#[cfg(not(target_arch = "wasm32"))]
pub fn video_buttons(s: &State, p: &Palette) -> Option<El> {
    Some(row().w_full().gap(8.0).child(camera_button(s, true, p)).child(super::screen_share::share_button(s, true, p)))
}

/// Camera button: a wide one in the voice panel, an icon in the call header.
#[cfg(not(target_arch = "wasm32"))]
pub fn camera_button(s: &State, wide: bool, p: &Palette) -> El {
    let (help, color) = match s.video.cameras.len() {
        0 => ("Turn on your camera", p.muted),
        _ => ("Cameras", p.live),
    };
    let b = if wide {
        wide_button("me/camera", &icons::VIDEOCAM, "Camera", help, color, p)
    } else {
        icon_button("me/camera", &icons::VIDEOCAM, help, color, p)
    };
    b.on_press(|s: &mut State, tx: &mut Tx| {
        tx.instant();
        s.open_camera_picker()
    })
}

/// Your cameras while any is on: how many, how they're doing, and a button to turn them off.
#[cfg(not(target_arch = "wasm32"))]
pub fn cameras_row(s: &State, p: &Palette) -> Option<El> {
    let first = s.video.cameras.first()?;
    let count = s.video.cameras.len();
    let viewers = s.video.cameras.iter().filter_map(|c| c.status.as_ref()).map(|st| st.viewers).max().unwrap_or(0);
    let title = match (count, viewers) {
        (1, 0) => "Camera on".to_owned(),
        (1, n) => format!("Camera on · {n} watching"),
        (c, 0) => format!("{c} cameras on"),
        (c, n) => format!("{c} cameras on · {n} watching"),
    };
    // One that's being sent, if any: the others have no frame rate.
    let sending = s.video.cameras.iter().filter_map(|c| c.status.as_ref()).find(|st| !st.stats.paused);
    let summary = match sending.or(first.status.as_ref()) {
        Some(status) if status.stats.paused => format!("{}p · nobody watching", status.stats.height),
        Some(status) => {
            let st = &status.stats;
            let bits: u32 = s.video.cameras.iter().filter_map(|c| c.status.as_ref()).map(|st| st.stats.bitrate).sum();
            format!("{}p{:.0} · {}", st.height, st.fps, bitrate(bits))
        }
        None => "Starting…".to_owned(),
    };
    let names: Vec<&str> = s.video.cameras.iter().map(|c| c.name.as_str()).collect();
    Some(
        row()
            .key("me/cameras")
            .w_full()
            .px(6.0)
            .gap(8.0)
            .center_y()
            .help(format!("Showing {}", names.join(" and ")))
            .child(icon(&icons::VIDEOCAM, 18.0).color(p.live))
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .child(text(title).font(theme::LABEL).color(p.live).truncate_fade())
                    .child(text(summary).font(theme::LABEL).color(p.faint).truncate_fade()),
            )
            .child(
                icon_button(
                    "me/cameras-off",
                    &icons::VIDEOCAM_OFF,
                    if count == 1 { "Turn off your camera" } else { "Turn off your cameras" },
                    p.danger,
                    p,
                )
                .on_press(|s: &mut State| s.turn_cameras_off()),
            ),
    )
}

/// Adds a camera icon to a voice user's row when they have a camera on. Pressing it opens the
/// call view (joining the channel first if needed).
pub fn voice_user(s: &State, server: &Server, session: SessionId, r: El, p: &Palette) -> El {
    let id = server.bookmark.id;
    let here = server.session == Some(session);
    let on = if here { s.any_camera_on(id) } else { s.video.streams_of(id, session).any(|st| st.source.is_camera()) };
    if !on {
        return r;
    }
    let Some(channel) = server.user(session).and_then(|u| u.voice_channel) else { return r };
    let help = if server.my_voice_channel() == Some(channel) { "Open the call" } else { "Join and see cameras" };
    let mine_elsewhere = !here && server.user(session).is_some_and(|u| server.is_me(u));
    let badge = el().size(20.0, 20.0).center().radius(4.0).child(icon(&icons::VIDEOCAM, 15.0).color(p.muted));
    if mine_elsewhere {
        return r.child(badge.help("Your camera, on another device"));
    }
    if server.my_voice_channel() != Some(channel) && !server.can_in(channel, fireside_proto::Permissions::CONNECT_VOICE)
    {
        return r.child(badge.help("Cameras on. You don't have permission to join this channel to see them."));
    }
    r.child(badge.key(format!("cameras-{session}")).role("button").label(help).help(help).hover_fill(p.hover).on_press(
        move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.see_cameras(channel)
        },
    ))
}

impl State {
    /// Opens the call view for `channel`, joining it first if you're not there.
    pub fn see_cameras(&mut self, channel: fireside_proto::ChannelId) {
        let Some(server) = self.current() else { return };
        let id = server.bookmark.id;
        if server.my_voice_channel() != Some(channel) {
            let allowed = server.can_in(channel, fireside_proto::Permissions::CONNECT_VOICE);
            self.toggle_voice(channel);
            // Refused (toggle_voice said why): nothing to open.
            if !allowed {
                return;
            }
            // The old channel's stream goes, and mustn't close this call when it does.
            self.unfocus();
        }
        self.video.call_open = Some(id);
    }
}

// ---------------------------------------------------------------------------------------------
// Camera dialog

/// The camera dialog over everything, while it's open.
#[cfg(not(target_arch = "wasm32"))]
pub fn camera_picker(s: &State, p: &Palette) -> Option<El> {
    let picker = s.video.camera_picker.as_ref()?;
    let server = s.servers.iter().find(|sv| sv.bookmark.id == picker.server);
    let channel = server.and_then(|sv| sv.my_voice_channel().and_then(|id| sv.channel(id)));
    let subtitle = match channel {
        Some(c) => format!("Everyone in {} can see your cameras.", c.name),
        None => "Join a voice channel first.".to_owned(),
    };
    let header = row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(text("Camera").font(theme::HEADING).color(p.text))
                .child(text(subtitle).font(theme::LABEL).color(p.muted)),
        )
        .child(
            icon_button("camera-picker/close", &icons::CLOSE, "Close", p.muted, p)
                .on_press(|s: &mut State| s.close_camera_picker()),
        );

    let selected = picker.selected_device();
    let mine = selected.and_then(|d| s.video.cameras.iter().find(|c| c.device == d.id));
    // Yourself as others will see you (but mirrored): the camera's self-view if it's on.
    let pixels = mine.map_or(&picker.preview, |c| &c.self_view);
    let (pw, ph) = (PICKER_W - 48.0, (PICKER_W - 48.0) * 9.0 / 16.0);
    let preview = el().key("camera-picker/preview").size(pw, ph).radius(10.0).fill(stage_fill()).clip_rounded(10.0);
    let preview = match (&picker.devices, &picker.preview_error) {
        (_, Some(e)) if mine.is_none() => preview.center().padding(24.0).child(
            col()
                .gap(8.0)
                .center()
                .child(icon(&icons::VIDEOCAM_OFF, 32.0).color(p.warn))
                .child(text(format!("Can't show this camera: {e}")).font(theme::BODY).color(p.warn).wrap()),
        ),
        (Some(Err(e)), _) => preview
            .center()
            .padding(24.0)
            .child(text(format!("Can't use cameras here: {e}")).font(theme::BODY).color(p.warn).wrap()),
        (Some(Ok(list)), _) if list.is_empty() => preview.center().child(
            col()
                .gap(8.0)
                .center()
                .child(icon(&icons::VIDEOCAM_OFF, 32.0).color(p.faint))
                .child(text("No cameras found. Plug one in and reopen this.").font(theme::BODY).color(p.faint)),
        ),
        _ if pixels.size().0 == 0 => preview.center().child(
            text(if picker.devices.is_none() { "Looking for cameras…" } else { "Starting the camera…" })
                .font(theme::BODY)
                .color(p.faint),
        ),
        _ => preview.pixels_fit(pixels, SurfaceFit::Fit),
    };

    let mut devices = col().w_full().gap(4.0);
    if let Some(Ok(list)) = &picker.devices {
        for (i, device) in list.iter().enumerate() {
            let on = s.camera_on(&device.id);
            let chosen = picker.selected.as_ref() == Some(&device.id);
            let id = device.id.clone();
            let mut item = row()
                .key(format!("camera-picker/device-{i}"))
                .role("button")
                .label(device.name.clone())
                .w_full()
                .h(40.0)
                .px(12.0)
                .gap(10.0)
                .center_y()
                .radius(8.0)
                .fill(if chosen { p.selected } else { Color::TRANSPARENT })
                .hover_fill(if chosen { p.selected } else { p.hover })
                .child(icon(&icons::VIDEOCAM, 18.0).color(if on { p.live } else { p.faint }))
                .child(text(device.name.clone()).font(theme::BODY).color(p.text).grow(1.0).truncate_fade());
            if on {
                item = item.child(text("On").font(theme::LABEL).color(p.live).single_line());
            }
            devices = devices.child(item.on_press(move |s: &mut State| s.pick_camera(id.clone())));
        }
    }

    let limits = s.video.limits_for(picker.server);
    let (fps, resolution) = s.camera_choices(picker.server);
    let fps_options = CAMERA_FRAME_RATES
        .iter()
        .map(|&f| {
            let allowed = f <= limits.camera.max_fps;
            let seg = segment(format!("camera-picker/fps-{f}"), &format!("{f} fps"), f == fps, p).disabled(!allowed);
            if allowed {
                seg.on_press(move |s: &mut State| s.set_camera_fps(f))
            } else {
                seg.help(format!("This server allows up to {} fps", limits.camera.max_fps))
            }
        })
        .collect();
    let resolution_options = Resolution::CAMERA
        .into_iter()
        .map(|r| {
            let allowed = r.allowed(&limits.camera);
            let key = format!("camera-picker/res-{}", r.label().to_lowercase());
            let seg = segment(key, r.label(), r == resolution, p).disabled(!allowed);
            if allowed {
                seg.on_press(move |s: &mut State| s.set_camera_resolution(r))
            } else {
                seg.help(format!("This server allows up to {}×{}", limits.camera.max_width, limits.camera.max_height))
            }
        })
        .collect();
    let option = |title: &str, control: El| {
        col().gap(6.0).child(text(title.to_uppercase()).font(theme::SECTION).color(p.muted)).child(control)
    };
    let options = row()
        .w_full()
        .gap(24.0)
        .child(option("Quality", segments(resolution_options, p)))
        .child(option("Frame rate", segments(fps_options, p)));

    let action = match (selected, mine) {
        (Some(device), Some(_)) => {
            let id = device.id.clone();
            button("camera-picker/off", "Turn off", Kind::Danger, p)
                .on_press(move |s: &mut State| s.turn_camera_off(&id))
        }
        (Some(_), None) => {
            let free = s.free_camera_stream(picker.server).is_some();
            let ready = free && channel.is_some() && limits.max_cameras > 0;
            let mut on = button("camera-picker/on", "Turn on", Kind::Primary, p).disabled(!ready);
            if ready {
                on = on.on_press(|s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    s.turn_camera_on()
                });
            } else if limits.max_cameras == 0 {
                on = on.help("This server doesn't allow cameras");
            } else if !free {
                on = on.help(format!("This server allows {} cameras at once", limits.max_cameras));
            }
            on
        }
        (None, _) => button("camera-picker/on", "Turn on", Kind::Primary, p).disabled(true),
    };
    let rule = match limits.max_cameras {
        0 => "This server doesn't allow cameras.".to_owned(),
        n => format!(
            "This server allows {} {} at once, up to {}×{} at {} fps.",
            n,
            if n == 1 { "camera" } else { "cameras" },
            limits.camera.max_width,
            limits.camera.max_height,
            limits.camera.max_fps
        ),
    };
    let footer = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(text(rule).font(theme::LABEL).color(p.faint).grow(1.0).shrink().wrap())
        .child(button("camera-picker/done", "Done", Kind::Ghost, p).on_press(|s: &mut State| s.close_camera_picker()))
        .child(action);

    let dialog = col()
        .key("camera-picker")
        .role("dialog")
        .label("Camera")
        .modal(true, |s: &mut State| s.close_camera_picker())
        .w(PICKER_W)
        .padding(24.0)
        .gap(16.0)
        .radius(14.0)
        .fill(p.sidebar)
        .border(1.0, p.separator)
        .shadow(8.0, 28.0, Color::BLACK.alpha(0.4))
        .child(header)
        .child(preview)
        .child(devices)
        .child(options)
        .child(footer);
    Some(
        el().key("camera-picker/backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(Color::BLACK.alpha(0.55))
            .child(dialog),
    )
}

/// Width of the camera dialog.
#[cfg(not(target_arch = "wasm32"))]
const PICKER_W: f32 = 560.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn your_share_has_a_tile_exactly_while_it_runs_beside_your_camera() {
        let mut s = crate::offline_state();
        crate::share_call_camera(&mut s);
        assert_eq!(tiles(&s, &s.servers[0]), [Tile::MyCamera(0), Tile::MyShare]);
        // Before the server lists the stream, too.
        let listed = s.video.streams.remove(&1).unwrap();
        assert_eq!(tiles(&s, &s.servers[0]), [Tile::MyCamera(0), Tile::MyShare]);
        // Stopped: gone at once, though the server still lists it.
        s.video.streams.insert(1, listed);
        s.stop_share();
        assert_eq!(tiles(&s, &s.servers[0]), [Tile::MyCamera(0)]);
        s.video.cameras.clear();
        assert_eq!(tiles(&s, &s.servers[0]), [Tile::Person(1)]);
    }

    #[test]
    fn grids_pick_the_columns_that_make_tiles_biggest() {
        // One tile fills the width of a wide area, or the height of a tall one.
        assert_eq!(grid_size(1, 1600.0, 900.0).0, 1);
        // Two side by side in a wide area, stacked in a tall one.
        assert_eq!(grid_size(2, 1600.0, 600.0).0, 2);
        assert_eq!(grid_size(2, 600.0, 1200.0).0, 1);
        // Four make a 2x2 in a 16:9 area.
        assert_eq!(grid_size(4, 1600.0, 900.0).0, 2);
        let (cols, w, h) = grid_size(5, 1600.0, 900.0);
        assert_eq!(cols, 3);
        assert!((w / h - 16.0 / 9.0).abs() < 0.01);
    }
}
