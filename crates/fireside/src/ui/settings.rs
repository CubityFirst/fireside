//! User settings: profile, identity, voice and updates.

use crate::VERSION as CURRENT_VERSION;
use fireside_core::UpdateEvent;
use fireside_core::store::VoiceMode;
use rune::{Color, Drag, El, LineCap, Phase, ScrollSpec, Shape, Tx, col, el, icon, row, spacer, text};

use super::widgets::{
    self, Kind, about, button, dropdown, field, input, picture, segment, segments, si, slider, step_button, stepper,
    toggle,
};
use crate::icons;
use crate::keybinds::{Action, key_label};
use crate::mic_test::{self, Level};
use crate::state::{MIC_FLOOR_DB, State, UserTab};
use crate::theme::{self, Palette};

/// Shared by user and server settings: a nav column, the page, and a close button.
pub(super) fn layout(nav: El, title: &str, content: El, p: &Palette) -> El {
    layout_width(nav, title, content, 660.0, p)
}

/// [`layout`] with the page up to `max_w` wide, for tables.
pub(super) fn layout_width(nav: El, title: &str, content: El, max_w: f32, p: &Palette) -> El {
    let page = row().w_full().px(40.0).py(28.0).gap(24.0);
    frame(nav, scroller(page, title, content, max_w, p), p)
}

/// [`layout_width`] with the page in the middle of windows wider than it, and `bar` below it: in
/// view wherever the page is scrolled to, and never over it.
pub(super) fn layout_docked(nav: El, title: &str, content: El, bar: Option<El>, max_w: f32, p: &Palette) -> El {
    let page = row().w_full().px(40.0).py(28.0).justify_center();
    // The same with and without a bar, so the page keeps its place and its focus. Its own key keeps
    // how far it's scrolled apart from the other pages, whose scroller is in this place.
    let mut body = col().key("settings/docked").grow(1.0).shrink().h_full().fill(p.bg);
    // Typing keeps the line of text in view: this much more is the rest of its field.
    body = body.child(scroller(page, title, content, max_w, p).min_h(0.0).scroll_margin(16.0));
    if let Some(bar) = bar {
        let bar = row().grow(1.0).shrink().max_w(max_w).child(bar);
        body = body.child(row().key("settings/bar").w_full().px(40.0).pb(12.0).justify_center().child(bar));
    }
    frame(nav, body, p)
}

fn scroller(page: El, title: &str, content: El, max_w: f32, p: &Palette) -> El {
    col().grow(1.0).shrink().h_full().fill(p.bg).scroll(ScrollSpec::default()).child(
        page.child(
            col()
                // Its own key per page, so switching pages swaps content instead of
                // morphing one page's elements into the next.
                .key(format!("settings/page-{title}"))
                .grow(1.0)
                .shrink()
                .max_w(max_w)
                .gap(22.0)
                .child(text(title.to_owned()).font(theme::HERO).color(p.text))
                .child(content),
        ),
    )
}

fn frame(nav: El, body: El, p: &Palette) -> El {
    row()
        .key("settings")
        .w_full()
        .h_full()
        .child(col().w(232.0).h_full().fill(p.sidebar).px(10.0).py(16.0).gap(2.0).child(nav))
        .child(body)
        .child(
            col().w(72.0).pt(24.0).items_center().child(
                el().key("settings/close")
                    .role("button")
                    .label("Close settings")
                    .help("Close settings")
                    .size(36.0, 36.0)
                    .radius(18.0)
                    .center()
                    .border(1.5, p.faint)
                    .hover_fill(p.hover)
                    .child(icon(&icons::CLOSE, 20.0).color(p.muted))
                    .on_press(|s: &mut State, tx: &mut Tx| {
                        tx.instant();
                        s.close_settings()
                    }),
            ),
        )
}

pub(super) fn nav_item(key: String, label: &str, selected: bool, p: &Palette) -> El {
    el().key(key)
        .role("tab")
        .label(label.to_owned())
        .w_full()
        .h(34.0)
        .px(10.0)
        .center_y()
        .radius(6.0)
        .fill(if selected { p.selected } else { Color::TRANSPARENT })
        .hover_fill(if selected { p.selected } else { p.hover })
        .child(text(label.to_owned()).font(theme::BODY).color(if selected { p.text } else { p.muted }).single_line())
}

pub(super) fn nav_heading(label: &str, p: &Palette) -> El {
    text(label.to_uppercase()).font(theme::SECTION).color(p.faint).px(10.0).pt(8.0).pb(4.0).single_line()
}

pub(super) fn card(p: &Palette) -> El {
    col().w_full().padding(18.0).gap(16.0).radius(12.0).fill(p.sidebar)
}

