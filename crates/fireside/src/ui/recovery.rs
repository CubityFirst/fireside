//! The recovery code: shown when it's made, and asked for on a new device. See [`crate::recovery`]
//! for what the buttons do.

use rune::{Color, El, Tx, col, edit_access_opt, el, icon, row, spacer, text};

use super::widgets::{Kind, button, date, field, input, picture};
use crate::icons;
use crate::recovery::Dialog;
use crate::state::{Server, State};
use crate::theme::{self, Palette};

/// Where a code may be typed. In the browser, Fireside is itself a web page.
const WHERE: &str = if cfg!(target_arch = "wasm32") {
    "Only ever type it into Fireside, never into another web page."
} else {
    "Fireside only ever asks for it here in the app, never on a web page."
};

/// The dialog over everything else, if there is one.
pub fn overlay(s: &State, p: &Palette) -> Option<El> {
    let place = |id: u64| {
        let server = s.servers.iter().find(|sv| sv.bookmark.id == id);
        server.map_or("this server", |sv| sv.bookmark.name.as_str())
    };
    match s.recovery.dialog.as_ref()? {
        Dialog::Save { code, copied } => {
            let what = "With this code and your account, you can have your identity on another device. The servers \
                        you sign in to keep a sealed copy of it that only the code opens. Save it somewhere safe, \
                        like a password manager: it won't be shown again, and nobody can look it up for you.";
            let code = el().w_full().padding(14.0).radius(8.0).fill(p.chrome).center().child(
                text(code.text().to_string()).key("recovery/code").font(theme::MONO).color(p.text).selectable(true),
            );
            let copied = copied.as_ref().and_then(|c| c.outcome.as_ref());
            let copy = if copied == Some(&Ok(())) { "Copied" } else { "Copy" };
            let mut body = vec![paragraph(what, p), code, paragraph(WHERE, p)];
            if let Some(Err(why)) = copied {
                body.push(alert(why, p).key("recovery/copy-failed"));
            }
            if s.recovery.backup().is_some() {
                body.push(paragraph("It takes the place of the code you have now.", p));
            }
            let buttons = row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    button("recovery/copy", copy, Kind::Secondary, p)
                        .on_press(|s: &mut State, tx: &mut Tx| s.copy_recovery_code(tx)),
                )
                .child(spacer())
                .child(button("recovery/later", "Not now", Kind::Ghost, p).on_press(|s: &mut State| s.close_recovery()))
                .child(
                    button("recovery/keep", "I've saved it", Kind::Primary, p)
                        .on_press(|s: &mut State| s.keep_recovery_code()),
                );
            Some(dialog("Save your recovery code", body, buttons, p))
        }
        Dialog::Sending { refused } => {
            let (title, body) = match refused {
                None => (
                    "Sending it to your servers",
                    vec![paragraph(
                        "Your recovery code works once a server has the sealed copy of your identity it opens. This \
                         closes by itself when one does. If you close it, Fireside goes on trying whenever it connects.",
                        p,
                    )],
                ),
                Some(why) => {
                    let what = "Your recovery code won't work until a server you're signed in to takes the sealed copy \
                                of your identity it opens.";
                    ("Your identity isn't backed up", vec![alert(why, p), paragraph(what, p)])
                }
            };
            let buttons = row().w_full().child(spacer()).child(
                button("recovery/close", "Close", Kind::Secondary, p).on_press(|s: &mut State| s.close_recovery()),
            );
            Some(dialog(title, body, buttons, p))
        }
        Dialog::Profile { server, identity, from, .. } => {
            let what = format!(
                "This is who {} says you are. If you use it, your other servers will show it too.",
                place(*server)
            );
            let name = if from.nickname.is_empty() { &identity.nickname } else { &from.nickname };
            let mut about = col()
                .grow(1.0)
                .shrink()
                .gap(4.0)
                .child(text(name.clone()).font(theme::TITLE).color(p.text).w_full().wrap());
            if !from.profile.bio.is_empty() {
                about = about.child(text(from.profile.bio.clone()).font(theme::BODY).color(p.muted).w_full().wrap());
            }
            for link in &from.profile.links {
                let link = format!("{}: {}", link.label, link.url);
                about = about.child(text(link).font(theme::LABEL).color(p.muted).w_full().wrap());
            }
            if from.avatar.is_some_and(|a| s.image(Some(a)).is_none()) {
                let what = "There's a picture too. It can only be shown once you're connected; you can change it then.";
                about = about.child(text(what).font(theme::LABEL).color(p.muted).w_full().wrap());
            }
            let picture = picture(s, from.avatar, name, &identity.uid().to_string(), 48.0, false, p);
            let who = row().w_full().gap(14.0).padding(14.0).radius(8.0).fill(p.chrome).child(picture).child(about);
            let buttons = row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    button("recovery/empty-profile", "Start with an empty profile", Kind::Ghost, p)
                        .on_press(|s: &mut State| s.finish_restoring(false)),
                )
                .child(spacer())
                .child(
                    button("recovery/use-profile", "Use this", Kind::Primary, p)
                        .on_press(|s: &mut State| s.finish_restoring(true)),
                );
            Some(dialog("Is this you?", vec![paragraph(&what, p), who], buttons, p))
        }
        Dialog::Found { server, trusted: false, .. } => {
            // The address, as the browser shows it: the name is the server's to choose.
            let server = s.servers.iter().find(|sv| sv.bookmark.id == *server);
            Some(trust(server.map_or("this site", |sv| sv.bookmark.address.as_str()), &s.me.nickname, p))
        }
        Dialog::Found { server, found, typed, error, .. } => {
            let place = place(*server);
            let names: Vec<&str> = found.iter().map(|f| f.nickname.as_str()).filter(|n| !n.is_empty()).collect();
            let (title, who) = match names.as_slice() {
                [name] if found.len() == 1 => (format!("Welcome back, {name}"), (*name).to_owned()),
                [] => ("Welcome back".to_owned(), "somebody".to_owned()),
                names => ("Welcome back".to_owned(), names.join(", ")),
            };
            let what = format!(
                "Your account has been on {place} before, as {who}. Enter the recovery code to be them on this \
                 device too."
            );
            let code = input(typed, "recovery/input", "Recovery code", "XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX", p)
                .on_edit_opt(edit_access_opt(|s: &mut State| match &mut s.recovery.dialog {
                    Some(Dialog::Found { typed, .. }) => Some(typed),
                    _ => None,
                }))
                .on_submit(|s: &mut State, _| s.restore_identity());
            let mut body = vec![paragraph(&what, p), code];
            body.extend(error.as_ref().map(|why| alert(why, p).key("recovery/error")));
            body.push(
                text(
                    "Don't have it? On a device where you're still them, you can make a new one in Server settings \
                     \u{203a} This device, and then sign in here again.",
                )
                .font(theme::LABEL)
                .color(p.faint)
                .w_full()
                .wrap(),
            );
            let buttons =
                row().w_full().gap(8.0).center_y().child(as_new(&s.me.nickname, Kind::Ghost, p)).child(spacer()).child(
                    button("recovery/restore", "Bring it back", Kind::Primary, p)
                        .disabled(typed.text.trim().is_empty())
                        .on_press(|s: &mut State| s.restore_identity()),
                );
            Some(dialog(&title, body, buttons, p))
        }
    }
}

