//! The server's owner in Server settings → Members: the badge on their row, and what the dialog
//! says before you hand the server on.

use fireside_proto::{ImageHash, Member};
use rune::{El, col, row, text};

use super::widgets::picture;
use crate::state::State;
use crate::theme::{self, Palette};

/// Marks the owner's row.
pub fn badge(p: &Palette) -> El {
    row()
        .key("owner/badge")
        .h(18.0)
        .px(7.0)
        .center()
        .radius(9.0)
        .border(1.0, p.accent)
        .help("Owns this server, and can edit every role")
        .child(text("Owner").font(theme::LABEL).color(p.accent).single_line())
}

/// Who gets the server and what that means.
pub fn transfer(s: &State, to: &Member, p: &Palette) -> El {
    let what = "They'll be able to edit every role on this server. You won't, beyond what your own roles let you \
        do. Only they, or whoever runs the server, can give it back.";
    let who = person(s, "dialog/new-owner", to.avatar, &to.nickname, &to.uid, p);
    col().w_full().gap(16.0).child(text(what).font(theme::BODY).color(p.muted).w_full().wrap()).child(who)
}

/// Whom a dialog is about. With their UID: anyone can use any nickname.
pub fn person(s: &State, key: &str, avatar: Option<ImageHash>, nickname: &str, uid: &str, p: &Palette) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .padding(12.0)
        .gap(12.0)
        .center_y()
        .radius(10.0)
        .fill(p.bg)
        .border(1.0, p.separator)
        .child(picture(s, avatar, nickname, uid, 32.0, false, p))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(3.0)
                .child(text(nickname.to_owned()).font(theme::TITLE).color(p.text).truncate_fade())
                .child(text(uid.to_owned()).font(theme::MONO).color(p.faint).truncate_fade()),
        )
}
