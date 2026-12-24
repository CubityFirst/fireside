//! Signing in with an account: the page a server that needs it shows in the chat's place, and the
//! account in its settings. See [`crate::sign_in`] for what the buttons do.

use rune::{El, col, el, icon, row, text};

use super::settings::card;
use super::widgets::{Kind, button, field};
use crate::icons;
use crate::sign_in::Step;
use crate::state::{Server, State};
use crate::theme::{self, Palette};

/// In the chat's place while the server won't let you in without.
pub fn page(server: &Server, provider: &str, p: &Palette) -> El {
    let id = server.bookmark.id;
    let title = format!("Sign in to {}", server.bookmark.name);
    let what = format!("This server asks everyone to sign in with {provider} first. That happens in your browser.");
    let card = col()
        .key("sign-in")
        .role("status")
        .label(title.clone())
        .w(420.0)
        .gap(12.0)
        .child(
            el().size(64.0, 64.0).radius(32.0).fill(p.surface).center().child(icon(&icons::LOCK, 28.0).color(p.accent)),
        )
        .child(text(title).font(theme::HEADING).color(p.text).w_full().wrap().pt(6.0))
        .child(text(what).font(theme::BODY).color(p.muted).w_full().wrap())
        .children(error(server, p))
        .child(controls(server, provider, p).pt(4.0).child(
            button("sign-in/leave", "Leave server", Kind::Ghost, p).on_press(move |s: &mut State| s.ask_leave(id)),
        ));
    col().key("chat").grow(1.0).shrink().h_full().fill(p.bg).center().child(card)
}

/// Your account, in the server's settings, if it has a provider.
pub fn account(s: &State, server: &Server, p: &Palette) -> Option<El> {
    let offer = server.sign_in.offer.as_ref()?;
    let provider = &offer.provider;
    let body = col().w_full().gap(10.0);
    let (body, hint) = match &offer.account {
        None => (
            body.children(error(server, p)).child(controls(server, provider, p)),
            "An account can give you roles here. Signing in happens in your browser.",
        ),
        Some(name) => {
            let who = match name.as_str() {
                "" => format!("Signed in with {provider}"),
                name => format!("Signed in with {provider} as {name}"),
            };
            let out = if server.sign_in.step == Step::SigningOut {
                waiting("Signing out…", p)
            } else {
                let id = server.bookmark.id;
                button("sign-in/out", "Sign out", Kind::Secondary, p).on_press(move |s: &mut State| s.sign_out(id))
            };
            let hint = if offer.required {
                "This server needs you to be signed in. Signing out disconnects you."
            } else {
                "Signing out takes away the roles your account gives you here."
            };
            let who = text(who).font(theme::BODY).color(p.text).w_full().wrap();
            (body.child(who).children(error(server, p)).child(row().child(out)), hint)
        }
    };
    let recovery = offer.account.as_ref().map(|_| super::recovery::status(s, server, provider, p));
    Some(card(p).key("account").child(field("Account", Some(hint), body, p)).children(recovery))
}

/// The button, or what's going on since it was pressed.
fn controls(server: &Server, provider: &str, p: &Palette) -> El {
    let id = server.bookmark.id;
    let line = row().gap(8.0).center_y();
    match server.sign_in.step {
        Step::Idle | Step::SigningOut => line.child(
            button("sign-in/start", &format!("Sign in with {provider}"), Kind::Primary, p)
                .on_press(move |s: &mut State| s.start_sign_in(id)),
        ),
        Step::Asking => line.child(waiting("Opening your browser…", p)),
        Step::InBrowser => line.child(waiting("Waiting for your browser…", p)).child(
            button("sign-in/cancel", "Cancel", Kind::Secondary, p).on_press(move |s: &mut State| s.cancel_sign_in(id)),
        ),
        Step::Finishing => line.child(waiting("Signing in…", p)),
    }
}

/// As tall as the button it stands in for.
fn waiting(what: &str, p: &Palette) -> El {
    row().h(32.0).center_y().role("status").child(text(what.to_owned()).font(theme::BODY).color(p.muted).single_line())
}

fn error(server: &Server, p: &Palette) -> Option<El> {
    let why = server.sign_in.error.clone()?;
    Some(text(why).key("sign-in/error").role("alert").font(theme::BODY).color(p.danger).w_full().wrap())
}
