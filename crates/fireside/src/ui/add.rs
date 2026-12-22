//! Join a server.

use rune::{El, Tx, col, row, text};

use super::widgets::{Kind, button, input, separator};
use crate::state::State;
use crate::theme::{self, Palette};

/// The address field, focused when the page opens from the rail.
pub const INPUT: &str = "add/input";

/// The browser reaches a server through its website, so it asks for that instead.
#[cfg(not(target_arch = "wasm32"))]
const PROMPT: (&str, &str, &str) = (
    "Server address or invite link",
    "fireside://host:7710?fp=…   or   host:port",
    "Paste an invite link from whoever runs the server. Links include the server's certificate fingerprint, so you know you're talking to the right machine. A bare address works too; Fireside remembers the certificate it sees first.",
);
#[cfg(target_arch = "wasm32")]
const PROMPT: (&str, &str, &str) = (
    "Server website",
    "chat.example.com",
    "Enter the address of the server's website, the one you'd open in a browser to use it. Fireside remembers the server's certificate the first time, and warns you if it ever changes.",
);

/// Joins the server typed in. A link to a message opens it instead, if it's on a server you're
/// already in; it's never a way into one.
fn submit(s: &mut State, tx: &mut Tx) {
    let input = s.add_input.text.clone();
    if s.open_message_link(&input, tx) {
        // Not opened: say why here, where it was pasted.
        s.add_error = s.error.take();
        if s.add_error.is_none() {
            s.add_input.clear();
        }
    } else {
        s.submit_add();
    }
}

pub fn page(s: &State, p: &Palette) -> El {
    let (label, placeholder, help) = PROMPT;
    let field = input(&s.add_input, INPUT, label, placeholder, p)
        .grow(1.0)
        .h(44.0)
        .on_edit(|s: &mut State| &mut s.add_input)
        .on_submit(|s: &mut State, tx| submit(s, tx));
    let join = button("add/connect", "Join", Kind::Primary, p)
        .h(44.0)
        .px(22.0)
        .on_press(|s: &mut State, tx: &mut Tx| submit(s, tx));

    let mut card = col()
        .key("add")
        .w(540.0)
        .gap(14.0)
        .padding(28.0)
        .radius(16.0)
        .fill(p.sidebar)
        .child(text("Join a server").font(theme::HERO).color(p.text))
        .child(text(help).font(theme::BODY).color(p.muted).w_full().wrap())
        .child(row().w_full().gap(8.0).child(field).child(join));
    if let Some(err) = &s.add_error {
        card = card.child(text(err.clone()).font(theme::LABEL).color(p.danger).w_full().wrap());
    }
    card = card.child(separator(p)).child(
        text(format!(
            "You're {} (identity {}…, security level {}). Your identity lives on this device; servers know you by it, not by an account.",
            s.me.nickname,
            &s.me.uid[..8.min(s.me.uid.len())],
            s.me.security_level
        ))
        .font(theme::LABEL)
        .color(p.faint)
        .w_full()
        .wrap(),
    );
    col().key("add/page").w_full().h_full().center().fill(p.bg).child(card)
}
