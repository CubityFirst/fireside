//! Other people's screen shares in the channel list: their LIVE badges.

use fireside_proto::{Permissions, SessionId};
use rune::{El, Tx, el, text};

use crate::state::{Server, State};
use crate::theme::{self, Palette};
use crate::video::noun;

/// Adds a LIVE badge to a voice user's row when they're sharing. Pressing the badge opens
/// their stream (the row itself opens their profile card).
pub fn voice_user(s: &State, server: &Server, session: SessionId, r: El, p: &Palette) -> El {
    let Some(share) = s.video.share_of(server.bookmark.id, session) else { return r };
    if server.session == Some(session) {
        return r.child(live_badge(p).help("You're sharing your screen"));
    }
    // Watching would join voice here, which ends the call (and the share) on the other device.
    if server.user(session).is_some_and(|u| server.is_me(u)) {
        return r.child(live_badge(p).help("You're sharing your screen from another device"));
    }
    let nick = server.user(session).map_or("their", |u| u.nickname.as_str());
    let what = noun(share.source);
    let help = if server.my_voice_channel() == Some(share.channel) {
        format!("Watch {nick}'s {what}")
    } else if !server.can_in(share.channel, Permissions::CONNECT_VOICE) {
        // Only people in the channel can watch, and you can't join it.
        return r.child(live_badge(p).help(format!(
            "{nick} is sharing their {what}. You don't have permission to join this channel to watch."
        )));
    } else {
        format!("Join and watch {nick}'s {what}")
    };
    let stream = share.stream;
    let key = (server.bookmark.id, session, stream);
    let watching = s.video.is_focused(key) || s.video.is_popped_out(key);
    let badge = live_badge(p)
        .key(format!("watch-{session}"))
        .role("button")
        .label(help.clone())
        .help(help)
        .outline(if watching { 2.0 } else { 0.0 }, 1.0, p.text)
        .on_press(move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.focus_stream(session, stream)
        });
    r.child(badge)
}

pub fn live_badge(p: &Palette) -> El {
    el().px(5.0)
        .h(16.0)
        .radius(4.0)
        .center()
        .fill(p.danger)
        .child(text("LIVE").font(theme::SECTION).color(p.text).single_line())
}

/// "2.4 Mbps"-style bitrate.
pub fn bitrate(bps: u32) -> String {
    match bps {
        b if b >= 1_000_000 => format!("{:.1} Mbps", b as f64 / 1e6),
        b => format!("{} kbps", b / 1000),
    }
}
