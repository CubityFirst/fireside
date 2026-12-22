//! A voice channel's chat: the ways into it, and what's different about it once it's open. The
//! chat itself is every channel's (`ui/server.rs`).

use fireside_proto::{Channel, ChannelId, Permissions};
use rune::{El, Tx, col, el, icon, row, text};

use super::widgets::{Kind, button, ping_badge};
use crate::icons;
use crate::state::{Server, State};
use crate::theme::{self, Palette};

/// Room the chat gets beside a call, in a window `window` wide.
pub fn pane_width(window: f32) -> f32 {
    ((window - super::server::BESIDE) * 0.4).clamp(320.0, 420.0)
}

/// A speech bubble, bright and with a dot on it while there's something new in `channel`. Green
/// stays for the call itself, so the two don't look alike.
fn bubble(server: &Server, channel: ChannelId, size: f32, open: bool, p: &Palette) -> El {
    let unread = server.reads.is_unread(channel);
    let glyph = icon(&icons::CHAT, size).color(if unread || open { p.text } else { p.faint });
    let mut b = el().size(size, size).child(glyph);
    if unread && server.reads.mentions(channel) == 0 {
        let dot = 8.0;
        b = b.child(
            el().size(dot, dot).radius(dot / 2.0).fill(p.text).border(1.5, p.sidebar).absolute(size - 6.0, -2.0),
        );
    }
    b
}

/// "Open Lounge's chat, 2 unread mentions".
fn words(server: &Server, channel: &Channel) -> String {
    let news = match server.reads.mentions(channel.id) {
        0 if server.reads.is_unread(channel.id) => ", unread".to_owned(),
        0 => String::new(),
        1 => ", 1 unread mention".to_owned(),
        n => format!(", {n} unread mentions"),
    };
    format!("Open {}'s chat{news}", channel.name)
}

/// On a voice channel's row in the sidebar: opens its chat, without joining.
pub fn row_button(server: &Server, channel: &Channel, p: &Palette) -> Option<El> {
    if !server.has_chat(channel) {
        return None;
    }
    let id = channel.id;
    let words = words(server, channel);
    let pings = server.reads.mentions(id);
    let mut b = row()
        .key(format!("channel-{id}/chat"))
        .role("button")
        .label(words.clone())
        .help(words)
        .h(24.0)
        .px(4.0)
        .gap(5.0)
        .center_y()
        .radius(6.0)
        .hover_fill(p.selected)
        .child(bubble(server, id, 16.0, server.text_channel == Some(id), p))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.select_text_channel(id)
        });
    if pings > 0 {
        b = b.child(ping_badge(pings, p));
    }
    Some(b)
}

/// In the call's header: its chat, beside the call or not. `None` on a server from before.
#[cfg(not(target_arch = "wasm32"))]
pub fn call_button(s: &State, server: &Server, p: &Palette) -> Option<El> {
    let channel = server.my_voice_channel().and_then(|id| server.channel(id)).filter(|c| server.has_chat(c))?;
    let open = s.call_chat_open();
    let words = if open { "Close the chat".to_owned() } else { words(server, channel) };
    let pings = server.reads.mentions(channel.id);
    let mut b = row()
        .key("call/chat")
        .role("button")
        .label(words.clone())
        .help(words)
        .h(32.0)
        .px(6.0)
        .gap(5.0)
        .center_y()
        .radius(8.0)
        .hover_fill(p.hover)
        .child(if open || server.reads.is_unread(channel.id) {
            bubble(server, channel.id, 20.0, open, p)
        } else {
            icon(&icons::CHAT, 20.0).color(p.muted)
        })
        .on_press(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.toggle_call_chat()
        });
    if open {
        b = b.fill(p.selected);
    }
    if pings > 0 {
        b = b.child(ping_badge(pings, p));
    }
    Some(b)
}

/// In the chat's header while it isn't beside its call: the way there. `None` in the browser,
/// which has no call view, for the call you're in.
pub fn join_button(server: &Server, channel: &Channel, p: &Palette) -> Option<El> {
    let id = channel.id;
    let here = server.my_voice_channel() == Some(id);
    let allowed = server.can_in(id, Permissions::CONNECT_VOICE);
    if (here && cfg!(target_arch = "wasm32")) || (!here && !allowed) {
        return None;
    }
    let label = if here { "Open call" } else { "Join call" };
    Some(button("chat/join", label, Kind::Secondary, p).h(28.0).px(10.0).on_press(move |s: &mut State, tx: &mut Tx| {
        tx.instant();
        s.toggle_voice(id)
    }))
}

/// Under the chat's header: who reads what's written here.
pub fn audience(p: &Palette) -> El {
    col().key("chat/audience").w_full().px(16.0).py(6.0).fill(p.sidebar).child(
        text("Everyone who can see this channel can read this, in the call or not.")
            .font(theme::LABEL)
            .color(p.faint)
            .w_full()
            .wrap(),
    )
}