#[cfg(not(target_arch = "wasm32"))]
const KEYBINDS_HELP: &str = "These work everywhere, even while Fireside is in the background. Each needs Ctrl, Alt or Super, unless it's an F key, so it doesn't take a key away from typing in other apps.";
/// A page only hears keys while it has focus.
#[cfg(target_arch = "wasm32")]
const KEYBINDS_HELP: &str = "These work while this tab has focus, even while typing. Each needs Ctrl, Alt or Super, unless it's an F key, so it doesn't take a key away from typing.";

pub fn page(s: &State, tab: UserTab, window_width: f32, p: &Palette) -> El {
    let tabs = [
        (UserTab::Profile, "Profile"),
        (UserTab::Identity, "Identity"),
        (UserTab::Voice, "Voice"),
        (UserTab::Keybinds, "Keybinds"),
        (UserTab::Privacy, "Privacy"),
        (UserTab::Updates, "Updates"),
    ];
    let mut nav = col().w_full().gap(2.0).child(nav_heading("User settings", p));
    // The browser always runs the site's current version.
    let tabs = tabs.into_iter().filter(|(t, _)| cfg!(not(target_arch = "wasm32")) || *t != UserTab::Updates);
    for (t, label) in tabs {
        nav = nav.child(nav_item(format!("settings/tab-{label}"), label, t == tab, p).on_press(
            move |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.open_user_settings(t)
            },
        ));
    }
    let (title, content) = match tab {
        UserTab::Profile => {
            ("Profile", col().w_full().gap(22.0).child(profile(s, p)).child(super::profile_edit::details(s, p)))
        }
        UserTab::Identity => ("Identity", identity(s, p)),
        UserTab::Voice => ("Voice", voice(s, window_width, p)),
        UserTab::Keybinds => ("Keybinds", keybinds(s, p)),
        UserTab::Updates => ("Updates", updates(s, p)),
        UserTab::Privacy => ("Privacy", super::settings_privacy::page(s, p)),
    };
    layout(nav, title, content, p)
}

fn profile(s: &State, p: &Palette) -> El {
    let preview = row()
        .w_full()
        .gap(18.0)
        .center_y()
        .child(picture(s, s.me.avatar, &s.me.nickname, &s.me.uid, 80.0, false, p))
        .child(
            col().gap(8.0).child(text(s.me.nickname.clone()).font(theme::HEADING).color(p.text)).child(
                row()
                    .gap(8.0)
                    .child(
                        button("profile/pick", "Change picture", Kind::Primary, p)
                            .on_press(|s: &mut State, tx: &mut Tx| s.pick_avatar(tx)),
                    )
                    .child(
                        button("profile/clear", "Remove", Kind::Ghost, p)
                            .disabled(s.me.avatar.is_none())
                            .on_press(|s: &mut State| s.clear_avatar()),
                    ),
            ),
        );
    let nickname = row()
        .w_full()
        .gap(8.0)
        .child(
            input(&s.nick_input, "profile/nickname", "Nickname", "Your name", p)
                .grow(1.0)
                .on_edit(|s: &mut State| &mut s.nick_input)
                .on_submit(|s: &mut State, _| s.save_nickname()),
        )
        .child(button("profile/save", "Save", Kind::Primary, p).h(40.0).on_press(|s: &mut State| s.save_nickname()));
    let profile = card(p)
        .child(preview)
        .child(field(
            "Nickname",
            Some("Shown to everyone on the servers you're connected to, and updated live."),
            nickname,
            p,
        ))
        .child(
            text("Pictures can be PNG, JPEG, WebP or GIF, up to 512 KB. Servers keep a copy so others can see it.")
                .font(theme::LABEL)
                .color(p.faint)
                .w_full()
                .wrap(),
        );
    let mentions = card(p)
        .child(text("Mentions and notifications").font(theme::TITLE).color(p.text))
        .child(
            text(format!(
                "People ping you with @{0} anywhere in a message, or {0}: at the start of one. In the message box, \
                 type @ to pick someone, or press Tab to finish a name.",
                s.me.nickname
            ))
            .font(theme::LABEL)
            .color(p.faint)
            .w_full()
            .wrap(),
        )
        .child(
            toggle("mentions/sound", "Play a sound for mentions and other notifications", s.settings.mention_sound, p)
                .on_press(|s: &mut State| {
                    let on = !s.settings.mention_sound;
                    s.set_mention_sound(on)
                }),
        )
        .child(
            toggle(
                "mentions/flash",
                "Flash the taskbar for them while Fireside is in the background",
                s.settings.mention_flash,
                p,
            )
            .on_press(|s: &mut State| {
                let on = !s.settings.mention_flash;
                s.set_mention_flash(on)
            }),
        )
        .child(
            text(
                "Mentions notify you unless you pick otherwise. To change that for a server or a channel, or mute \
                 it for a while, right-click it, or open Notifications in the server's settings.",
            )
            .font(theme::LABEL)
            .color(p.faint)
            .w_full()
            .wrap(),
        );
    col().w_full().gap(16.0).child(profile).child(mentions)
}

