//! Typing indicators: "Juniper is typing…" above the composer.
//!
//! The client sends [`ClientMsg::Typing`] as you start typing in a text channel and at most every
//! [`TYPING_RESEND_MS`] after that. Each notice others get shows you for [`TYPING_SHOWN_MS`], or
//! until your message arrives or you leave.

use std::collections::HashMap;
use std::ops::Range;

use fireside_core::Command;
use fireside_proto::{ChannelId, ClientMsg, SessionId, TYPING_RESEND_MS, TYPING_SHOWN_MS, UserInfo};
use rune::{Cx, El, Key, KeyEvent, Span, el, rich, row};

use crate::slow_mode::now_ms;
use crate::state::{Server, State, Status};
use crate::theme::{self, Palette};

/// Who's typing on one server, by channel and session: until when it shows, Unix milliseconds.
#[derive(Default)]
pub struct Typers(HashMap<(ChannelId, SessionId), i64>);

impl Typers {
    /// `session` is typing in `channel`.
    pub fn started(&mut self, channel: ChannelId, session: SessionId, now: i64) {
        self.0.retain(|_, until| *until > now);
        self.0.insert((channel, session), now + TYPING_SHOWN_MS as i64);
    }

    /// Someone's message arrived in `channel`, so they're done typing there.
    pub fn posted(&mut self, channel: ChannelId, author_uid: &str, users: &[UserInfo]) {
        self.0.retain(|(c, session), _| {
            *c != channel || !users.iter().any(|u| u.session == *session && u.uid == author_uid)
        });
    }

