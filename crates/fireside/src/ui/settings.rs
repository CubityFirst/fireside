//! User settings: profile, identity, voice and updates.

use fireside_core::UpdateEvent;
use fireside_core::store::VoiceMode;
use fireside_core::update::CURRENT_VERSION;
use rune::{Color, El, ScrollSpec, Tx, col, el, icon, row, spacer, text};

use super::widgets::{
    self, Kind, about, button, field, input, picture, segment, segments, si, step_button, stepper, toggle,
};
use crate::icons;
use crate::state::{State, UserTab};
use crate::theme::{self, Palette};

/// Shared by user and server settings: a nav column, the page, and a close button.
pub(super) fn layout(nav: El, title: &str, content: El, p: &Palette) -> El {
    row()
        .key("settings")
        .w_full()
        .h_full()
        .child(col().w(232.0).h_full().fill(p.sidebar).px(10.0).py(16.0).gap(2.0).child(nav))
        .child(
            col().grow(1.0).shrink().h_full().fill(p.bg).scroll(ScrollSpec::default()).child(
                row().w_full().px(40.0).py(28.0).gap(24.0).child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .max_w(660.0)
                        .gap(22.0)
                        .child(text(title.to_owned()).font(theme::HERO).color(p.text))
                        .child(content),
                ),
            ),
        )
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
                    .on_press(|s: &mut State| s.close_settings()),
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

pub fn page(s: &State, tab: UserTab, p: &Palette) -> El {
    let tabs = [
        (UserTab::Profile, "Profile"),
        (UserTab::Identity, "Identity"),
        (UserTab::Voice, "Voice"),
        (UserTab::Updates, "Updates"),
    ];
    let mut nav = col().w_full().gap(2.0).child(nav_heading("User settings", p));
    for (t, label) in tabs {
        nav = nav.child(
            nav_item(format!("settings/tab-{label}"), label, t == tab, p)
                .on_press(move |s: &mut State| s.open_user_settings(t)),
        );
    }
    let (title, content) = match tab {
        UserTab::Profile => ("Profile", profile(s, p)),
        UserTab::Identity => ("Identity", identity(s, p)),
        UserTab::Voice => ("Voice", voice(s, p)),
        UserTab::Updates => ("Updates", updates(s, p)),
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
    card(p)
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
        )
}

fn identity(s: &State, p: &Palette) -> El {
    let level = s.me.security_level;
    let target = s.settings.target_security_level.max(level.saturating_add(1)).min(40);
    let running = s.improve.as_ref().is_some_and(|i| i.running);

    let uid = card(p)
        .child(field(
            "Unique ID",
            Some("Servers recognise you by this. It comes from a key that never leaves this device."),
            text(s.me.uid.clone()).font(theme::MONO).color(p.text).selectable(true),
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
            .disabled(level >= 40)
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
    col().w_full().gap(16.0).child(uid).child(improve)
}

fn voice(s: &State, p: &Palette) -> El {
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
    let mut c = card(p).child(field("Input mode", None, modes, p));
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
        VoiceMode::PushToTalk => c.child(field(
            "Push-to-talk key",
            Some("Hold it to talk, even while Fireside is in the background."),
            el().h(36.0).px(14.0).center().radius(8.0).fill(p.chrome).child(
                text(s.settings.push_to_talk_key.clone()).font(theme::TITLE).color(p.text),
            ),
            p,
        )),
    };
    let states = card(p)
        .child(
            toggle("voice/mute", "Mute microphone", s.settings.self_mute || s.settings.self_deaf, p)
                .on_press(|s: &mut State| s.toggle_mute()),
        )
        .child(
            toggle("voice/deafen", "Deafen (mute everyone, and your microphone)", s.settings.self_deaf, p)
                .on_press(|s: &mut State| s.toggle_deafen()),
        );
    col().w_full().gap(16.0).child(c).child(states)
}

fn updates(s: &State, p: &Palette) -> El {
    let status = match &s.update {
        None => "Not checked yet.".to_owned(),
        Some(UpdateEvent::Checking) => "Checking…".to_owned(),
        Some(UpdateEvent::UpToDate) => "You're on the latest version.".to_owned(),
        Some(UpdateEvent::Available { version, .. }) => format!("Fireside {version} is available."),
        Some(UpdateEvent::Installing { version }) => format!("Downloading Fireside {version}…"),
        Some(UpdateEvent::Installed { version }) => format!("Fireside {version} is installed. Restart to use it."),
        Some(UpdateEvent::Failed(reason)) => format!("The last check failed: {reason}"),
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
