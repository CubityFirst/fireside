//! Screen sharing: the picker, the stream view (in the main area, full screen or in its own
//! window), LIVE badges in the channel list, and your share's numbers in the voice panel.

use fireside_core::video::{CaptureSource, FRAME_RATES, Resolution, SourceId};
use fireside_proto::SessionId;
use fireside_proto::video::ShareSource;
use rune::{Color, Cx, El, ScrollSpec, SharedWindowSpec, SurfaceFit, Tx, col, el, icon, row, text};

use super::widgets::{Kind, button, icon_button, segment, segments};
use crate::icons;
use crate::screen_share::{POPOUT_KEY, Picker, Watching};
use crate::state::{Server, State};
use crate::theme::{self, Palette, palette};

/// Thumbnail tiles in the picker.
const TILE_W: f32 = 212.0;
const THUMB_H: f32 = 119.0;
const TILES_PER_ROW: usize = 3;

// ---------------------------------------------------------------------------------------------
// Voice panel

/// "Share your screen", for the voice-connected row.
pub fn share_button(s: &State, p: &Palette) -> Option<El> {
    let (help, color) = match &s.screen.sharing {
        Some(_) => ("Share something else", p.live),
        None => ("Share your screen", p.muted),
    };
    let button = icon_button("me/share-screen", &icons::SCREEN_SHARE, help, color, p);
    Some(button.on_press(|s: &mut State, tx: &mut Tx| {
        tx.instant();
        s.open_share_picker()
    }))
}

/// Your share while it runs: what, how big, how fast, who's watching, and a stop button.
pub fn sharing_row(s: &State, p: &Palette) -> Option<El> {
    let share = s.screen.sharing.as_ref()?;
    let (title, summary, detail) = match &share.status {
        Some(status) => {
            let st = &status.stats;
            let watching = match status.viewers {
                0 => "Live, nobody watching".to_owned(),
                n => format!("Live · {n} watching"),
            };
            let summary = format!("{}p{:.0} · {}", st.height, st.fps, bitrate(st.bitrate));
            let detail = format!(
                "Sharing {}: sending {}×{} (captured at {}×{}), {:.1} fps, {} (aiming for {}). Encoding takes {:.0} ms a frame; {} frames skipped while the network caught up.",
                share.name,
                st.width,
                st.height,
                st.source_width,
                st.source_height,
                st.fps,
                bitrate(st.bitrate),
                bitrate(st.target_bitrate),
                st.encode_ms,
                st.skipped,
            );
            (watching, summary, detail)
        }
        None => ("Starting…".to_owned(), share.name.clone(), format!("Sharing {}", share.name)),
    };
    Some(
        row()
            .key("me/sharing")
            .w_full()
            .px(6.0)
            .gap(8.0)
            .center_y()
            .help(detail)
            .child(icon(&icons::SCREEN_SHARE, 18.0).color(p.live))
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .child(text(title).font(theme::LABEL).color(p.live).truncate_fade())
                    .child(text(summary).font(theme::LABEL).color(p.faint).truncate_fade()),
            )
            .child(
                icon_button("me/stop-share", &icons::STOP_SCREEN_SHARE, "Stop sharing", p.danger, p)
                    .on_press(|s: &mut State| s.stop_share()),
            ),
    )
}

// ---------------------------------------------------------------------------------------------
// Channel list

/// Adds a LIVE badge to a voice user's row when they're sharing. Pressing the badge opens
/// their stream (the row itself opens their profile card).
pub fn voice_user(s: &State, server: &Server, session: SessionId, r: El, p: &Palette) -> El {
    let Some(share) = s.screen.share_of(server.bookmark.id, session) else { return r };
    if server.session == Some(session) {
        return r.child(live_badge(p).help("You're sharing your screen"));
    }
    // Watching would join voice here, which ends the call (and the share) on the other device.
    if server.user(session).is_some_and(|u| server.is_me(u)) {
        return r.child(live_badge(p).help("You're sharing your screen from another device"));
    }
    let nick = server.user(session).map_or("their", |u| u.nickname.as_str());
    let what = match share.source {
        ShareSource::Screen => "screen",
        ShareSource::Window => "window",
    };
    let help = if server.my_voice_channel() == Some(share.channel) {
        format!("Watch {nick}'s {what}")
    } else {
        format!("Join and watch {nick}'s {what}")
    };
    let watching = s.screen.watching.as_ref().is_some_and(|w| w.server == server.bookmark.id && w.session == session);
    let badge = live_badge(p)
        .key(format!("watch-{session}"))
        .role("button")
        .label(help.clone())
        .help(help)
        .outline(if watching { 2.0 } else { 0.0 }, 1.0, p.text)
        .on_press(move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.watch_share(session)
        });
    r.child(badge)
}

