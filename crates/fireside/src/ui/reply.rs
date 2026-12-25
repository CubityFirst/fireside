//! Replies, Discord-style: over a reply, a line curving up from its avatar to a preview of the
//! message it answers (click it to go there), and a "Replying to" bar over the message box while
//! you write one. State is in `replies.rs`.

use fireside_core::dm::{Conversation, DmMessage};
use fireside_proto::dm::DmReply;
use fireside_proto::integration::author_kind;
use fireside_proto::{NameColor, Reply, TextMessage};
use rune::{El, Span, Tx, el, icon, rich, row, text};

use super::widgets::{self, icon_button, user_picture};
use super::{custom_emoji, integrations, names};
use crate::icons;
use crate::state::{Server, State};
use crate::theme::{self, Palette};

/// The avatar column of a message row and the gap after it (see `ui/server.rs`), which the
/// preview's line starts from.
const AVATAR: f32 = 38.0;
const AVATAR_GAP: f32 = 12.0;
/// Height of the preview line.
const LINE_H: f32 = 22.0;
const SMALL_PICTURE: f32 = 16.0;
/// The server's own emoji in a preview.
const EMOJI_H: f32 = 16.0;

/// The line from the middle of the avatar column up and across to the preview, with a rounded
/// corner. It ends just short of the avatar below.
fn spine(p: &Palette) -> El {
    let arm = el()
        .pin(Some(AVATAR / 2.0 - 1.0), Some(LINE_H / 2.0), Some(4.0), Some(-2.0))
        .border_sides([2.0, 0.0, 0.0, 2.0], p.reply_line)
        .corners([6.0, 0.0, 0.0, 0.0]);
    el().w(AVATAR + AVATAR_GAP - 4.0).h(LINE_H).child(arm)
}

/// The preview row: line, then whatever says what it answers.
fn line(key: String, label: &str, p: &Palette) -> El {
    row().key(key).role("button").label(label.to_owned()).w_full().h(LINE_H).gap(4.0).center_y().child(spine(p))
}

/// Who wrote the original: a small picture and `@name`.
fn author(pic: El, name: &str, color: Option<NameColor>, p: &Palette) -> [El; 2] {
    let name = text(format!("@{name}")).font(theme::LABEL_STRONG);
    [pic, names::colored(name, color, p.text).single_line()]
}

/// The original's text on one line (with the server's emoji), or "Click to see attachment" when
/// it was only images. An image icon follows when it had any.
fn snippet(s: &State, server: Option<u64>, snippet: &str, images: u8, p: &Palette) -> Vec<El> {
    let picture = || icon(&icons::IMAGE, 15.0).color(p.muted);
    if snippet.is_empty() && images > 0 {
        let words = "Click to see attachment";
        let t = rich(words, vec![Span::new(0, words.len()).italic()]).font(theme::LABEL).color(p.muted).single_line();
        return vec![t, picture()];
    }
    let with_picture = |t: El| if images > 0 { vec![t, picture()] } else { vec![t] };
    let Some(server) = server.and_then(|id| s.servers.iter().find(|x| x.bookmark.id == id)) else {
        return with_picture(text(snippet.to_owned()).font(theme::LABEL).color(p.muted).truncate_fade().shrink());
    };
    let snippet = &*server.links().readable(snippet);
    // The server's emoji as `:name:` with their images (an older server sends names: tag them).
    let list = custom_emoji::of(s, server.bookmark.id);
    let tagged = if server.supports(fireside_proto::emoji::TOKENS_SINCE) {
        std::borrow::Cow::Borrowed(snippet)
    } else {
        std::borrow::Cow::Owned(fireside_proto::emoji::tag(snippet, list))
    };
    let (shown, emoji) = custom_emoji::shown(&tagged, list);
    let mut t = text(shown.into_owned()).font(theme::LABEL).color(p.muted).truncate_fade().shrink();
    for (range, e) in emoji {
        if let Some(image) = custom_emoji::inline(s, e, EMOJI_H) {
            t = t.inline_image(range, image);
        }
    }
    with_picture(t)
}

/// "Original message was deleted", with a stand-in for the picture.
fn deleted(p: &Palette) -> [El; 2] {
    let words = "Original message was deleted";
    [
        el().size(SMALL_PICTURE, SMALL_PICTURE)
            .radius(SMALL_PICTURE / 2.0)
            .fill(p.raised)
            .center()
            .child(icon(&icons::REPLY, 10.0).color(p.muted)),
        rich(words, vec![Span::new(0, words.len()).italic()]).font(theme::LABEL).color(p.faint).single_line(),
    ]
}

/// The preview over a channel reply. Clicking it shows the original.
pub fn channel_preview(s: &State, server: &Server, m: &TextMessage, reply: &Reply, p: &Palette) -> El {
    let key = format!("msg-{}/reply", m.id);
    let Some(original) = &reply.original else {
        return line(key, "Replying to a deleted message", p).children(deleted(p));
    };
    // The live name and picture while they're online, as the message header does.
    let online = server.user_by_uid(&original.author_uid);
    let pic = match online {
        Some(u) => user_picture(s, u, SMALL_PICTURE, false, p),
        None => {
            let (uid, name) = (&original.author_uid, &original.author_nickname);
            integrations::author_picture(s, server, uid, name, SMALL_PICTURE, p)
        }
    };
    let name = online.map_or(original.author_nickname.as_str(), |u| u.nickname.as_str());
    let color = online.and_then(|u| server.name_color(&u.roles));
    let (channel, to) = (m.channel, reply.to);
    line(key, &format!("Replying to {name}. Show their message"), p)
        .children(author(pic, name, color, p))
        .children(integrations::badge(&original.author_uid, p))
        .children(snippet(s, Some(server.bookmark.id), &original.snippet, original.images, p))
        .on_press(move |s: &mut State, tx: &mut Tx| s.jump_to(channel, to, tx))
}