fn identity(s: &State, p: &Palette) -> El {
    let level = s.me.security_level;
    let target = s.settings.target_security_level.max(level.saturating_add(1)).min(fireside_core::MAX_SECURITY_LEVEL);
    let running = s.improve.as_ref().is_some_and(|i| i.running);

    let uid = card(p)
        .child(field(
            "Unique ID",
            Some("Servers recognise you by this. It comes from a secret key that no server can read."),
            row()
                .w_full()
                .gap(12.0)
                .center_y()
                .child(text(s.me.uid.clone()).font(theme::MONO).color(p.text).selectable(true).grow(1.0).shrink())
                .child(
                    button("identity/copy-uid", if s.uid_copied { "Copied" } else { "Copy" }, Kind::Secondary, p)
                        .on_press(|s: &mut State, tx: &mut Tx| {
                            tx.copy(s.me.uid.clone());
                            s.uid_copied = true;
                        }),
                ),
            p,
        ))
        .child(field(
            "Security level",
            Some("Each level doubles the work needed to make an identity like yours, so servers can require a minimum to keep out throwaway accounts."),
            text(format!("{level}")).font(theme::HERO).color(p.text),
            p,
        ));

    let target_stepper = stepper(
        "identity/target",
        format!("Level {target}"),
        step_button("identity/target-down", "−", p)
            .disabled(running)
            .on_press(|s: &mut State| s.nudge_target_level(-1)),
        step_button("identity/target-up", "+", p).disabled(running).on_press(|s: &mut State| s.nudge_target_level(1)),
        p,
    );
    let action = if running {
        button("identity/stop", "Stop", Kind::Secondary, p).on_press(|s: &mut State| s.stop_improving())
    } else {
        button("identity/start", "Start improving", Kind::Primary, p)
            .disabled(level >= fireside_core::MAX_SECURITY_LEVEL)
            .on_press(|s: &mut State| s.start_improving())
    };
    let mut improve = card(p).child(field(
        "Improve to",
        Some("Searches in the background on all but one CPU core until it reaches the target. You can keep using Fireside, stop any time, and pick up where you left off later. Progress is saved as soon as a better level turns up."),
        row().gap(12.0).center_y().child(target_stepper).child(action),
        p,
    ));
    if let Some(status) = &s.improve {
        let line = if status.running {
            let eta = status.expected_secs.map_or("working out the speed…".to_owned(), |secs| {
                format!("{} on average to reach level {}", about(secs), status.target)
            });
            format!("{} hashes/s · {} tried · {eta}", si(status.rate), si(status.tried as f64))
        } else if status.finished == Some(true) {
            format!("Done. Your identity is now level {level}.")
        } else {
            format!("Stopped at level {level}. Start again to carry on from here.")
        };
        let mut row_ = row().w_full().gap(10.0).center_y();
        if status.running {
            row_ = row_.child(el().size(8.0, 8.0).radius(4.0).fill(p.live));
        }
        improve = improve.child(row_.child(text(line).font(theme::LABEL).color(p.muted).grow(1.0).shrink().wrap()));
    }
    col().w_full().gap(16.0).child(uid).child(improve).child(identity_list(s, p))
}

/// Every identity on this device: the one in use, then the ones you can switch to.
fn identity_list(s: &State, p: &Palette) -> El {
    let ids = &s.identities;
    let mut list = col().w_full().child(identity_row(s, &s.me, true, p));
    for saved in &ids.saved {
        list = list.child(widgets::separator(p)).child(identity_row(s, saved, false, p));
    }

    let mut actions = row().gap(8.0).child(
        button("identities/new", "New identity", Kind::Secondary, p).on_press(|s: &mut State| s.create_identity()),
    );
    actions = actions.child(
        button("identities/import-file", "Import file…", Kind::Secondary, p)
            .on_press(|s: &mut State, tx: &mut Tx| s.import_identity_file(tx)),
    );
    if ids.import.is_none() {
        actions = actions.child(
            button("identities/paste", "Paste export key", Kind::Ghost, p)
                .on_press(|s: &mut State| s.open_identity_import()),
        );
    }

    let mut c = card(p)
        .child(field(
            "Identities",
            Some("Each identity has its own UID, nickname, picture and security level. Switching signs you in again on every server. An export key is the identity itself: anyone holding it can sign in as you, so keep it somewhere safe, like a password manager."),
            list,
            p,
        ))
        .child(actions);
    if let Some(edit) = &ids.import {
        c = c.child(
            row()
                .w_full()
                .gap(8.0)
                .child(
                    input(edit, "identities/import-input", "Export key", "fireside-identity:v1:…", p)
                        .grow(1.0)
                        .on_edit(|s: &mut State| s.identities.import.get_or_insert_with(|| rune::TextEdit::new("")))
                        .on_submit(|s: &mut State, _| s.submit_identity_import()),
                )
                .child(
                    button("identities/import", "Import", Kind::Primary, p)
                        .h(40.0)
                        .disabled(edit.text.trim().is_empty())
                        .on_press(|s: &mut State| s.submit_identity_import()),
                )
                .child(
                    button("identities/import-cancel", "Cancel", Kind::Ghost, p)
                        .h(40.0)
                        .on_press(|s: &mut State| s.cancel_identity_import()),
                ),
        );
    }
    if let Some(why) = &ids.import_error {
        c = c.child(text(why.clone()).font(theme::LABEL).color(p.danger).w_full().wrap());
    } else if let Some(notice) = &ids.notice {
        c = c.child(text(notice.clone()).font(theme::LABEL).color(p.muted).w_full().wrap());
    } else if let Some((nickname, copied)) = &ids.copied
        && let Some(outcome) = &copied.outcome
    {
        let stays = if cfg!(target_arch = "wasm32") {
            "It stays on the clipboard until you copy something else."
        } else {
            "Fireside clears it from the clipboard in two minutes."
        };
        let (what, color) = match outcome {
            Ok(()) => (format!("Copied the export key for {nickname}. {stays}"), p.muted),
            Err(why) => (why.clone(), p.danger),
        };
        c = c.child(text(what).key("identities/copied").font(theme::LABEL).color(color).w_full().wrap());
    }
    c
}

