//! The dialog that asks before a kick, a ban or lifting one, the ban list in server settings, and
//! what you see once you've been removed yourself. All the text people typed is drawn as it is:
//! no markup, links or pings.

use fireside_proto::bans::{self, Ban, MAX_REASON_CHARS};
use rune::{Color, El, Tx, auto_grow, col, el, icon, row, spacer, text, text_input};

use super::settings::card;
use super::widgets::{Kind, button, date, field, input, picture};
use crate::bans::{Action, Moderation, REASON, Removed};
use crate::icons;
use crate::state::{Server, ServerForm, State, unix_now};
use crate::theme::{self, Palette};

// ---------------------------------------------------------------------------------------------
// The dialog

/// The dialog over everything else, or `None` when nobody's being asked about.
pub fn overlay(s: &State, p: &Palette) -> Option<El> {
    let (d, server) = s.open_moderation_dialog()?;
    let (title, action) = match d.what {
        Action::Kick => (format!("Kick {}?", d.nickname), "Kick"),
        Action::Ban => (format!("Ban {}?", d.nickname), "Ban"),
        Action::Unban => (format!("Unban {}?", d.nickname), "Unban"),
    };
    let refused = server.cant_moderate(d.what, &d.uid);
    let mut body =
        col().w_full().gap(16.0).child(text(consequences(d, server)).font(theme::BODY).color(p.muted).w_full().wrap());
    body = body.child(super::owner::person(s, "moderation/who", d.avatar, &d.nickname, &d.uid, p));
    if d.what != Action::Unban {
        body = body.child(reason_field(s, d.what, p));
    }
    // What you may do can change while this is open.
    if let Some(why) = refused {
        body = body
            .child(text(why).key("moderation/refused").role("status").font(theme::LABEL).color(p.warn).w_full().wrap());
    }
    let kind = if d.what == Action::Unban { Kind::Primary } else { Kind::Danger };
    let blocked = refused.is_some() || s.reason_too_long() > 0;
    let mut confirm = button("moderation/confirm", action, kind, p);
    confirm = if blocked {
        confirm.disabled(true).dim(0.5)
    } else {
        confirm.on_press(|s: &mut State| s.confirm_moderation())
    };
    let buttons = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(spacer())
        .child(button("moderation/cancel", "Cancel", Kind::Ghost, p).on_press(|s: &mut State| s.moderation = None))
        .child(confirm);
    let card = col()
        .key("moderation")
        .role("dialog")
        .label(title.clone())
        .modal_tx(true, |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.moderation = None
        })
        .w(440.0)
        .padding(22.0)
        .gap(20.0)
        .radius(12.0)
        .fill(p.surface)
        .border(1.0, p.separator)
        .shadow(8.0, 28.0, Color::BLACK.alpha(0.35))
        .child(text(title).font(theme::HEADING).color(p.text).w_full().wrap())
        .child(body)
        .child(buttons);
    Some(
        el().key("moderation/scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(Color::BLACK.alpha(0.5))
            .center()
            .child(card),
    )
}

fn consequences(d: &Moderation, server: &Server) -> String {
    match d.what {
        Action::Kick => "They're disconnected on every device they're using. They can come straight back.".to_owned(),
        Action::Ban => "They're disconnected on every device, and this identity can't come back until someone lifts \
                        the ban: not in the app, a browser or over IRC, nor with an invite. Their messages stay."
            .to_owned(),
        Action::Unban => {
            let ban = server.bans.list.iter().find(|b| b.uid == d.uid);
            let held = |id: &i64| ban.is_some_and(|b| b.roles.contains(id));
            let roles: Vec<&str> = server
                .sorted_roles()
                .into_iter()
                .filter(|r| !r.is_everyone() && held(&r.id))
                .map(|r| r.name.as_str())
                .collect();
            match roles.as_slice() {
                [] => "They can join again.".to_owned(),
                [role] => format!("They can join again, with the {role} role they had."),
                many => format!("They can join again, with the roles they had: {}.", many.join(", ")),
            }
        }
    }
}