/// Asked before a recovery code can be typed in the browser: the page is the server's to change,
/// and the server already has what the code opens.
fn trust(site: &str, nickname: &str, p: &Palette) -> El {
    let risk = |what: &str| text(what.to_owned()).font(theme::BODY).color(p.text).w_full().wrap();
    let warning = row()
        .key("recovery/warning")
        .role("alert")
        .w_full()
        .gap(14.0)
        .padding(16.0)
        .radius(8.0)
        .fill(p.danger.alpha(0.12))
        .border(1.0, p.danger)
        .child(icon(&icons::WARNING, 32.0).color(p.danger))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(8.0)
                .child(
                    text("Whoever runs this site could steal your identity")
                        .font(theme::TITLE)
                        .color(p.danger)
                        .w_full()
                        .wrap(),
                )
                .child(risk(
                    "This page comes from them, so they could change it to read your recovery code as you type it. \
                     Then they could be you on every server, and read your direct messages.",
                ))
                .child(risk("You couldn't undo it. You'd have to start again as somebody new.")),
        );
    let safer = "The safe way is the desktop app, where the server can't see your code. Here, only go on if you'd \
                 trust them with all of that.";
    let buttons =
        row().w_full().gap(8.0).center_y().child(as_new(nickname, Kind::Secondary, p)).child(spacer()).child(
            button("recovery/trust", "Yes, I trust them", Kind::Danger, p).on_press(|s: &mut State| s.trust_site()),
        );
    dialog(&format!("Do you trust {site}?"), vec![warning, paragraph(safer, p)], buttons, p)
}

