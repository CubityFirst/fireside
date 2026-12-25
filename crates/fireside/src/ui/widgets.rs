//! Small building blocks shared by every page.

use fireside_proto::{ImageHash, Presence, UserInfo, VoiceState};
use rune::{Color, Drag, El, Icon, Phase, SurfaceFit, Tx, col, el, icon, row, spacer, text, text_input};

use crate::icons;
use crate::state::State;
use crate::theme::{self, Palette};

pub fn initials(name: &str) -> String {
    let mut out: String = name.split_whitespace().filter_map(|w| w.chars().next()).take(2).collect();
    if out.is_empty() {
        out = name.chars().take(1).collect();
    }
    out.to_uppercase()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Primary,
    Secondary,
    Danger,
    Ghost,
}

pub fn button(key: &str, label: &str, kind: Kind, p: &Palette) -> El {
    let (fill, hover, color) = match kind {
        Kind::Primary => (p.accent, p.accent_hover, p.on_accent),
        Kind::Secondary => (p.raised, p.selected, p.text),
        Kind::Danger => (Color::TRANSPARENT, p.hover, p.danger),
        Kind::Ghost => (Color::TRANSPARENT, p.hover, p.muted),
    };
    let mut b = el()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .h(32.0)
        .px(14.0)
        .center()
        .radius(8.0)
        .fill(fill)
        .hover_fill(hover)
        .child(text(label.to_owned()).font(theme::LABEL).color(color).single_line());
    if kind == Kind::Danger {
        b = b.border(1.0, p.danger);
    }
    b
}

#[cfg(not(target_arch = "wasm32"))]
/// An icon and a word, sharing a row equally with its siblings (the voice
/// panel's Camera and Screen buttons).
pub fn wide_button(key: &str, glyph: &'static Icon, label: &str, help: &str, color: Color, p: &Palette) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(help.to_owned())
        .help(help.to_owned())
        .grow(1.0)
        .h(32.0)
        .gap(6.0)
        .center()
        .radius(8.0)
        .fill(p.raised)
        .hover_fill(p.selected)
        .child(icon(glyph, 18.0).color(color))
        .child(text(label.to_owned()).font(theme::LABEL).color(color).single_line())
}

/// A square icon button. `active` tints it (e.g. a muted microphone).
pub fn icon_button(key: &str, glyph: &'static Icon, help: &str, color: Color, p: &Palette) -> El {
    el().key(key.to_owned())
        .role("button")
        .label(help.to_owned())
        .help(help.to_owned())
        .size(32.0, 32.0)
        .center()
        .radius(8.0)
        .hover_fill(p.hover)
        .child(icon(glyph, 20.0).color(color))
}

pub fn separator(p: &Palette) -> El {
    el().w_full().h(1.0).fill(p.separator)
}

pub fn section(label: &str, p: &Palette) -> El {
    text(label.to_uppercase()).font(theme::SECTION).color(p.faint).pt(14.0).pb(4.0).px(8.0)
}

/// A button in a message box, `open` while what it opens is.
pub fn compose_button(key: &str, label: &str, width: f32, open: bool, enabled: bool, child: El, p: &Palette) -> El {
    el().key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .help(label.to_owned())
        .size(width, 34.0)
        .center()
        .radius(8.0)
        .fill(if open { p.selected } else { Color::TRANSPARENT })
        .hover_fill(p.hover)
        .layer_opacity(if enabled { 1.0 } else { 0.4 })
        .child(child)
}

/// A transparent layer behind the popover on `anchor`, for closing it on an outside press.
pub fn scrim(key: &str, anchor: impl Into<String>) -> El {
    el().key(key.to_owned()).size(8000.0, 8000.0).anchored_backdrop(anchor.into())
}

/// A labelled block on a settings page.
pub fn field(title: &str, hint: Option<&str>, control: El, p: &Palette) -> El {
    let mut c = col().w_full().gap(6.0).child(text(title.to_uppercase()).font(theme::SECTION).color(p.muted));
    // In a row, so compact controls (steppers, segments) keep their size; `w_full` ones still fill.
    c = c.child(row().w_full().child(control));
    if let Some(hint) = hint {
        c = c.child(text(hint.to_owned()).font(theme::LABEL).color(p.faint).w_full().wrap());
    }
    c
}

/// Small print, over as many lines as it takes.
pub fn hint(what: impl Into<String>, p: &Palette) -> El {
    text(what.into()).font(theme::LABEL).color(p.faint).w_full().wrap()
}

