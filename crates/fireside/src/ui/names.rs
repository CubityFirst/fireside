//! Names in their role's colour or gradient (see `fireside_proto::role_color`). Which one is
//! [`Server::name_color`](crate::state::Server::name_color); how it's drawn is here, for everywhere
//! a name shows.

use std::f32::consts::FRAC_PI_2;

use fireside_proto::NameColor;
use rune::{Color, El, Gradient, el, row};

use crate::theme::Palette;

/// `name`, a line of text, in `color`, or `plain` without one.
///
/// A gradient ends where the letters do: the row around it takes any room to spare, and a name that
/// doesn't fit is cut with an ellipsis, as a fade would hide the end of the gradient along with the
/// letters.
pub fn colored(name: El, color: Option<NameColor>, plain: Color) -> El {
    let name = painted(name, color, plain);
    if let Some(NameColor::Gradient(..)) = color { row().child(name.truncate()) } else { name }
}

/// The same for `name` as it is, with a gradient going across the text's whole box.
///
/// Rune paints it through the letters it has laid out, so joined letters, right-to-left text and
/// emoji stay as they are.
pub fn painted(name: El, color: Option<NameColor>, plain: Color) -> El {
    match color {
        None => name.color(plain),
        Some(NameColor::Solid(color)) => name.color(Color::srgb(color)),
        Some(NameColor::Gradient(start, end)) => {
            let (start, end) = (Color::srgb(start), Color::srgb(end));
            name.color(start).text_gradient(Gradient::horizontal(start, end))
        }
    }
}

/// `e`, filled with `color`.
pub fn filled(e: El, color: NameColor) -> El {
    match color {
        NameColor::Solid(color) => e.fill(Color::srgb(color)),
        NameColor::Gradient(start, end) => {
            e.linear_gradient(FRAC_PI_2, [(0.0, Color::srgb(start)), (1.0, Color::srgb(end))])
        }
    }
}

/// A role's colour as a dot, or a hollow ring when it has none.
pub fn dot(color: Option<NameColor>, size: f32, p: &Palette) -> El {
    let d = el().size(size, size).radius(size / 2.0);
    match color {
        Some(color) => filled(d, color),
        None => d.border(1.5, p.faint),
    }
}

#[cfg(test)]
mod tests;
