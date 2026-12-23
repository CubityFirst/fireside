//! Screen sharing: the picker, LIVE badges in the channel list, and your share's numbers in the
//! voice panel. Watching a share is in `ui::call`.

use fireside_core::video::{CaptureSource, FRAME_RATES, Resolution, SourceId};
use fireside_proto::video::ShareSource;
use fireside_proto::{Permissions, SessionId};
use rune::{Color, El, ScrollSpec, SurfaceFit, Tx, col, el, icon, row, text};

use super::widgets::{Kind, button, icon_button, segment, segments, wide_button};
use crate::icons;
use crate::screen_share::{MyShare, Picker};
use crate::state::{Server, State};
use crate::theme::{self, Palette};
use crate::video::noun;

/// Thumbnail tiles in the picker.
const TILE_W: f32 = 212.0;
const THUMB_H: f32 = 119.0;
const TILES_PER_ROW: usize = 3;
/// Your share's picture in the voice panel.
const PANEL_PREVIEW_H: f32 = 100.0;

// ---------------------------------------------------------------------------------------------
// Voice panel

/// "Share your screen": a wide button in the voice panel, an icon in the call header.
pub fn share_button(s: &State, wide: bool, p: &Palette) -> El {
    let (help, color) = match &s.video.sharing {
        Some(_) => ("Share something else", p.live),
        None => ("Share your screen", p.muted),
    };
    let b = if wide {
        wide_button("me/share-screen", &icons::SCREEN_SHARE, "Screen", help, color, p)
    } else {
        icon_button("me/share-screen", &icons::SCREEN_SHARE, help, color, p)
    };
    b.on_press(|s: &mut State, tx: &mut Tx| {
        tx.instant();
        s.open_share_picker()
    })
}

/// Your share while it runs: a live picture of it (unless the call view already shows one), how
/// big, how fast, who's watching, and a stop button.
pub fn sharing_row(s: &State, p: &Palette) -> Option<El> {
    let share = s.video.sharing.as_ref()?;
    let (title, summary, detail) = match &share.status {
        Some(status) if status.stats.paused => {
            let st = &status.stats;
            let detail = format!(
                "Sharing {}: {}×{} (captured at {}×{}). Nothing is sent until someone watches.",
                share.name, st.width, st.height, st.source_width, st.source_height,
            );
            ("Live, nobody watching".to_owned(), format!("{}p · ready", st.height), detail)
        }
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
    let status = row()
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
        );
    let picture = (!s.call_visible()).then(|| {
        let frame = el().key("me/share-preview").w_full().h(PANEL_PREVIEW_H).radius(8.0).clip_rounded(8.0);
        if share.has_picture() {
            my_share_picture(frame, share)
        } else {
            frame.center().fill(p.sidebar).child(icon(&icons::SCREEN_SHARE, 22.0).color(p.faint))
        }
    });
    Some(col().w_full().gap(6.0).children(picture).child(status))
}

/// Your share's latest picture, whole, in `frame`.
pub fn my_share_picture(frame: El, share: &MyShare) -> El {
    let frame = frame.role("img").label("What you're sharing").fill(super::call::stage_fill());
    frame.pixels_fit(&share.preview, SurfaceFit::Fit)
}

// ---------------------------------------------------------------------------------------------
// Channel list

/// Adds a LIVE badge to a voice user's row when they're sharing. Pressing the badge opens
/// their stream (the row itself opens their profile card).
pub fn voice_user(s: &State, server: &Server, session: SessionId, r: El, p: &Palette) -> El {
    let Some(share) = s.video.share_of(server.bookmark.id, session) else { return r };
    if server.session == Some(session) {
        return r.child(live_badge(p).help("You're sharing your screen"));
    }
    // Watching would join voice here, which ends the call (and the share) on the other device.
    if server.user(session).is_some_and(|u| server.is_me(u)) {
        return r.child(live_badge(p).help("You're sharing your screen from another device"));
    }
    let nick = server.user(session).map_or("their", |u| u.nickname.as_str());
    let what = noun(share.source);
    let help = if server.my_voice_channel() == Some(share.channel) {
        format!("Watch {nick}'s {what}")
    } else if !server.can_in(share.channel, Permissions::CONNECT_VOICE) {
        // Only people in the channel can watch, and you can't join it.
        return r.child(live_badge(p).help(format!(
            "{nick} is sharing their {what}. You don't have permission to join this channel to watch."
        )));
    } else {
        format!("Join and watch {nick}'s {what}")
    };
    let stream = share.stream;
    let watching = s.video.is_focused((server.bookmark.id, session, stream));
    let badge = live_badge(p)
        .key(format!("watch-{session}"))
        .role("button")
        .label(help.clone())
        .help(help)
        .outline(if watching { 2.0 } else { 0.0 }, 1.0, p.text)
        .on_press(move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.focus_stream(session, stream)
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
// Picker

/// The "share your screen" dialog over everything, while it's open.
pub fn picker(s: &State, window: (f32, f32), p: &Palette) -> Option<El> {
    let picker = s.video.picker.as_ref()?;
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

    let limits = s.video.limits_for(picker.server).screen;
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
    let resolution_options = Resolution::SCREEN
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
