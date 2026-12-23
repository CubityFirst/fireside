//! Links to channels, drawn: chips in messages and in the message box, and the rows of the `#`
//! list. See `channel_links.rs`.

use fireside_proto::{Channel, ChannelId, ChannelKind, channel_link};
use rune::{Color, El, PillStyle, el, icon, row, text};

use super::server::POPUP_ROW;
use crate::channel_links::Links;
use crate::icons;
use crate::state::Server;
use crate::theme::{self, Palette};

/// A link in a message's text.
pub struct Chip {
    pub text: String,
    pub style: PillStyle,
    /// What pressing it does, or `None` if there's nothing to open.
    pub opens: Option<String>,
    /// It has an icon where a text channel has its `#`, so copying puts the `#` back.
    pub voice: bool,
}

/// The chip of a link to `id`: with the channel's name now, or neutral words if you can't see it.
pub fn chip(links: Links, id: ChannelId, p: &Palette) -> Chip {
    let style = PillStyle::new().radius(4.0);
    let Some(c) = links.channel(id) else {
        let style = style.bg(p.surface).fg(p.muted);
        return Chip { text: channel_link::UNKNOWN.into(), style, opens: None, voice: false };
    };
    let style = style.bg(p.link.alpha(0.14)).fg(p.link);
    let voice = c.kind == ChannelKind::Voice;
    let opens = Some(if voice { format!("Open the chat of {}", c.name) } else { format!("Open #{}", c.name) });
    let style = if voice { style.icon(&icons::SPEAKER) } else { style };
    Chip { text: crate::voice_chat::name(c), style, opens, voice }
}

/// How a text box draws its links.
pub fn pill_styles(links: Links, p: &Palette) -> impl Fn(&str) -> PillStyle + 'static {
    let known: Vec<String> = links.chips().collect();
    let (link, muted, raised) = (p.link, p.muted, p.raised);
    move |chip| match chip {
        // An emoji, by its name.
        _ if !chip.starts_with('#') => PillStyle::new(),
        _ if known.iter().any(|k| k == chip) => PillStyle::new().radius(4.0).bg(link.alpha(0.14)).fg(link),
        _ => PillStyle::new().radius(4.0).bg(raised).fg(muted),
    }
}

/// A channel in the `#` list: its icon, its name, and where it is.
pub fn suggestion(server: &Server, key: String, c: &Channel, picked: bool, p: &Palette) -> El {
    let voice = c.kind == ChannelKind::Voice;
    let category = server.categories.iter().find(|x| Some(x.id) == c.category).map(|x| x.name.as_str());
    let place = match (voice, category) {
        (false, None) => String::new(),
        (false, Some(category)) => category.to_owned(),
        (true, None) => "Voice".to_owned(),
        (true, Some(category)) => format!("Voice · {category}"),
    };
    row()
        .key(key)
        .role("option")
        .label(crate::voice_chat::label(c))
        .w_full()
        .h(POPUP_ROW)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .fill(if picked { p.selected } else { Color::TRANSPARENT })
        .hover_fill(if picked { p.selected } else { p.hover })
        .child(
            el().size(26.0, 26.0)
                .radius(13.0)
                .fill(p.raised)
                .center()
                .child(icon(if voice { &icons::SPEAKER } else { &icons::HASH }, 15.0).color(p.muted)),
        )
        .child(text(c.name.clone()).font(theme::BODY).color(p.text).single_line().truncate_fade().grow(1.0).shrink())
        .child(text(place).font(theme::LABEL).color(p.faint).single_line())
}