/// A single-line text field styled for this app.
pub fn input(edit: &rune::TextEdit, key: &str, label: &str, placeholder: &str, p: &Palette) -> El {
    growing_input(edit, key, label, placeholder, p).h(40.0)
}

/// The same for `auto_grow`, which gives it its height.
pub fn growing_input(edit: &rune::TextEdit, key: &str, label: &str, placeholder: &str, p: &Palette) -> El {
    text_input(edit, theme::BODY)
        .key(key.to_owned())
        .label(label.to_owned())
        .placeholder(placeholder.to_owned(), p.faint)
        .color(p.text)
        .w_full()
        .padding(10.0)
        .radius(8.0)
        .fill(p.chrome)
}

/// The track and knob of an on/off switch.
pub fn switch(on: bool, p: &Palette) -> El {
    el().size(38.0, 22.0)
        .radius(11.0)
        .fill(if on { p.accent } else { p.raised })
        .child(el().size(16.0, 16.0).radius(8.0).fill(p.text).absolute(if on { 19.0 } else { 3.0 }, 3.0))
}

/// An on/off switch with a label to its left.
pub fn toggle(key: &str, label: &str, on: bool, p: &Palette) -> El {
    let track = switch(on, p);
    row()
        .key(key.to_owned())
        .role("switch")
        .label(label.to_owned())
        .checked(on)
        .w_full()
        .h(36.0)
        .gap(12.0)
        .center_y()
        .child(text(label.to_owned()).font(theme::BODY).color(p.text).grow(1.0).shrink().wrap())
        .child(track)
}

/// One option of a segmented control.
pub fn segment(key: String, label: &str, selected: bool, p: &Palette) -> El {
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .h(30.0)
        .px(12.0)
        .center()
        .radius(6.0)
        .fill(if selected { p.raised } else { Color::TRANSPARENT })
        .hover_fill(if selected { p.raised } else { p.hover })
        .child(text(label.to_owned()).font(theme::LABEL).color(if selected { p.text } else { p.muted }).single_line())
}

pub fn segments(children: Vec<El>, p: &Palette) -> El {
    row().gap(2.0).padding(3.0).radius(8.0).fill(p.chrome).children(children)
}

/// A select-style button showing the current choice; pressing it opens a menu anchored to `key`.
pub fn dropdown(key: &str, value: &str, p: &Palette) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .h(40.0)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .radius(8.0)
        .fill(p.chrome)
        .hover_fill(p.hover)
        .child(text(value.to_owned()).font(theme::BODY).color(p.text).grow(1.0).truncate_fade())
        .child(icon(&icons::CHEVRON_DOWN, 18.0).color(p.muted))
}

/// A slider's line, filled up to `fraction` of it, and its knob.
pub fn slider_track(fraction: f32, p: &Palette) -> El {
    row()
        .w_full()
        .h(4.0)
        .center_y()
        .child(el().grow(fraction).h(4.0).radius(2.0).fill(p.accent))
        .child(el().size(14.0, 14.0).radius(7.0).fill(p.text))
        .child(el().grow(1.0 - fraction).h(4.0).radius(2.0).fill(p.raised))
}

/// A labelled horizontal slider for `value` in `0.0..=max`, with its percentage on the right.
/// `on_change(state, value, done)` runs while dragging; `done` is set when the drag ends.
pub fn slider(key: &str, title: &str, value: f32, max: f32, on_change: fn(&mut State, f32, bool), p: &Palette) -> El {
    let fraction = (value / max).clamp(0.0, 1.0);
    let control = row().key(key.to_owned()).w_full().h(24.0).center_y().child(slider_track(fraction, p)).on_drag(
        move |s: &mut State, d: &mut Drag, _: &mut Tx| {
            on_change(s, max * (d.x / d.w.max(1.0)).clamp(0.0, 1.0), d.phase == Phase::Up);
        },
    );
    col()
        .w_full()
        .gap(6.0)
        .child(
            row()
                .w_full()
                .child(text(title.to_uppercase()).font(theme::SECTION).color(p.muted))
                .child(spacer())
                .child(text(format!("{:.0}%", value * 100.0)).font(theme::LABEL).color(p.muted)),
        )
        .child(control)
}

/// `[ - ]  value  [ + ]`
pub fn stepper(key: &str, value: String, minus: El, plus: El, p: &Palette) -> El {
    row()
        .key(key.to_owned())
        .gap(4.0)
        .center_y()
        .padding(3.0)
        .radius(8.0)
        .fill(p.chrome)
        .child(minus)
        .child(text(value).font(theme::TITLE).color(p.text).min_w(64.0).center())
        .child(plus)
}

