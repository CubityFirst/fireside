//! Colours and type for the client. Neutral greys with no colour cast, one accent. Keep every
//! colour here so the branding pass is a one-file change.

use rune::tok::type_;
use rune::{Color, TextStyle, oklch, oklcha};

pub struct Palette {
    /// Title bar and server rail (darkest).
    pub chrome: Color,
    /// Channel sidebar and member list.
    pub sidebar: Color,
    /// Main content area.
    pub bg: Color,
    /// Cards, inputs.
    pub surface: Color,
    /// Raised controls on a surface.
    pub raised: Color,
    pub hover: Color,
    pub selected: Color,
    pub separator: Color,
    pub text: Color,
    pub muted: Color,
    pub faint: Color,
    pub accent: Color,
    pub accent_hover: Color,
    pub on_accent: Color,
    /// Connected, in voice, speaking.
    pub live: Color,
    pub warn: Color,
    /// Errors, destructive actions, server-enforced mute and deafen.
    pub danger: Color,
    /// Links in chat messages.
    pub link: Color,
    /// Behind an `@name` in a message.
    pub mention: Color,
    /// An `@name` in a message.
    pub mention_text: Color,
    /// Behind a whole message that pings you, with an accent bar on its left.
    pub mention_row: Color,
    pub mention_row_hover: Color,
    /// Unread mention count badges.
    pub ping: Color,
    pub on_ping: Color,
    /// The line from a reply's avatar to the message it answers.
    pub reply_line: Color,
    /// The "Replying to" bar over the message box.
    pub reply_bar: Color,
    /// Behind a message you just jumped to, for a moment.
    pub flash: Color,
}

pub fn palette() -> Palette {
    // Zero chroma for every grey: no warm or cool tint.
    let grey = |l: f32| oklch(l, 0.0, 0.0);
    Palette {
        chrome: grey(0.145),
        sidebar: grey(0.175),
        bg: grey(0.205),
        surface: grey(0.245),
        raised: grey(0.29),
        hover: oklcha(1.0, 0.0, 0.0, 0.05),
        selected: oklcha(1.0, 0.0, 0.0, 0.09),
        separator: oklcha(1.0, 0.0, 0.0, 0.07),
        text: grey(0.96),
        muted: grey(0.74),
        faint: grey(0.56),
        accent: oklch(0.70, 0.15, 45.0),
        accent_hover: oklch(0.75, 0.15, 45.0),
        on_accent: grey(0.14),
        live: oklch(0.76, 0.16, 150.0),
        warn: oklch(0.80, 0.14, 85.0),
        danger: oklch(0.65, 0.20, 25.0),
        link: oklch(0.74, 0.12, 240.0),
        mention: oklcha(0.70, 0.15, 45.0, 0.22),
        mention_text: oklch(0.86, 0.09, 45.0),
        mention_row: oklcha(0.70, 0.15, 45.0, 0.08),
        mention_row_hover: oklcha(0.70, 0.15, 45.0, 0.12),
        ping: oklch(0.62, 0.21, 25.0),
        on_ping: grey(0.98),
        reply_line: grey(0.40),
        reply_bar: grey(0.185),
        flash: oklcha(0.70, 0.15, 45.0, 0.16),
    }
}

pub const BODY: TextStyle = type_::BODY;
/// Body text that stands out, like an unread channel's name.
pub const BODY_STRONG: TextStyle = TextStyle::new(13.0, 600.0);
pub const LABEL: TextStyle = type_::LABEL;
pub const SECTION: TextStyle = type_::SECTION;
pub const TITLE: TextStyle = TextStyle::new(15.0, 650.0);
/// A name inside a line of [`LABEL`] text.
pub const LABEL_STRONG: TextStyle = TextStyle::new(12.0, 650.0);
pub const HEADING: TextStyle = TextStyle::new(18.0, 700.0);
pub const HERO: TextStyle = TextStyle::new(22.0, 700.0);
pub const MONO: TextStyle = type_::MONO_CAPTION;