fn identity_row(s: &State, id: &fireside_core::IdentitySummary, active: bool, p: &Palette) -> El {
    let uid = id.uid.clone();
    let short: String = id.uid.chars().take(8).collect();
    let confirming = !active && s.identities.confirm_delete.as_deref() == Some(id.uid.as_str());
    let info = col()
        .grow(1.0)
        .shrink()
        .gap(2.0)
        .child(text(id.nickname.clone()).font(theme::TITLE).color(p.text).single_line())
        .child(text(format!("Level {} · {short}", id.security_level)).font(theme::LABEL).color(p.muted).single_line());
    let key = format!("identities/{}", id.uid);
    let export_key = format!("{key}/export");
    let export = {
        let (uid, anchor) = (uid.clone(), export_key.clone());
        button(&export_key, "Export", Kind::Secondary, p)
            .on_press(move |s: &mut State, tx: &mut Tx| s.identity_export_menu(uid.clone(), anchor.clone(), tx))
    };
    let mut buttons = row().gap(8.0).center_y();
    if active {
        buttons = buttons
            // A status, not a button: no fill or border to press.
            .child(
                row()
                    .gap(6.0)
                    .center_y()
                    .pr(6.0)
                    .child(el().size(8.0, 8.0).radius(4.0).fill(p.live))
                    .child(text("In use").font(theme::LABEL).color(p.muted).single_line()),
            )
            .child(export);
    } else if confirming {
        let (yes, no) = (uid.clone(), format!("{key}/delete-cancel"));
        buttons = buttons
            .child(
                button(&format!("{key}/delete-confirm"), "Delete", Kind::Danger, p)
                    .on_press(move |s: &mut State| s.delete_identity(&yes)),
            )
            .child(button(&no, "Cancel", Kind::Ghost, p).on_press(|s: &mut State| s.cancel_delete_identity()));
    } else {
        let (use_uid, delete_uid) = (uid.clone(), uid.clone());
        buttons = buttons
            .child(
                button(&format!("{key}/use"), "Use", Kind::Primary, p)
                    .on_press(move |s: &mut State| s.switch_identity(&use_uid)),
            )
            .child(export)
            .child(
                button(&format!("{key}/delete"), "Delete", Kind::Ghost, p)
                    .on_press(move |s: &mut State| s.ask_delete_identity(&delete_uid)),
            );
    }
    let line = row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(picture(s, id.avatar, &id.nickname, &id.uid, 36.0, false, p))
        .child(info)
        .child(buttons);
    let mut c = col().key(key).w_full().py(10.0).gap(8.0).child(line);
    if confirming {
        c = c.child(
            text(format!(
                "Delete {} and its direct messages from this device? Unless you've exported it, it's gone for good, and servers will never recognise you as {} again.",
                id.nickname, id.nickname
            ))
            .font(theme::LABEL)
            .color(p.danger)
            .w_full()
            .wrap(),
        );
    }
    c
}