pub fn step_button(key: &str, label: &str, p: &Palette) -> El {
    el().key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .size(28.0, 28.0)
        .center()
        .radius(6.0)
        .hover_fill(p.hover)
        .child(text(label.to_owned()).font(theme::TITLE).color(p.muted))
}

/// A round picture (avatar or icon) with an initials fallback. `ring` draws the speaking
/// indicator around it.
pub fn picture(s: &State, hash: Option<ImageHash>, name: &str, seed: &str, size: f32, ring: bool, p: &Palette) -> El {
    let radius = size / 2.0;
    let base = el().size(size, size).radius(radius).center();
    let base = match s.image(hash) {
        Some(image) => base.fill(p.surface).pixels_fit(image.pixels(), SurfaceFit::Fill).clip_rounded(radius),
        None => {
            let hue = seed.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) % 360;
            base.fill(rune::oklch(0.60, 0.10, hue as f32)).child(
                text(initials(name))
                    .font(match size {
                        s if s >= 64.0 => theme::HERO,
                        s if s >= 28.0 => theme::LABEL,
                        _ => theme::SECTION,
                    })
                    .color(rune::oklch(0.98, 0.0, 0.0)),
            )
        }
    };
    if ring { base.outline(2.0, 2.0, p.live) } else { base }
}

pub fn user_picture(s: &State, u: &UserInfo, size: f32, speaking: bool, p: &Palette) -> El {
    picture(s, u.avatar, &u.nickname, &u.uid, size, speaking, p)
}

/// The colour of a status: green online, amber away, red do not disturb, grey invisible.
pub fn presence_color(presence: Presence, p: &Palette) -> Color {
    match presence {
        Presence::Online => p.live,
        Presence::Away => p.warn,
        Presence::DoNotDisturb => p.danger,
        Presence::Invisible => p.faint,
    }
}

/// What a status dot says in words: "Idle" for someone away because their devices are.
pub fn presence_words(u: &UserInfo) -> &'static str {
    match u.shown_presence() {
        Presence::Away if u.presence == Presence::Online => "Idle",
        p => p.label(),
    }
}

/// A status dot `dot` across, ringed in `bezel` (the colour behind the picture it sits on) so it
/// stands off the picture. Each status has its own shape as well as its colour: a full dot, a
/// crescent moon, a bar, and a hollow ring for invisible (and offline).
pub fn presence_dot(presence: Presence, dot: f32, bezel: Color, p: &Palette) -> El {
    let ring = if dot >= 10.0 { 3.0 } else { 2.0 };
    let mut mark = el().size(dot, dot).radius(dot / 2.0).fill(presence_color(presence, p)).center();
    mark = match presence {
        Presence::Online => mark,
        // A bite out of the top left makes a moon.
        Presence::Away => {
            let bite = (dot * 0.62).round();
            mark.child(el().size(bite, bite).radius(bite / 2.0).fill(bezel).absolute(-dot * 0.12, -dot * 0.12))
        }
        Presence::DoNotDisturb => {
            mark.child(el().w((dot * 0.6).round()).h((dot * 0.22).round().max(2.0)).radius(1.0).fill(bezel))
        }
        Presence::Invisible => {
            let hole = (dot * 0.44).round();
            mark.child(el().size(hole, hole).radius(hole / 2.0).fill(bezel))
        }
    };
    let outer = dot + 2.0 * ring;
    let base = el().size(outer, outer).radius(outer / 2.0).fill(bezel).center();
    // The moon's bite reaches past the ring onto the picture; clip it to the ring, where it
    // matches the ring's colour. (Clipping to the dot instead leaves a seam along its edge.)
    let base = if presence == Presence::Away { base.clip_rounded(outer / 2.0) } else { base };
    base.child(mark)
}

/// A round picture `size` across with a status dot on its bottom right corner (none for `None`),
/// which says `words` on hover. `bezel` is the colour behind the picture.
pub fn with_presence(picture: El, size: f32, presence: Option<(Presence, &str)>, bezel: Color, p: &Palette) -> El {
    let Some((presence, words)) = presence else { return picture };
    let dot = (size * 0.3).round().clamp(8.0, 16.0);
    let marker = presence_dot(presence, dot, bezel, p).help(words.to_owned()).label(words.to_owned());
    let ring = if dot >= 10.0 { 3.0 } else { 2.0 };
    let at = size - dot - ring;
    el().size(size, size).child(picture).child(marker.absolute(at, at))
}

