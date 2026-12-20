//! Colours and type for the client. Placeholder palette (warm, ember-lit dark UI) until the
//! branding work settles; keep every colour here so swapping it is a one-file change.

use rune::tok::type_;
use rune::{Color, TextStyle, oklch, oklcha};

pub struct Palette {
    /// Server rail (far left).
    pub rail: Color,
    /// Channel sidebar and member list.
    pub sidebar: Color,
    /// Main chat area.
    pub bg: Color,
    /// Cards, inputs, hovered rows.
    pub surface: Color,
    pub hover: Color,
    pub selected: Color,
    pub separator: Color,
    pub text: Color,
    pub muted: Color,
    pub faint: Color,
    /// Brand accent (ember).
    pub accent: Color,
    pub on_accent: Color,
    /// Connected / in voice.
    pub live: Color,
    pub warn: Color,
    pub danger: Color,
}

pub fn palette() -> Palette {
    Palette {
        rail: oklch(0.155, 0.008, 55.0),
        sidebar: oklch(0.185, 0.009, 55.0),
        bg: oklch(0.215, 0.009, 55.0),
        surface: oklch(0.255, 0.010, 55.0),
        hover: oklcha(1.0, 0.0, 0.0, 0.045),
        selected: oklcha(1.0, 0.0, 0.0, 0.085),
        separator: oklcha(1.0, 0.0, 0.0, 0.06),
        text: oklch(0.950, 0.008, 75.0),
        muted: oklch(0.720, 0.014, 65.0),
        faint: oklch(0.560, 0.012, 60.0),
        accent: oklch(0.720, 0.165, 52.0),
        on_accent: oklch(0.180, 0.020, 50.0),
        live: oklch(0.760, 0.160, 150.0),
        warn: oklch(0.800, 0.140, 85.0),
        danger: oklch(0.660, 0.190, 25.0),
    }
}

pub const BODY: TextStyle = type_::BODY;
pub const LABEL: TextStyle = type_::LABEL;
pub const SECTION: TextStyle = type_::SECTION;
pub const TITLE: TextStyle = TextStyle::new(15.0, 650.0);
pub const HERO: TextStyle = TextStyle::new(22.0, 700.0);
pub const MONO: TextStyle = type_::MONO_CAPTION;
