//! Slow mode in the chat: the clock in the channel header and the countdown by the composer.

use fireside_proto::slow_mode::{countdown, describe, label};
use fireside_proto::{Channel, ChannelKind, TextLimit};
use rune::{Cx, El, icon, row, text};

use crate::icons;
use crate::slow_mode::now_ms;
use crate::state::{Server, State};
use crate::theme::{self, Palette};

/// A clock and the interval, next to the channel name, with the details on hover.
pub fn header_badge(c: &Channel, p: &Palette) -> Option<El> {
    if c.kind != ChannelKind::Text || c.slow_mode_secs == 0 {
        return None;
    }
    let help = format!("Slow mode is on: one message every {}. Some roles are exempt.", describe(c.slow_mode_secs));
    Some(
        row()
            .key("chat/slow-mode")
            .label(help.clone())
            .help(help)
            .gap(4.0)
            .center_y()
            .child(icon(&icons::CLOCK, 16.0).color(p.faint))
            .child(text(label(c.slow_mode_secs)).font(theme::LABEL).color(p.faint).single_line()),
    )
}

/// `Slow mode: 12s` beside the composer while you have to wait.
pub fn composer_badge(s: &State, server: &Server, p: &Palette) -> Option<El> {
    if s.current().map(|c| c.bookmark.id) != Some(server.bookmark.id) {
        return None;
    }
    let wait = s.slow_mode_wait(now_ms())?;
    let what = match wait.reason {
        TextLimit::SlowMode => "Slow mode",
        TextLimit::Flood => "Slow down",
    };
    let label = format!("{what}: {}", countdown(wait.remaining_ms));
    Some(
        row()
            .key("chat/cooldown")
            .role("status")
            .label(label.clone())
            .h(44.0)
            .px(12.0)
            .gap(6.0)
            .center_y()
            .radius(10.0)
            .fill(p.surface)
            .child(icon(&icons::CLOCK, 18.0).color(p.warn))
            .child(text(label).font(theme::LABEL).color(p.warn).single_line()),
    )
}

/// Rebuilds the view when the countdown's shown second changes.
pub fn wake(s: &State, cx: &mut Cx<State>) {
    let now = now_ms();
    if let Some(wait) = s.slow_mode_wait(now) {
        // The label rounds up, so it changes as the remainder crosses a whole second.
        let step = match wait.remaining_ms % 1000 {
            0 => 1000,
            ms => ms,
        };
        cx.wake_at_unix(now + step as i64);
    }
}