fn reason_field(s: &State, what: Action, p: &Palette) -> El {
    let hint = match what {
        Action::Ban => "Optional. They see it, and so does anyone who can ban members.",
        _ => "Optional. Only they see it.",
    };
    // Room for a couple of lines, as they'll read it. Line breaks are sent as spaces.
    let edit = auto_grow(
        text_input(&s.moderation_reason, theme::BODY)
            .key(REASON)
            .label("Reason")
            .placeholder("What happened?", p.faint)
            .color(p.text)
            .w_full()
            .padding(10.0)
            .radius(8.0)
            .fill(p.chrome)
            .max_len(MAX_REASON_CHARS + 100)
            .on_edit(|s: &mut State| &mut s.moderation_reason),
        1,
        5,
    );
    let field = field("Reason", Some(hint), edit, p);
    match s.reason_too_long() {
        0 => field,
        over => col().w_full().gap(6.0).child(field).child(
            text(format!("{over} over the {MAX_REASON_CHARS} characters there's room for."))
                .key("moderation/too-long")
                .role("status")
                .font(theme::LABEL)
                .color(p.warn),
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// Server settings → Bans

pub fn page(s: &State, server: &Server, form: &ServerForm, p: &Palette) -> El {
    let bans = &server.bans;
    let note = |what: &str| card(p).child(text(what.to_owned()).font(theme::BODY).color(p.faint).w_full().wrap());
    if !bans.loaded {
        if !bans.failed {
            return note("Loading bans…");
        }
        return note("The ban list couldn't be loaded.").child(row().child(retry(p)));
    }
    if bans.list.is_empty() && !bans.loading && !bans.failed {
        return note("Nobody is banned.").key("bans/empty");
    }
    let search = input(&form.ban_filter, "bans/filter", "Search bans", "Search by name, UID, reason or moderator", p)
        .grow(1.0)
        .on_edit(|s: &mut State| &mut s.form_mut().ban_filter);
    let count = match bans.list.len() {
        _ if bans.loading => "Loading…".to_owned(),
        1 => "1 ban".to_owned(),
        n => format!("{n} bans"),
    };
    let top = row()
        .w_full()
        .gap(14.0)
        .center_y()
        .child(search)
        .child(text(count).font(theme::LABEL).color(p.faint).single_line());
    let mut content = col().w_full().gap(12.0).child(top);
    // Only some of the pages came.
    if bans.failed {
        content = content
            .child(note("Some bans couldn't be loaded, so this list isn't complete.").child(row().child(retry(p))));
    }
    let found = bans.matching(&form.ban_filter.text);
    if found.is_empty() {
        let query = form.ban_filter.text.trim();
        return content.child(note(&format!("No bans match \u{201c}{query}\u{201d}.")));
    }
    let shown = &found[..found.len().min(form.bans_shown)];
    let mut list = card(p).key("bans/list").padding(0.0).gap(0.0);
    for (i, ban) in shown.iter().enumerate() {
        list = list.child(ban_row(s, server, ban, i + 1 == shown.len(), p));
    }
    let content = content.child(list);
    if shown.len() == found.len() {
        return content;
    }
    content.child(
        row()
            .w_full()
            .gap(12.0)
            .center_y()
            .child(
                button("bans/more", "Show more", Kind::Secondary, p)
                    .on_press(|s: &mut State| s.form_mut().show_more_bans()),
            )
            .child(text(format!("Showing {} of {}", shown.len(), found.len())).font(theme::LABEL).color(p.faint)),
    )
}

/// Asks for the whole list again.
fn retry(p: &Palette) -> El {
    button("bans/retry", "Try again", Kind::Secondary, p).on_press(|s: &mut State| {
        if let Some(index) = s.selected {
            s.fetch_bans(index, None);
        }
    })
}

/// Who, why, when and by whom, as far as it's known.
fn ban_row(s: &State, server: &Server, ban: &Ban, last: bool, p: &Palette) -> El {
    let reason = match bans::given(&ban.reason) {
        Some(reason) => text(reason.to_owned()).color(p.text),
        None => text("No reason given").color(p.faint),
    };
    let ago = ban.at.map(|at| super::members::ago(unix_now() - at));
    let how = match (&ago, &ban.by) {
        (Some(ago), Some(by)) => format!("Banned {ago} by {}", by.nickname),
        (Some(ago), None) => format!("Banned {ago}"),
        (None, Some(by)) => format!("Banned by {}", by.nickname),
        (None, None) => "Banned before this server kept track of when and by whom".to_owned(),
    };
    let exact = [ban.at.map(date), ban.by.as_ref().map(|by| format!("by {} ({})", by.nickname, by.uid))];
    let exact: Vec<String> = exact.into_iter().flatten().collect();
    let mut how = text(how).font(theme::LABEL).color(p.faint).w_full().wrap();
    if !exact.is_empty() {
        how = how.help(exact.join(" "));
    }
    let name = row()
        .w_full()
        .gap(10.0)
        .center_y()
        .child(text(ban.nickname.clone()).font(theme::BODY_STRONG).color(p.text).truncate_fade())
        .child(
            text(format!("{}…", ban.uid.chars().take(12).collect::<String>()))
                .font(theme::MONO)
                .color(p.faint)
                .single_line()
                .help(ban.uid.clone()),
        );
    let uid = ban.uid.clone();
    let mut unban = button(&format!("bans/{}/unban", ban.uid), "Unban", Kind::Secondary, p)
        .label(format!("Unban {}", ban.nickname));
    unban = match server.cant_moderate(Action::Unban, &ban.uid) {
        None => unban.on_press(move |s: &mut State, tx: &mut Tx| s.ask_moderation(Action::Unban, &uid, tx)),
        Some(why) => unban.disabled(true).dim(0.5).help(why),
    };
    let mut r = row()
        .key(format!("bans/{}", ban.uid))
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(12.0)
        .center_y()
        .child(picture(s, ban.avatar, &ban.nickname, &ban.uid, 36.0, false, p))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(3.0)
                .child(name)
                .child(reason.font(theme::BODY).w_full().wrap().selectable(true))
                .child(how),
        )
        .child(unban);
    if !last {
        r = r.border_sides([0.0, 0.0, 1.0, 0.0], p.separator);
    }
    r
}

// ---------------------------------------------------------------------------------------------
// Being removed

/// In the chat's place once you've been kicked or banned.
pub fn removed(server: &Server, removed: &Removed, p: &Palette) -> El {
    let id = server.bookmark.id;
    let title = format!("You were {} from {}", removed.how(), server.bookmark.name);
    let what = if removed.banned {
        "You can't come back with this identity until someone there lifts the ban."
    } else {
        "You can come back whenever you like."
    };
    let why = match &removed.reason {
        Some(reason) => text(reason.clone()).color(p.text).selectable(true),
        None => text("No reason was given.").color(p.faint),
    };
    let again = if removed.banned { "Try again" } else { "Reconnect" };
    let again_kind = if removed.banned { Kind::Secondary } else { Kind::Primary };
    let card = col()
        .key("removed")
        .role("status")
        .label(title.clone())
        .w(420.0)
        .gap(12.0)
        .child(
            el().size(64.0, 64.0).radius(32.0).fill(p.surface).center().child(icon(&icons::LOCK, 28.0).color(p.danger)),
        )
        .child(text(title).font(theme::HEADING).color(p.text).w_full().wrap().pt(6.0))
        .child(text(what).font(theme::BODY).color(p.muted).w_full().wrap())
        .child(
            col()
                .key("removed/reason")
                .w_full()
                .padding(14.0)
                .gap(4.0)
                .radius(10.0)
                .fill(p.surface)
                .child(text("Reason").font(theme::LABEL).color(p.muted))
                .child(why.font(theme::BODY).w_full().wrap()),
        )
        .child(
            row()
                .gap(8.0)
                .pt(4.0)
                .child(
                    button("removed/reconnect", again, again_kind, p).on_press(|s: &mut State| s.reconnect_current()),
                )
                .child(
                    button("removed/leave", "Leave server", Kind::Ghost, p)
                        .on_press(move |s: &mut State| s.ask_leave(id)),
                ),
        );
    col().key("chat").grow(1.0).shrink().h_full().fill(p.bg).center().child(card)
}