/// The preview over a direct message reply. Uses this device's copy of the original when it has
/// one, and the preview the sender attached otherwise.
pub fn dm_preview(s: &State, c: &Conversation, m: &DmMessage, reply: &DmReply, p: &Palette) -> El {
    let key = format!("{}/reply", crate::replies::dm_row_key(&m.id));
    let local = c.messages.iter().find(|o| o.id == reply.id);
    let mine = match local {
        Some(o) => o.outgoing,
        None => reply.author_uid == s.me.uid,
    };
    let (avatar, name, uid) = if mine {
        (s.me.avatar, s.me.nickname.as_str(), s.me.uid.as_str())
    } else {
        (c.contact.avatar, c.contact.nickname.as_str(), c.contact.uid.as_str())
    };
    let (text, images) = match local {
        Some(o) => {
            let (text, images) = fireside_proto::reply::snippet(&o.body);
            (text, images.saturating_add(o.attachments.len() as u8))
        }
        None => (reply.snippet.clone(), reply.images),
    };
    let pic = widgets::picture(s, avatar, name, uid, SMALL_PICTURE, false, p);
    let to = reply.id;
    line(key, &format!("Replying to {name}. Show their message"), p)
        .children(author(pic, name, None, p))
        .children(snippet(s, None, &text, images, p))
        .on_press(move |s: &mut State, tx: &mut Tx| s.dm_jump_to(to, tx))
}

/// "Replying to name" over the message box, with the ping toggle (`ping` is `None` when there's
/// nobody to ping) and a close button.
fn bar(key: &str, name: &str, ping: Option<bool>, p: &Palette) -> El {
    let words = format!("Replying to {name}");
    let bold = Span::new(words.len() - name.len(), words.len()).weight(650.0).color(p.text);
    let mut b = row()
        .key(key.to_owned())
        .w_full()
        .h(34.0)
        .pl(14.0)
        .pr(6.0)
        .gap(6.0)
        .center_y()
        .corners([10.0, 10.0, 0.0, 0.0])
        .fill(p.reply_bar)
        .child(rich(words, vec![bold]).font(theme::LABEL).color(p.muted).single_line().grow(1.0).shrink());
    if let Some(on) = ping {
        let (color, state) = if on { (p.accent, "ON") } else { (p.faint, "OFF") };
        let help = if on {
            format!("{name} will be pinged. Click to send without pinging them.")
        } else {
            format!("{name} won't be pinged. Click to ping them.")
        };
        b = b.child(
            row()
                .key(format!("{key}/ping"))
                .role("switch")
                .label(format!("Ping {name}"))
                .checked(on)
                .help(help)
                .h(26.0)
                .px(6.0)
                .gap(3.0)
                .center_y()
                .radius(6.0)
                .hover_fill(p.hover)
                .child(icon(&icons::AT, 16.0).color(color))
                .child(text(state).font(theme::LABEL_STRONG).color(color).single_line())
                .on_press(|s: &mut State| s.toggle_reply_ping()),
        );
    }
    b
}

fn close(key: &str, p: &Palette) -> El {
    icon_button(&format!("{key}/cancel"), &icons::CLOSE, "Cancel reply (Esc)", p.muted, p).size(26.0, 26.0)
}

/// The bar over the channel message box while you're replying.
pub fn channel_bar(s: &State, server: &Server, p: &Palette) -> Option<El> {
    let r = s.current_reply()?;
    let m = server.message(r.channel, r.message)?;
    let name = server.user_by_uid(&m.author_uid).map_or(m.author_nickname.as_str(), |u| u.nickname.as_str());
    // Your own message, or one from a webhook or app.
    let nobody = server.is_my_uid(&m.author_uid) || author_kind(&m.author_uid).is_some();
    let key = "chat/replying";
    Some(bar(key, name, (!nobody).then_some(r.ping), p).child(close(key, p).on_press(|s: &mut State, tx: &mut Tx| {
        s.cancel_reply();
        tx.focus(super::emoji_picker::COMPOSER, false);
    })))
}

/// The bar over the direct message box while you're replying. Nobody else is in a DM, so there's
/// nothing to ping.
pub fn dm_bar(s: &State, c: &Conversation, p: &Palette) -> Option<El> {
    let id = s.current_dm_reply()?;
    let m = c.messages.iter().find(|m| m.id == id)?;
    let name = if m.outgoing { s.me.nickname.as_str() } else { c.contact.nickname.as_str() };
    let key = "dms/replying";
    Some(bar(key, name, None, p).child(close(key, p).on_press(|s: &mut State, tx: &mut Tx| {
        s.cancel_dm_reply();
        tx.focus("dms/composer", false);
    })))
}

/// The Reply button on a message's hover bar.
pub fn button(key: String, p: &Palette) -> El {
    icon_button(&key, &icons::REPLY, "Reply", p.muted, p).size(28.0, 28.0)
}