fn voice(s: &State, window_width: f32, p: &Palette) -> El {
    let half = |child: El| col().w(0.0).grow(1.0).shrink().child(child);
    let devices = row()
        .w_full()
        .gap(16.0)
        .child(half(field(
            "Microphone",
            None,
            dropdown(INPUT_MENU, &s.chosen_device_label(true), p)
                .on_press(|s: &mut State, tx: &mut Tx| s.device_menu(true, INPUT_MENU, tx)),
            p,
        )))
        .child(half(field(
            "Speaker",
            None,
            dropdown(OUTPUT_MENU, &s.chosen_device_label(false), p)
                .on_press(|s: &mut State, tx: &mut Tx| s.device_menu(false, OUTPUT_MENU, tx)),
            p,
        )));
    let volumes = row()
        .w_full()
        .gap(16.0)
        .child(half(slider(
            "voice/input-volume",
            "Microphone volume",
            s.settings.input_volume,
            2.0,
            |s, v, done| {
                s.set_volume(true, v);
                if done {
                    s.commit_volume()
                }
            },
            p,
        )))
        .child(half(slider(
            "voice/output-volume",
            "Speaker volume",
            s.settings.output_volume,
            2.0,
            |s, v, done| {
                s.set_volume(false, v);
                if done {
                    s.commit_volume()
                }
            },
            p,
        )));

    let mode = s.settings.voice_mode;
    let modes = segments(
        vec![
            segment("voice/mode-va".into(), "Voice activity", mode == VoiceMode::VoiceActivity, p)
                .on_press(|s: &mut State| s.set_voice_mode(VoiceMode::VoiceActivity)),
            segment("voice/mode-ptt".into(), "Push to talk", mode == VoiceMode::PushToTalk, p)
                .on_press(|s: &mut State| s.set_voice_mode(VoiceMode::PushToTalk)),
        ],
        p,
    );
    let mut c = card(p).child(devices).child(volumes).child(cleanup(s, p)).child(field("Input mode", None, modes, p));
    c = match mode {
        VoiceMode::VoiceActivity => c.child(field(
            "Sensitivity",
            Some("Your microphone transmits when it's louder than this. Lower picks up quieter speech, and more background noise."),
            stepper(
                "voice/threshold",
                format!("{:.0} dB", s.settings.voice_activity_threshold),
                step_button("voice/threshold-down", "−", p).on_press(|s: &mut State| s.nudge_threshold(-5.0)),
                step_button("voice/threshold-up", "+", p).on_press(|s: &mut State| s.nudge_threshold(5.0)),
                p,
            ),
            p,
        )),
        VoiceMode::PushToTalk => c.child(push_to_talk_key(s, p)),
    };
    let c = c.child(mic_test(s, window_width, p));
    col().w_full().gap(16.0).child(c).children(fireside_core::video::HARDWARE_VIDEO.then(|| video(s, p)))
}

/// What the graphics card does for video.
fn video(s: &State, p: &Palette) -> El {
    let switch = |toggle: El, hint: &'static str| {
        col().w_full().child(toggle).child(text(hint).font(theme::LABEL).color(p.faint).w_full().wrap())
    };
    let encoding = switch(
        toggle("video/hardware-encoding", "Hardware video encoding", s.settings.hardware_encoding, p)
            .on_press(|s: &mut State| s.toggle_hardware_encoding()),
        "Your graphics card encodes the screens and cameras you share, if it can. That looks better and leaves \
         the processor free. Turn it off if people see your video garbled.",
    );
    let decoding = switch(
        toggle("video/hardware-decoding", "Hardware video decoding", s.settings.hardware_decoding, p)
            .on_press(|s: &mut State| s.toggle_hardware_decoding()),
        "Your graphics card decodes the larger videos you watch, if it can. Turn it off if other people's video looks \
         garbled to you.",
    );
    card(p).child(col().w_full().gap(10.0).child(encoding).child(decoding))
}

/// Noise suppression and echo cancellation.
fn cleanup(s: &State, p: &Palette) -> El {
    let switch = |toggle: El, hint: &str| {
        col().w_full().child(toggle).child(text(hint.to_owned()).font(theme::LABEL).color(p.faint).w_full().wrap())
    };
    let (noise, echo) = if cfg!(target_arch = "wasm32") {
        (
            "Your browser takes out background noise. Turn it off for music.",
            "Your browser takes out what your speakers play. You don't need it with headphones.",
        )
    } else {
        (
            "Takes out background noise. Turn it off for music, which it takes for noise.",
            "Takes out what Fireside plays on your speakers, so people don't hear themselves. You don't need it with headphones.",
        )
    };
    col()
        .w_full()
        .gap(10.0)
        .child(switch(
            toggle("voice/noise-suppression", "Noise suppression", s.settings.noise_suppression, p)
                .on_press(|s: &mut State| s.toggle_noise_suppression()),
            noise,
        ))
        // Browsers only have on and off.
        .children((s.settings.noise_suppression && cfg!(not(target_arch = "wasm32"))).then(|| suppression_level(s, p)))
        .child(switch(
            toggle("voice/echo-cancellation", "Echo cancellation", s.settings.echo_cancellation, p)
                .on_press(|s: &mut State| s.toggle_echo_cancellation()),
            echo,
        ))
}