/// [`user_picture`] with their status dot.
pub fn user_picture_presence(s: &State, u: &UserInfo, size: f32, speaking: bool, bezel: Color, p: &Palette) -> El {
    let presence = Some((u.shown_presence(), presence_words(u)));
    with_presence(user_picture(s, u, size, speaking, p), size, presence, bezel, p)
}

/// Mute and deafen icons to the right of a name. Grey for self-applied, red when a server
/// admin applied it or they lack `SPEAK` in their channel (`may_speak` false).
pub fn voice_badges(v: VoiceState, may_speak: bool, p: &Palette) -> Option<El> {
    let mut badges = row().gap(2.0).center_y();
    let mut any = false;
    if v.server_mute || !may_speak || (v.self_mute && !v.self_deaf && !v.server_deaf) {
        let color = if v.server_mute || !may_speak { p.danger } else { p.faint };
        let help = if v.server_mute {
            "Muted by the server"
        } else if !may_speak {
            "Can't speak in this channel"
        } else {
            "Muted"
        };
        badges = badges.child(icon(&icons::MIC_OFF, 15.0).color(color).help(help));
        any = true;
    }
    if v.self_deaf || v.server_deaf {
        let color = if v.server_deaf { p.danger } else { p.faint };
        let help = if v.server_deaf { "Deafened by the server" } else { "Deafened" };
        badges = badges.child(icon(&icons::HEADSET_OFF, 15.0).color(color).help(help));
        any = true;
    }
    any.then_some(badges)
}

/// "12.3 M"-style number.
pub fn si(n: f64) -> String {
    match n {
        n if n >= 1e12 => format!("{:.1} T", n / 1e12),
        n if n >= 1e9 => format!("{:.1} G", n / 1e9),
        n if n >= 1e6 => format!("{:.1} M", n / 1e6),
        n if n >= 1e3 => format!("{:.1} k", n / 1e3),
        n => format!("{n:.0}"),
    }
}

/// "about 3 minutes"-style duration.
pub fn about(secs: f64) -> String {
    let (n, unit) = match secs {
        s if s < 90.0 => return "under a minute or two".into(),
        s if s < 5400.0 => (s / 60.0, "minute"),
        s if s < 172_800.0 => (s / 3600.0, "hour"),
        s if s < 5_184_000.0 => (s / 86_400.0, "day"),
        s if s < 63_072_000.0 => (s / 2_592_000.0, "month"),
        s => (s / 31_536_000.0, "year"),
    };
    let n = n.round().max(1.0) as u64;
    format!("about {n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// Opens a URL, logging failures.
pub fn open_url(tx: &mut Tx, url: &str) {
    if let Err(e) = tx.open_url(url) {
        tracing::warn!("couldn't open {url}: {e:?}");
    }
}

/// A red pill with an unread mention count, like Discord's (99+ past 99).
pub fn ping_badge(count: u32, p: &Palette) -> El {
    let label = if count > 99 { "99+".to_owned() } else { count.to_string() };
    el().h(16.0)
        .min_w(16.0)
        .px(4.0)
        .radius(8.0)
        .center()
        .fill(p.ping)
        .label(if count == 1 { "1 unread mention".to_owned() } else { format!("{count} unread mentions") })
        .child(text(label).font(theme::SECTION).color(p.on_ping).single_line())
}

/// A calendar date like "12 Mar 2026" for a Unix timestamp, in UTC.
pub fn date(unix: i64) -> String {
    jiff::Timestamp::from_second(unix).unwrap_or(jiff::Timestamp::UNIX_EPOCH).strftime("%-d %b %Y").to_string()
}

#[cfg(test)]
mod date_tests {
    use super::date;

    #[test]
    fn dates_are_calendar_days() {
        assert_eq!(date(0), "1 Jan 1970");
        assert_eq!(date(951_782_400), "29 Feb 2000");
        assert_eq!(date(1_709_251_199), "29 Feb 2024");
        assert_eq!(date(1_709_251_200), "1 Mar 2024");
        assert_eq!(date(1_798_675_200), "31 Dec 2026");
        assert_eq!(date(-1), "31 Dec 1969");
    }
}

#[cfg(test)]
mod switch_tests {
    use rune::a11y::{Role, Toggled};
    use rune::{Env, Runtime};

    use crate::state::State;

    /// What a screen reader hears of the switch or checkbox `key`: whether it's on. Every other one
    /// on the page says so too.
    fn on(rt: &Runtime<State>, key: &str) -> Option<Toggled> {
        let tree = rt.accessibility_tree();
        for (_, node) in &tree.nodes {
            let either = matches!(node.role(), Role::Switch | Role::CheckBox);
            assert!(!either || node.toggled().is_some(), "{:?} doesn't say", node.label());
        }
        tree.nodes.iter().find(|(_, n)| n.author_id() == Some(key)).and_then(|(_, n)| n.toggled())
    }

    #[test]
    fn switches_and_checkboxes_say_whether_they_are_on() {
        type Scene = (fn(&mut State), &'static str);
        let scenes: [Scene; 7] = [
            (crate::voice_settings, "voice/noise-suppression"),
            (crate::profile_card, "profile-card/local-mute"),
            (crate::roles, "roles/hoist"),
            (crate::roles, "roles/mentionable"),
            (crate::reply_composer, "chat/replying/ping"),
            (crate::app_edit, "integrations/channel-7"),
            (crate::members_prune, "dialog/prune-roles"),
        ];
        for (scene, key) in scenes {
            let mut s = crate::offline_state();
            scene(&mut s);
            let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 2400.0), Env::new(true, 1.0));
            rt.frame(0.0);
            let before = on(&rt, key);
            rt.click(key);
            rt.frame(1.0);
            let after = on(&rt, key);
            let flipped = [(Toggled::False, Toggled::True), (Toggled::True, Toggled::False)];
            assert!(before.zip(after).is_some_and(|both| flipped.contains(&both)), "{key}: {before:?}, {after:?}");
        }
    }

    #[test]
    fn a_page_of_members_partly_ticked_is_neither() {
        let mut s = crate::offline_state();
        crate::members_bulk(&mut s);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 2400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(on(&rt, "members/select-page"), Some(Toggled::Mixed));
    }
}

/// The card of a dialog that asks something. Escape and pressing outside it run `close`.
pub fn dialog(key: &str, title: &str, width: f32, close: fn(&mut State), p: &Palette) -> El {
    col()
        .key(key.to_owned())
        .role("dialog")
        .label(title.to_owned())
        .modal_tx(true, move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            close(s)
        })
        .w(width)
        .padding(DIALOG_PADDING)
        .gap(20.0)
        .radius(12.0)
        .fill(p.surface)
        .border(1.0, p.separator)
        .shadow(8.0, 28.0, Color::BLACK.alpha(0.35))
}