pub fn live_badge(p: &Palette) -> El {
    el().px(5.0)
        .h(16.0)
        .radius(4.0)
        .center()
        .fill(p.danger)
        .child(text("LIVE").font(theme::SECTION).color(p.text).single_line())
}

// ---------------------------------------------------------------------------------------------
// Watching

/// The stream in `server`'s main area, if you're watching one there.
pub fn stage_for(s: &State, server: &Server, p: &Palette) -> Option<El> {
    let w = s.screen.watching_on(server.bookmark.id)?;
    Some(stage(s, w, s.screen.theater, false, 0.0, p))
}

/// The stream filling the whole main window (full screen). `trailing` keeps the header clear
/// of the window's caption buttons, which show until the window is really full screen.
pub fn theater(s: &State, trailing: f32, p: &Palette) -> Option<El> {
    if !s.screen.theater {
        return None;
    }
    let w = s.screen.watching.as_ref()?;
    Some(stage(s, w, true, false, trailing, p))
}

/// View function of the pop-out window.
pub fn popout_view(s: &State, cx: &mut Cx<State>) -> El {
    let p = palette();
    // Only while popped out: brought back or switched, the main window shows it instead.
    match s.screen.watching.as_ref().filter(|w| w.popped_out) {
        Some(w) => stage(s, w, cx.is_full_screen(), true, 0.0, &p),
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
    let Some(w) = &mut s.screen.watching else { return };
    if w.popped_out {
        tx.focus_window(POPOUT_KEY);
        return;
    }
    w.popped_out = true;
    s.screen.theater = false;
    tx.set_full_screen(false);
    let spec = SharedWindowSpec::new(POPOUT_KEY, "Fireside stream", (1280.0, 760.0), popout_view).on_close(
        |s: &mut State, _: &mut Tx| {
            if let Some(w) = &mut s.screen.watching {
                w.popped_out = false;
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
        s.screen.theater = !s.screen.theater;
        tx.set_full_screen(s.screen.theater);
    }
}

fn leave_full(s: &mut State, tx: &mut Tx) {
    if tx.window_key() != Some(POPOUT_KEY) {
        s.screen.theater = false;
    }
    tx.set_full_screen(false);
}

/// Header with who and how, then the picture.
fn stage(s: &State, w: &Watching, full: bool, popout: bool, trailing: f32, p: &Palette) -> El {
    let server = s.servers.iter().find(|sv| sv.bookmark.id == w.server);
    let nick = server.and_then(|sv| sv.user(w.session)).map_or("Someone", |u| u.nickname.as_str());
    let what = match s.screen.share_of(w.server, w.session).map(|sh| sh.source) {
        Some(ShareSource::Window) => "window",
        _ => "screen",
    };
    let stats = match &w.stats {
        Some(st) if st.frames > 0 => {
            let mut line = format!("{}×{} · {:.0} fps · {}", st.width, st.height, st.fps, bitrate(st.bitrate));
            if let Some(ms) = st.latency_ms {
                line += &format!(" · {ms:.0} ms behind");
            }
            line
        }
        _ => "Connecting…".to_owned(),
    };
    let mut header = row()
        .key("stage/header")
        .w_full()
        .h(48.0)
        .pl(16.0)
        .pr(16.0 + trailing)
        .gap(10.0)
        .center_y()
        .child(live_badge(p))
        .child(text(format!("{nick}'s {what}")).font(theme::TITLE).color(p.text).single_line().shrink())
        .child(text(stats).font(theme::LABEL).color(p.faint).single_line().grow(1.0).shrink());
    if !popout {
        header = header.child(
            icon_button("stage/pop-out", &icons::POP_OUT, "Open in a new window", p.muted, p).on_press(open_popout),
        );
    }
    let (full_icon, full_help) =
        if full { (&icons::FULLSCREEN_EXIT, "Exit full screen") } else { (&icons::FULLSCREEN, "Full screen") };
    header = header
        .child(icon_button("stage/full-screen", full_icon, full_help, p.muted, p).on_press(toggle_full))
        .child(icon_button("stage/stop", &icons::CLOSE, "Stop watching", p.muted, p).on_press(
            |s: &mut State, tx: &mut Tx| {
                let popout = tx.window_key() == Some(POPOUT_KEY);
                leave_full(s, tx);
                s.stop_watching();
                if popout {
                    tx.close_window();
                }
            },
        ));

    let picture = if w.pixels.size().0 == 0 {
        el().w_full()
            .grow(1.0)
            .shrink()
            .center()
            .child(text(format!("Waiting for {nick}'s {what}…")).font(theme::BODY).color(p.faint).single_line())
    } else {
        el().key("stage/video")
            .role("img")
            .label(format!("{nick}'s {what}"))
            .w_full()
            .grow(1.0)
            .shrink()
            .pixels_fit(&w.pixels, SurfaceFit::Fit)
    };
    let mut stage =
        col().key("stage").grow(1.0).shrink().h_full().fill(rune::oklch(0.12, 0.0, 0.0)).child(header).child(
            el().w_full()
                .grow(1.0)
                .shrink()
                .px(if full { 0.0 } else { 12.0 })
                .pb(if full { 0.0 } else { 12.0 })
                .child(picture),
        );
    if full {
        stage = stage.on_escape(leave_full);
    }
    stage
}

// ---------------------------------------------------------------------------------------------
// Picker

/// The "share your screen" dialog over everything, while it's open.
pub fn picker(s: &State, window: (f32, f32), p: &Palette) -> Option<El> {
    let picker = s.screen.picker.as_ref()?;
    let server = s.servers.iter().find(|sv| sv.bookmark.id == picker.server);
    let channel = server.and_then(|sv| sv.my_voice_channel().and_then(|id| sv.channel(id)));
    let subtitle = match channel {
        Some(c) => format!("Everyone in {} can watch.", c.name),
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
                .child(text("Share your screen").font(theme::HEADING).color(p.text))
                .child(text(subtitle).font(theme::LABEL).color(p.muted)),
        )
        .child(
            icon_button("picker/close", &icons::CLOSE, "Close", p.muted, p)
                .on_press(|s: &mut State| s.close_share_picker()),
        );

    // Leave room for the header, options and buttons in small windows.
    let list_h = (window.1 - 360.0).clamp(150.0, 400.0);
    let list = col()
        .key("picker/sources")
        .w_full()
        .h(list_h)
        .radius(10.0)
        .fill(p.bg)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(12.0)
        .child(sources(picker, p));

    let limits = s.screen.limits_for(picker.server);
    let (fps, resolution) = s.share_choices(picker.server);
    let fps_options = FRAME_RATES
        .iter()
        .map(|&f| {
            let allowed = f <= limits.max_fps;
            let mut seg = segment(format!("picker/fps-{f}"), &format!("{f} fps"), f == fps, p).disabled(!allowed);
            seg = if allowed {
                seg.on_press(move |s: &mut State| s.set_share_fps(f))
            } else {
                seg.help(format!("This server allows up to {} fps", limits.max_fps))
            };
            seg
        })
        .collect();
    let resolution_options = Resolution::ALL
        .into_iter()
        .map(|r| {
            let allowed = r.allowed(&limits);
            let key = format!("picker/res-{}", r.label().to_lowercase());
            let mut seg = segment(key, r.label(), r == resolution, p).disabled(!allowed);
            seg = if allowed {
                seg.on_press(move |s: &mut State| s.set_share_resolution(r))
            } else {
                seg.help(format!("This server allows up to {}×{}", limits.max_width, limits.max_height))
            };
            if r == Resolution::Source {
                seg = seg.help("Your screen's own size, up to the server's limit");
            }
            seg
        })
        .collect();
    let option = |title: &str, control: El| {
        col().gap(6.0).child(text(title.to_uppercase()).font(theme::SECTION).color(p.muted)).child(control)
    };
    let options = row()
        .w_full()
        .gap(24.0)
        .child(option("Frame rate", segments(fps_options, p)))
        .child(option("Resolution", segments(resolution_options, p)));

    let chosen = picker.selected_source();
    let mut go = button("picker/go-live", "Go live", Kind::Primary, p).disabled(chosen.is_none() || channel.is_none());
    if chosen.is_some() && channel.is_some() {
        go = go.on_press(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.start_share()
        });
    }
    let footer = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            text(format!(
                "This server allows up to {}×{} at {} fps, {}.",
                limits.max_width,
                limits.max_height,
                limits.max_fps,
                bitrate(limits.max_bitrate)
            ))
            .font(theme::LABEL)
            .color(p.faint)
            .grow(1.0)
            .shrink()
            .wrap(),
        )
        .child(button("picker/cancel", "Cancel", Kind::Ghost, p).on_press(|s: &mut State| s.close_share_picker()))
        .child(go);

    let dialog = col()
        .key("picker")
        .role("dialog")
        .label("Share your screen")
        .modal(true, |s: &mut State| s.close_share_picker())
        .w(TILE_W * TILES_PER_ROW as f32 + 8.0 * (TILES_PER_ROW as f32 - 1.0) + 2.0 * 12.0 + 2.0 * 24.0)
        .padding(24.0)
        .gap(16.0)
        .radius(14.0)
        .fill(p.sidebar)
        .border(1.0, p.separator)
        .shadow(8.0, 28.0, Color::BLACK.alpha(0.4))
        .child(header)
        .child(list)
        .child(options)
        .child(footer);
    Some(
        el().key("picker/backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(Color::BLACK.alpha(0.55))
            .child(dialog),
    )
}

/// Screens, then windows, as thumbnail tiles.
fn sources(picker: &Picker, p: &Palette) -> El {
    let mut body = col().w_full().padding(12.0).gap(8.0);
    let list = match &picker.sources {
        None => return body.child(text("Looking for screens and windows…").font(theme::BODY).color(p.faint)),
        Some(Err(e)) => {
            return body.child(text(format!("Can't share from here: {e}")).font(theme::BODY).color(p.warn).wrap());
        }
        Some(Ok(list)) => list,
    };
    for (title, kind) in [("Screens", ShareSource::Screen), ("Windows", ShareSource::Window)] {
        let group: Vec<&CaptureSource> = list.iter().filter(|s| s.kind() == kind).collect();
        if group.is_empty() {
            continue;
        }
        body = body.child(text(title.to_uppercase()).font(theme::SECTION).color(p.faint).pt(4.0));
        for chunk in group.chunks(TILES_PER_ROW) {
            body =
                body.child(row().gap(8.0).children(chunk.iter().map(|src| tile(picker, src, p)).collect::<Vec<_>>()));
        }
    }
    if list.is_empty() {
        body = body.child(text("Nothing to share was found.").font(theme::BODY).color(p.faint));
    }
    body
}

fn tile(picker: &Picker, src: &CaptureSource, p: &Palette) -> El {
    let selected = picker.selected == Some(src.id);
    let key = match src.id {
        SourceId::Monitor(i) => format!("picker/monitor-{i}"),
        SourceId::Window(i) => format!("picker/window-{i}"),
    };
    let glyph = match src.id {
        SourceId::Monitor(_) => &icons::MONITOR,
        SourceId::Window(_) => &icons::WINDOW,
    };
    let thumb = el().w(TILE_W - 12.0).h(THUMB_H).radius(6.0).fill(p.chrome).center();
    let thumb = match picker.thumbnails.get(&src.id) {
        Some(pixels) => thumb.pixels_fit(pixels, SurfaceFit::Fit).clip_rounded(6.0),
        None => thumb.child(icon(glyph, 28.0).color(p.faint)),
    };
    let detail = match src.id {
        SourceId::Monitor(_) if src.detail.is_empty() => format!("{}×{}", src.width, src.height),
        SourceId::Monitor(_) => format!("{}×{} · {}", src.width, src.height, src.detail),
        SourceId::Window(_) => src.detail.clone(),
    };
    let id = src.id;
    col()
        .key(key)
        .role("button")
        .label(src.name.clone())
        .help(src.name.clone())
        .w(TILE_W)
        .padding(6.0)
        .gap(6.0)
        .radius(10.0)
        .fill(if selected { p.selected } else { Color::TRANSPARENT })
        .hover_fill(if selected { p.selected } else { p.hover })
        .border(2.0, if selected { p.accent } else { Color::TRANSPARENT })
        .child(thumb)
        .child(
            row()
                .w_full()
                .gap(6.0)
                .center_y()
                .child(icon(glyph, 14.0).color(if selected { p.accent } else { p.faint }))
                .child(text(src.name.clone()).font(theme::LABEL).color(p.text).grow(1.0).truncate_fade()),
        )
        .child(text(detail).font(theme::LABEL).color(p.faint).w_full().truncate_fade())
        .on_press(move |s: &mut State| s.pick_source(id))
        .on_double_press(move |s: &mut State| {
            s.pick_source(id);
            s.start_share();
        })
}

/// "2.4 Mbps"-style bitrate.
pub fn bitrate(bps: u32) -> String {
    match bps {
        b if b >= 1_000_000 => format!("{:.1} Mbps", b as f64 / 1e6),
        b => format!("{} kbps", b / 1000),
    }
}