/// How hard noise is taken out, and whether this computer keeps up with it.
fn suppression_level(s: &State, p: &Palette) -> El {
    let strong = s.settings.strong_noise_suppression;
    let levels = segments(
        vec![
            segment("voice/suppression-standard".into(), "Standard", !strong, p)
                .on_press(|s: &mut State| s.choose_strong_suppression(false)),
            segment("voice/suppression-strong".into(), "Strong", strong, p)
                .on_press(|s: &mut State| s.choose_strong_suppression(true)),
        ],
        p,
    );
    let hint = "Standard suits steady noise, such as a fan, and is light on the computer. Strong takes out more, such as \
                keyboards, but uses more of the processor and holds your voice back a little longer.";
    let stopped = s.strong_stopped.map(|why| {
        row()
            .w_full()
            .gap(12.0)
            .center_y()
            .child(text(why.note()).font(theme::LABEL).color(p.warn).grow(1.0).shrink().wrap())
            .child(
                button("voice/strong-again", "Try Strong again", Kind::Secondary, p)
                    .on_press(|s: &mut State| s.choose_strong_suppression(true)),
            )
    });
    col()
        .w_full()
        .gap(6.0)
        // In a row, so it keeps its size.
        .child(row().w_full().child(levels))
        .child(text(hint).font(theme::LABEL).color(p.faint).w_full().wrap())
        .children(stopped)
}

const INPUT_MENU: &str = "voice/input-device";
const OUTPUT_MENU: &str = "voice/output-device";

/// In push-to-talk mode: the key, with the way to change it on the Keybinds page.
fn push_to_talk_key(s: &State, p: &Palette) -> El {
    let (label, color) = match s.settings.push_to_talk_key.as_deref() {
        Some(key) => (key_label(key), p.text),
        None => ("Not set".to_owned(), p.muted),
    };
    let hint = match s.keybind_errors.get(&Action::PushToTalk) {
        Some(error) => text(error.clone()).font(theme::LABEL).color(p.danger).w_full().wrap(),
        None => text(if cfg!(target_arch = "wasm32") {
            "Hold it to talk while this tab has focus."
        } else {
            "Hold it to talk, even while Fireside is in the background."
        })
        .font(theme::LABEL)
        .color(p.faint)
        .w_full()
        .wrap(),
    };
    col()
        .w_full()
        .gap(6.0)
        .child(text("PUSH-TO-TALK KEY").font(theme::SECTION).color(p.muted))
        .child(row().gap(10.0).center_y().child(key_chip(label, color, false, p)).child(
            button("voice/ptt-keybinds", "Change in Keybinds", Kind::Secondary, p).on_press(
                |s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    s.open_user_settings(UserTab::Keybinds)
                },
            ),
        ))
        .child(hint)
}

fn key_chip(label: String, color: Color, recording: bool, p: &Palette) -> El {
    el().h(36.0)
        .min_w(120.0)
        .px(14.0)
        .center()
        .radius(8.0)
        .fill(p.chrome)
        .border(1.0, if recording { p.accent } else { p.chrome })
        .child(text(label).font(theme::TITLE).color(color).single_line())
}

fn keybinds(s: &State, p: &Palette) -> El {
    let mut c = card(p).gap(0.0);
    for (i, action) in Action::ALL.into_iter().enumerate() {
        if i > 0 {
            c = c.child(el().w_full().h(1.0).my(14.0).fill(p.separator));
        }
        c = c.child(keybind_row(s, action, p));
    }
    col().w_full().gap(12.0).child(text(KEYBINDS_HELP).font(theme::LABEL).color(p.faint).w_full().wrap()).child(c)
}

fn keybind_row(s: &State, action: Action, p: &Palette) -> El {
    let recording = s.recording == Some(action);
    let key = action.key(&s.settings);
    let (label, color) = match (recording, key) {
        (true, _) => ("Press a key…".to_owned(), p.muted),
        (false, Some(key)) => (key_label(key), p.text),
        (false, None) => ("Not set".to_owned(), p.faint),
    };
    let id = action.id();
    let mut buttons = row().gap(8.0).center_y();
    buttons = if recording {
        buttons.child(
            button(&format!("keybinds/{id}/cancel"), "Cancel", Kind::Secondary, p)
                .on_press(|s: &mut State| s.cancel_keybind_recording()),
        )
    } else {
        buttons.child(
            button(
                &format!("keybinds/{id}/change"),
                if key.is_some() { "Change" } else { "Set key" },
                Kind::Secondary,
                p,
            )
            .on_press(move |s: &mut State| s.record_keybind(action)),
        )
    };
    if key.is_some() && !recording {
        buttons = buttons.child(
            button(&format!("keybinds/{id}/clear"), "Clear", Kind::Ghost, p)
                .on_press(move |s: &mut State| s.clear_keybind(action)),
        );
    }
    let mut hint = action.hint().to_owned();
    if action == Action::PushToTalk && s.settings.voice_mode != VoiceMode::PushToTalk {
        hint.push_str(" You're using voice activity right now.");
    }
    let note = match s.keybind_errors.get(&action) {
        Some(error) => text(error.clone()).font(theme::LABEL).color(p.danger).w_full().wrap(),
        None if recording => text("Press the keys to use. Esc cancels.").font(theme::LABEL).color(p.faint),
        None => text(hint).font(theme::LABEL).color(p.faint).w_full().wrap(),
    };
    col().w_full().gap(8.0).child(
        row()
            .w_full()
            .gap(16.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .gap(4.0)
                    .child(text(action.label().to_owned()).font(theme::TITLE).color(p.text))
                    .child(note),
            )
            // Fixed widths so the keys and buttons line up from row to row.
            .child(key_chip(label, color, recording, p).w(200.0))
            .child(buttons.w(190.0)),
    )
}