pub const DIALOG_PADDING: f32 = 22.0;

/// A [`dialog`] in the middle of the window, with everything else dimmed.
pub fn over_everything(key: &str, dialog: El) -> El {
    dimmed(&format!("{key}/scrim"), 0.5, dialog)
}

/// `child` in the middle of the window, over black that hides `alpha` of everything else.
pub fn dimmed(key: &str, alpha: f32, child: El) -> El {
    el().key(key.to_owned())
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(Color::BLACK.alpha(alpha))
        .center()
        .child(child)
}

/// The panel of a bigger dialog, such as a picker, for [`panel_header`] and what's under it.
pub fn panel(key: &str, title: &str, width: f32, close: fn(&mut State), p: &Palette) -> El {
    col()
        .key(key.to_owned())
        .role("dialog")
        .label(title.to_owned())
        .modal(true, close)
        .w(width)
        .padding(24.0)
        .gap(16.0)
        .radius(14.0)
        .fill(p.sidebar)
        .border(1.0, p.separator)
        .shadow(8.0, 28.0, Color::BLACK.alpha(0.4))
}

/// `key` is the panel's.
pub fn panel_header(key: &str, title: &str, subtitle: El, close: fn(&mut State), p: &Palette) -> El {
    row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(text(title.to_owned()).font(theme::HEADING).color(p.text))
                .child(subtitle.font(theme::LABEL).color(p.muted)),
        )
        .child(icon_button(&format!("{key}/close"), &icons::CLOSE, "Close", p.muted, p).on_press(close))
}

/// A [`panel`] in the middle of the window, with everything else dimmed.
pub fn panel_over_everything(key: &str, panel: El) -> El {
    el().key(format!("{key}/backdrop"))
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .fill(Color::BLACK.alpha(0.55))
        .child(panel)
}

/// A reason that's part of a sentence, as one of its own.
pub fn sentence(why: &str) -> String {
    let mut chars = why.chars();
    let first: String = chars.next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
    format!("{first}{}{}", chars.as_str(), if why.ends_with(['.', '?', '!']) { "" } else { "." })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_read_as_sentences() {
        assert_eq!(sentence("that webhook is gone"), "That webhook is gone.");
        assert_eq!(sentence(""), ".");
    }
}