/// Signs in as whoever this device already is.
fn as_new(nickname: &str, kind: Kind, p: &Palette) -> El {
    button("recovery/as-new", &format!("Carry on as {nickname}"), kind, p).on_press(|s: &mut State| s.stay_as_new())
}

fn paragraph(what: &str, p: &Palette) -> El {
    text(what.to_owned()).font(theme::BODY).color(p.muted).w_full().wrap()
}

fn alert(what: &str, p: &Palette) -> El {
    text(what.to_owned()).role("alert").font(theme::BODY).color(p.danger).w_full().wrap()
}

fn dialog(title: &str, body: Vec<El>, buttons: El, p: &Palette) -> El {
    let card = col()
        .key("recovery")
        .role("dialog")
        .label(title.to_owned())
        .modal_tx(true, |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.close_recovery()
        })
        .w(460.0)
        .padding(22.0)
        .gap(16.0)
        .radius(12.0)
        .fill(p.surface)
        .border(1.0, p.separator)
        .shadow(8.0, 28.0, Color::BLACK.alpha(0.35))
        .child(text(title.to_owned()).font(theme::HEADING).color(p.text).w_full().wrap_anywhere())
        .children(body)
        .child(buttons.pt(4.0));
    el().key("recovery/scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(Color::BLACK.alpha(0.5))
        .center()
        .child(card)
}

/// How recovering the identity in use stands on a server you're signed in to, in its settings.
pub fn status(s: &State, server: &Server, provider: &str, p: &Palette) -> El {
    let make =
        |label| button("recovery/make", label, Kind::Secondary, p).on_press(|s: &mut State| s.make_recovery_code());
    let Some(backup) = s.recovery.backup() else {
        let hint = format!(
            "Without one, your identity is only on the devices it's on now. With one, signing in with {provider} \
             brings it back on any other."
        );
        return field("Recovery code", Some(&hint), row().child(make("Make a recovery code")), p);
    };
    let made = date(backup.made_at());
    let hint = match &server.sign_in.backup_refused {
        _ if s.recovery.is_on(server) => format!(
            "You made one on {made}. With it, signing in with {provider} brings your identity back on another device. \
             A new one takes its place on every server you're signed in to."
        ),
        Some(why) => format!("You made one on {made}, but it doesn't work on this server. {why}"),
        None => format!("You made one on {made}, but this server doesn't have what it opens yet."),
    };
    let remove =
        button("recovery/remove", "Remove it", Kind::Ghost, p).on_press(|s: &mut State| s.remove_recovery_code());
    field("Recovery code", Some(&hint), row().gap(8.0).child(make("Make a new code")).child(remove), p)
}