/// Height of the microphone test graph.
const GRAPH_H: f32 = 120.0;

fn db_to_y(db: f32) -> f32 {
    GRAPH_H * (1.0 - ((db - MIC_FLOOR_DB) / -MIC_FLOOR_DB).clamp(0.0, 1.0))
}

fn y_to_db(y: f32, h: f32) -> f32 {
    MIC_FLOOR_DB * (y / h.max(1.0)).clamp(0.0, 1.0)
}

/// "Test microphone": the level others would hear (yellow), what it was before noise and echo
/// were taken out (grey), and the voice activity threshold (red, draggable). Testing mutes you
/// everywhere else.
fn mic_test(s: &State, window_width: f32, p: &Palette) -> El {
    let Some(test) = &s.mic_test else {
        let start = button("voice/test-start", "Test microphone", Kind::Secondary, p)
            .on_press(|s: &mut State| s.start_mic_test());
        let mut c = col().w_full().gap(10.0).child(row().child(start));
        if let Some(why) = &s.mic_test_error {
            let why = format!(
                "Couldn't use your microphone: {}. Check that it's plugged in, and that Fireside is allowed to use it.",
                why.trim_end_matches('.')
            );
            c = c.child(text(why).font(theme::LABEL).color(p.danger).w_full().wrap());
        }
        return field(
            "Microphone test",
            Some("See and hear what others would. You're muted on every server while testing, and nothing is sent."),
            c,
            p,
        );
    };
    let levels = &test.levels;
    // Settings content: window minus rail, nav, close column and padding; capped by the page.
    let w = (window_width - 72.0 - 232.0 - 72.0 - 80.0).clamp(280.0, 660.0) - 36.0;
    let threshold = s.settings.voice_activity_threshold;
    let va = s.settings.voice_mode == VoiceMode::VoiceActivity;
    let mut shape = Shape::new();
    if va {
        let y = db_to_y(threshold);
        shape = shape.line([0.0, y], [w, y], 2.0, LineCap::Butt, p.danger);
    }
    if levels.len() >= 2 {
        let dx = w / (mic_test::SAMPLES - 1) as f32;
        let start = w - dx * (levels.len() - 1) as f32;
        let line = |level: fn(&Level) -> f32| -> Vec<[f32; 2]> {
            levels.iter().enumerate().map(|(i, l)| [start + dx * i as f32, db_to_y(level(l))]).collect()
        };
        if RAW_LEVEL {
            shape = shape.stroke(line(|l| l.raw_db), 1.5, p.faint);
        }
        shape = shape.stroke(line(|l| l.db), 2.5, p.warn);
    }
    let mut graph = el()
        .key("voice/test-graph")
        .size(w, GRAPH_H)
        .radius(8.0)
        .fill(p.chrome)
        .border(1.0, p.separator)
        .clip_rounded(8.0)
        .shape(shape);
    if va {
        graph = graph.help("Drag to move the red line: you transmit when the yellow line is above it").on_drag(
            |s: &mut State, d: &mut Drag, _: &mut Tx| {
                s.set_threshold(y_to_db(d.y, d.h));
                if d.phase == Phase::Up {
                    s.commit_threshold();
                }
            },
        );
    }
    let key = |color: Color, label: &str| {
        row()
            .gap(6.0)
            .center_y()
            .child(el().size(12.0, 3.0).radius(1.5).fill(color))
            .child(text(label.to_owned()).font(theme::LABEL).color(p.muted).single_line())
    };
    let mut keys = row().w_full().flex_wrap().gap(16.0).child(key(p.warn, "What others hear"));
    if RAW_LEVEL {
        keys = keys.child(key(p.faint, "Your microphone"));
    }

    let latest = levels.back().map_or(MIC_FLOOR_DB, |l| l.db);
    let open = va && latest >= threshold;
    let (status, color) = if levels.is_empty() {
        ("Waiting for your microphone…".to_owned(), p.muted)
    } else if test.is_silent() {
        let who = if cfg!(target_arch = "wasm32") { "your browser and system let" } else { "your system lets" };
        (
            format!("Your microphone is completely silent. Check that it isn't muted, and that {who} Fireside use it."),
            p.danger,
        )
    } else if !va {
        (format!("{latest:.0} dB. In push-to-talk you transmit while holding the key, whatever the level."), p.muted)
    } else if open {
        (format!("{latest:.0} dB · this would transmit"), p.muted)
    } else {
        (format!("{latest:.0} dB · below the {threshold:.0} dB threshold"), p.muted)
    };
    let status_row = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(el().size(8.0, 8.0).radius(4.0).fill(if open { p.live } else { p.faint }))
        .child(text(status).font(theme::LABEL).color(color).grow(1.0).shrink().wrap())
        .child(button("voice/test-stop", "Stop test", Kind::Secondary, p).on_press(|s: &mut State| s.stop_mic_test()));
    let hear = col()
        .w_full()
        .child(
            toggle("voice/test-hear", "Hear yourself", test.hear, p)
                .on_press(|s: &mut State| s.toggle_hear_microphone()),
        )
        .child(
            text("Plays it on your speakers a moment later. Use headphones, or your microphone may pick itself up and howl.")
                .font(theme::LABEL)
                .color(p.faint)
                .w_full()
                .wrap(),
        );
    field(
        "Microphone test",
        Some("You're muted on every server while this runs, and nothing is sent."),
        col().w_full().gap(10.0).child(graph).child(keys).child(status_row).child(hear),
        p,
    )
}