    /// `session` left the server.
    pub fn left(&mut self, session: SessionId) {
        self.0.retain(|(_, s), _| *s != session);
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Sessions typing in `channel` at `now`, oldest notice first.
    fn in_channel(&self, channel: ChannelId, now: i64) -> Vec<SessionId> {
        let mut typing: Vec<_> = self
            .0
            .iter()
            .filter(|((c, _), until)| *c == channel && **until > now)
            .map(|((_, s), u)| (*u, *s))
            .collect();
        typing.sort_unstable();
        typing.into_iter().map(|(_, s)| s).collect()
    }

    /// When the next indicator in `channel` runs out.
    fn next_expiry(&self, channel: ChannelId, now: i64) -> Option<i64> {
        self.0.iter().filter(|((c, _), until)| *c == channel && **until > now).map(|(_, until)| *until).min()
    }
}

impl State {
    /// A key went to the composer. Typed text tells the channel you're typing, at most every
    /// [`TYPING_RESEND_MS`].
    pub fn typed(&mut self, event: &KeyEvent) {
        let m = event.mods;
        if m.ctrl || m.alt || m.logo || !matches!(event.key, Key::Text(_)) {
            return;
        }
        let Some(server) = self.current() else { return };
        let (Status::Online, Some(channel)) = (&server.status, server.text_channel) else { return };
        let key = (server.bookmark.id, channel);
        let now = now_ms();
        if self.typing_sent.is_some_and(|(k, at)| k == key && now.saturating_sub(at) < TYPING_RESEND_MS as i64) {
            return;
        }
        self.typing_sent = Some((key, now));
        self.command(Command::Send { server: key.0, msg: ClientMsg::Typing { channel } });
    }
}

/// "Juniper is typing…", with the names in bold. `None` when nobody is.
pub fn label(names: &[&str]) -> Option<(String, Vec<Range<usize>>)> {
    let mut text = String::new();
    let mut bold = Vec::new();
    let mut name = |text: &mut String, n: &str| {
        let start = text.len();
        text.push_str(n);
        bold.push(start..text.len());
    };
    match names {
        [] => return None,
        [a] => {
            name(&mut text, a);
            text.push_str(" is typing…");
        }
        [a, b] => {
            name(&mut text, a);
            text.push_str(" and ");
            name(&mut text, b);
            text.push_str(" are typing…");
        }
        [a, b, c] => {
            name(&mut text, a);
            text.push_str(", ");
            name(&mut text, b);
            text.push_str(" and ");
            name(&mut text, c);
            text.push_str(" are typing…");
        }
        _ => text.push_str("Several people are typing…"),
    }
    Some((text, bold))
}

/// The row above the composer. Always there (and empty when nobody's typing) so the messages
/// don't jump.
pub fn indicator(server: &Server, p: &Palette) -> El {
    let mut line = row().key("chat/typing").h(20.0).w_full().px(16.0).gap(6.0).center_y();
    let Some(channel) = server.text_channel else { return line };
    let typing = server.typing.in_channel(channel, now_ms());
    // Once per person, even if they're typing on two devices.
    let mut seen = std::collections::HashSet::new();
    let names: Vec<&str> = typing
        .iter()
        .filter_map(|s| server.user(*s))
        .filter(|u| seen.insert(u.uid.as_str()))
        .map(|u| u.nickname.as_str())
        .collect();
    let Some((text, bold)) = label(&names) else { return line };
    let dot = || el().w(5.0).h(5.0).radius(2.5).fill(p.muted);
    line = line
        .role("status")
        .label(text.clone())
        .child(row().gap(3.0).center_y().child(dot()).child(dot()).child(dot()))
        .child(
            rich(text, bold.into_iter().map(|r| Span::new(r.start, r.end).weight(700.0)).collect())
                .font(theme::LABEL)
                .color(p.muted)
                .single_line()
                .shrink(),
        );
    line
}

/// Rebuilds the view when an indicator in the open channel runs out.
pub fn wake(s: &State, cx: &mut Cx<State>) {
    let Some(server) = s.current() else { return };
    let Some(channel) = server.text_channel else { return };
    if let Some(at) = server.typing.next_expiry(channel, now_ms()) {
        cx.wake_at_unix(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(session: SessionId, uid: &str) -> UserInfo {
        UserInfo {
            session,
            uid: uid.into(),
            nickname: uid.into(),
            avatar: None,
            roles: vec![],
            first_seen: 0,
            voice_channel: None,
            voice: Default::default(),
            security_level: 0,
            profile: Default::default(),
            public_key: [0; 32],
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        }
    }

    #[test]
    fn labels_name_up_to_three() {
        let text = |names: &[&str]| label(names).map(|(t, _)| t);
        assert_eq!(text(&[]), None);
        assert_eq!(text(&["Finx"]).unwrap(), "Finx is typing…");
        assert_eq!(text(&["a", "b"]).unwrap(), "a and b are typing…");
        assert_eq!(text(&["a", "b", "c"]).unwrap(), "a, b and c are typing…");
        assert_eq!(text(&["a", "b", "c", "d"]).unwrap(), "Several people are typing…");
        let (t, bold) = label(&["Moss", "Wren"]).unwrap();
        assert_eq!(bold.iter().map(|r| &t[r.clone()]).collect::<Vec<_>>(), ["Moss", "Wren"]);
    }

    #[test]
    fn notices_expire_and_clear_on_post_or_leave() {
        let mut t = Typers::default();
        t.started(1, 7, 0);
        t.started(1, 8, 100);
        t.started(2, 7, 0);
        assert_eq!(t.in_channel(1, 0), [7, 8]);
        assert_eq!(t.next_expiry(1, 0), Some(TYPING_SHOWN_MS as i64));
        assert_eq!(t.in_channel(1, TYPING_SHOWN_MS as i64), [8]);
        assert!(t.in_channel(1, TYPING_SHOWN_MS as i64 + 100).is_empty());

        t.started(1, 7, 0);
        t.posted(1, "seven", &[user(7, "seven"), user(8, "eight")]);
        assert_eq!(t.in_channel(1, 0), [8]);
        assert_eq!(t.in_channel(2, 0), [7], "posting in one channel leaves the others");
        t.left(8);
        assert!(t.in_channel(1, 0).is_empty());
    }
}
