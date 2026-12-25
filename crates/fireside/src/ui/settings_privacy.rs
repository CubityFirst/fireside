//! User settings → Privacy.

use rune::El;

use super::settings::card;
use super::widgets::{hint, toggle};
use crate::state::State;
use crate::theme::Palette;

pub fn page(s: &State, p: &Palette) -> El {
    let on = s.settings.show_link_images;
    card(p).child(toggle("privacy/link-images", "Show images from links", on, p).on_press(
        move |s: &mut State| s.set_show_link_images(!on),
    )).child(hint("Loading an image from a link shows the site that hosts it your IP address. When this is off, images wait until you click them.", p))
}