/// Whether the level before processing is worth showing: a browser only gives it afterwards.
const RAW_LEVEL: bool = !cfg!(target_arch = "wasm32");

fn updates(s: &State, p: &Palette) -> El {
    let status = match &s.update {
        None => "Not checked yet.".to_owned(),
        Some(UpdateEvent::Checking) => "Checking…".to_owned(),
        Some(UpdateEvent::UpToDate) => "You're on the latest version.".to_owned(),
        Some(UpdateEvent::Available { version, .. }) => format!("Fireside {version} is available."),
        Some(UpdateEvent::Installing { version }) => format!("Downloading Fireside {version}…"),
        Some(UpdateEvent::Installed { version }) => format!("Fireside {version} is installed. Restart to use it."),
        Some(UpdateEvent::Failed(reason)) => format!("The last check failed: {reason}"),
        Some(UpdateEvent::InstallFailed(reason)) => format!("The update couldn't be installed: {reason}"),
    };
    let mut actions = row().gap(8.0);
    match &s.update {
        Some(UpdateEvent::Available { page_url, .. }) => {
            let url = page_url.clone();
            actions = actions
                .child(
                    button("updates/install", "Download and install", Kind::Primary, p)
                        .on_press(|s: &mut State| s.install_update()),
                )
                .child(
                    button("updates/notes", "What's new", Kind::Ghost, p)
                        .on_press(move |_: &mut State, tx: &mut Tx| widgets::open_url(tx, &url)),
                );
        }
        Some(UpdateEvent::InstallFailed(_)) => {
            actions = actions
                .child(
                    button("updates/install", "Try again", Kind::Primary, p)
                        .on_press(|s: &mut State| s.install_update()),
                )
                .child(
                    button("updates/check", "Check now", Kind::Ghost, p).on_press(|s: &mut State| s.check_for_update()),
                );
        }
        Some(UpdateEvent::Installed { .. }) => {
            actions = actions.child(
                button("updates/restart", "Restart now", Kind::Primary, p)
                    .on_press(|s: &mut State| s.restart_for_update()),
            );
        }
        _ => {
            actions = actions.child(
                button("updates/check", "Check now", Kind::Secondary, p)
                    .disabled(matches!(s.update, Some(UpdateEvent::Checking | UpdateEvent::Installing { .. })))
                    .on_press(|s: &mut State| s.check_for_update()),
            );
        }
    }
    card(p)
        .child(field("Version", None, text(format!("Fireside {CURRENT_VERSION}")).font(theme::TITLE).color(p.text), p))
        .child(text(status).font(theme::BODY).color(p.muted).w_full().wrap())
        .child(actions)
        .child(widgets::separator(p))
        .child(
            toggle("updates/auto", "Check for updates automatically (at startup and every hour)", s.settings.auto_update_check, p)
                .on_press(|s: &mut State| {
                    let on = !s.settings.auto_update_check;
                    s.set_auto_update(on)
                }),
        )
        .child(
            text("Releases come from github.com/CubityFirst/fireside and are checked against their published SHA-256 before installing.")
                .font(theme::LABEL)
                .color(p.faint)
                .w_full()
                .wrap(),
        )
        .child(spacer())
}

#[cfg(test)]
mod tests {
    use fireside_core::{Command, CoreHandle};
    use rune::{Env, Runtime};

    use super::*;

    #[test]
    fn a_failed_install_says_so_and_can_be_tried_again() {
        let mut s = crate::offline_state();
        crate::demo(&mut s);
        let (core, mut commands) = CoreHandle::detached();
        s.core = Some(core);
        s.update = Some(UpdateEvent::InstallFailed("disk full".into()));
        s.open_user_settings(UserTab::Updates);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(!rt.find_all_by_role("text", "The update couldn't be installed: disk full").is_empty());
        rt.click("updates/install");
        assert!(std::iter::from_fn(|| commands.try_recv().ok()).any(|c| matches!(c, Command::InstallUpdate)));
    }
}
