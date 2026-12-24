//! Screen sharing: the picker, and your share's numbers in the voice panel. Watching a share is in
//! `ui::call`, and the LIVE badges are in `ui::live`.

use fireside_core::video::{CaptureSource, FRAME_RATES, Resolution, ShareSound, SourceId};
use fireside_proto::video::ShareSource;
use rune::{Color, El, ScrollSpec, SurfaceFit, Tx, col, el, icon, row, text};

use super::live::bitrate;
use super::widgets::{Kind, button, icon_button, segment, segments, toggle, wide_button};
use crate::icons;
use crate::screen_share::{MyShare, Picker};
use crate::state::State;
use crate::theme::{self, Palette};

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
                "Sharing {}: sending {}×{} (captured at {}×{}), {:.1} fps, {} (aiming for {}). Encoding takes {:.0} ms a frame on the {}, in {}; {} frames skipped while the network caught up.",
                share.name,
                st.width,
                st.height,
                st.source_width,
                st.source_height,
                st.fps,
                bitrate(st.bitrate),
                bitrate(st.target_bitrate),
                st.encode_ms,
                if st.hardware { "graphics card" } else { "processor" },
                match (st.av1, st.h264) {
                    (true, true) => "AV1 and H.264",
                    (true, false) => "AV1",
                    _ => "H.264",
                },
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
    Some(col().w_full().gap(6.0).children(picture).child(status).children(sound_row(s, share, p)))
}

/// Your share's sound, for as long as it was asked for: what's happening with it, and a button
/// to turn it off.
fn sound_row(s: &State, share: &MyShare, p: &Palette) -> Option<El> {
    let server = s.servers.iter().find(|sv| sv.bookmark.id == share.server);
    let blocked = server.and_then(|sv| Some((sv, sv.me()?))).and_then(|(sv, me)| {
        if me.voice.server_mute || me.voice.server_deaf {
            Some("A moderator has muted you here, so nobody hears what you share either")
        } else {
            (!sv.may_speak(me)).then_some("You can't speak in this channel, so nobody hears what you share either")
        }
    });
    let (line, help, color) = match share.sound() {
        ShareSound::Off => return None,
        ShareSound::Failed(why) => ("Its sound isn't shared".to_owned(), format!("No sound: {why}"), p.warn),
        ShareSound::Starting => ("Starting its sound…".into(), "Starting to share its sound".into(), p.muted),
        ShareSound::Waiting | ShareSound::On { .. } if blocked.is_some() => {
            ("Its sound is blocked".into(), blocked.unwrap_or_default().into(), p.warn)
        }
        ShareSound::Waiting => (
            "Its sound is ready".into(),
            format!("It starts when someone watches. Until then nothing {} plays is captured", share.name),
            p.live,
        ),
        ShareSound::On { quiet } => (
            if quiet { "Sharing its sound (quiet)" } else { "Sharing its sound" }.into(),
            format!(
                "People watching hear everything {} plays, even while you're muted{}",
                share.name,
                if quiet { ". It isn't playing anything right now" } else { "" }
            ),
            p.live,
        ),
    };
    let failed = matches!(share.sound(), ShareSound::Failed(_));
    let mut said = col().grow(1.0).shrink().child(text(line).font(theme::LABEL).color(color).truncate_fade());
    if failed {
        said = said.child(text(help.clone()).font(theme::LABEL).color(p.faint).wrap());
    }
    let off = if failed { "Dismiss" } else { "Stop sharing its sound" };
    let glyph = if failed { &icons::CLOSE } else { &icons::SPEAKER_OFF };
    Some(
        row()
            .key("me/share-sound")
            .w_full()
            .px(6.0)
            .gap(8.0)
            .center_y()
            .help(help)
            .child(icon(&icons::SPEAKER, 18.0).color(color))
            .child(said)
            .child(
                icon_button("me/stop-share-sound", glyph, off, p.muted, p)
                    .on_press(|s: &mut State| s.stop_share_sound()),
            ),
    )
}

/// Your share's latest picture, whole, in `frame`.
pub fn my_share_picture(frame: El, share: &MyShare) -> El {
    let frame = frame.role("img").label("What you're sharing").fill(super::call::stage_fill());
    frame.pixels_fit(&share.preview, SurfaceFit::Fit)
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
    let list_h = (window.1 - 400.0).clamp(150.0, 400.0);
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

    let sound = sound_option(s, picker, p);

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
        .child(sound)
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

/// Whether to send the window's sound: a switch where that's possible, or why it isn't.
fn sound_option(s: &State, picker: &Picker, p: &Palette) -> El {
    let refused = s.no_share_sound(picker);
    let app = picker.selected_source().map_or("the program", |src| src.detail.as_str());
    let explain = refused.clone().unwrap_or_else(|| {
        format!(
            "People watching hear everything {app} plays, in all its windows and tabs and in programs it started, \
             even while you're muted. Nothing else on this computer is heard."
        )
    });
    let title = if refused.is_none() {
        toggle("picker/sound", "Share this program's sound", picker.sound, p)
            .on_press(|s: &mut State| s.toggle_share_sound())
    } else {
        text("No sound with this").font(theme::BODY).color(p.muted).single_line()
    };
    col().w_full().gap(2.0).child(title).child(text(explain).font(theme::LABEL).color(p.muted).wrap())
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
