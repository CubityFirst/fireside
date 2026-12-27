//! Right-click menus and dropdowns on Linux, which has none of its own for the app to open: Rune
//! hands over each [`rune::PopupMenu`] and the window draws it. Windows, macOS and browsers show
//! theirs without this.

use rune::{El, PopupMenuRequest, Tx};
use rune_kit::{Kit, Menu};

use crate::state::State;
use crate::theme::Palette;

const KEY: &str = "popup";

/// For `App::on_popup_menu`.
pub fn open(s: &mut State, request: PopupMenuRequest, _: &mut Tx) {
    s.popup = Some(request);
}

/// The open menu, with its submenus and what catches a press outside it.
pub fn overlay(s: &State, p: &Palette) -> Vec<El> {
    let mut layer = Vec::new();
    // Rune closes one by itself too, as when the window loses focus.
    if let Some(request) = s.popup.as_ref().filter(|request| request.is_open()) {
        let mut kit = Kit::neutral(true);
        kit.c.danger.fg = p.danger;
        let menu = Menu::from_popup_menu(KEY, request, answer);
        let menu = menu.surface_fill(p.surface).inner_border(1.0).border_color(p.separator);
        let _ = menu.build(&kit, &mut layer);
    }
    layer
}

fn answer(s: &mut State, picked: Option<&str>, tx: &mut Tx) {
    s.popup = None;
    tx.resolve_popup_menu(picked);
}

#[cfg(test)]
mod tests {
    use rune::{App, AppSpec, Env, Key, KeyEvent, Mods, Runtime};

    use super::*;
    use crate::state::{Page, UserTab};
    use crate::test_support::{click, settle};
    use fireside_core::AudioDevice;

    const SIZE: (f32, f32) = (1240.0, 780.0);

    /// The app as `main` sets it up, on the Voice settings with two microphones.
    fn app() -> Runtime<State> {
        app_with(crate::ui::view)
    }

    fn app_with(view: fn(&State, &mut rune::Cx<State>) -> El) -> Runtime<State> {
        let state = || {
            let mut s = crate::offline_state();
            crate::demo(&mut s);
            s.page = Page::UserSettings(UserTab::Voice);
            let microphone = |name: &str| AudioDevice { name: name.into(), id: Some(name.into()) };
            s.audio_devices = Some((vec![microphone("Desk"), microphone("Headset")], Vec::new()));
            s
        };
        let app = App::new(AppSpec::new("menus", SIZE, state, view)).on_popup_menu(open);
        let mut rt = app.headless_runtime(SIZE, Env::new(true, 1.0));
        settle(&mut rt);
        rt
    }

    fn microphone(rt: &Runtime<State>) -> Option<String> {
        rt.state.settings.device(true).map(|device| device.name)
    }

    #[test]
    fn a_dropdown_opens_and_takes_a_pick() {
        let mut rt = app();
        assert!(rt.find("popup-item-1").is_none());
        click(&mut rt, "voice/input-device");
        settle(&mut rt);
        click(&mut rt, "popup-item-1");
        settle(&mut rt);
        assert_eq!(microphone(&rt).as_deref(), Some("Headset"));
        assert!(rt.find("popup-item-1").is_none(), "closed again");
    }

    #[test]
    fn escape_closes_it_and_picks_nothing() {
        let mut rt = app();
        click(&mut rt, "voice/input-device");
        settle(&mut rt);
        assert!(rt.find("popup-item-0").is_some());
        rt.key(KeyEvent { key: Key::Escape, mods: Mods::default() });
        settle(&mut rt);
        assert!(rt.find("popup-item-0").is_none());
        assert_eq!(microphone(&rt), None);
        assert_eq!(rt.state.page, Page::UserSettings(UserTab::Voice), "and nothing else");
    }

    /// The menu of a server in the rail has one for notifications in it.
    #[test]
    fn submenus_open() {
        let mut rt = app();
        rt.update(|s, tx| s.server_menu(0, rune::PointerPress { x: 40.0, y: 120.0 }, tx));
        settle(&mut rt);
        assert!(rt.find("popup-item-leave").is_some());
        assert!(rt.find("popup-item-notify/settings").is_none());
        click(&mut rt, "popup-sub-1");
        settle(&mut rt);
        assert!(rt.find("popup-item-notify/settings").is_some());
    }

    /// Where the menu is, what's in it and in which colour, for every row of it.
    fn rows(rt: &Runtime<State>) -> Vec<(String, [f32; 4], Option<rune::Color>)> {
        let all = rt.elements();
        let rows = all.iter().filter(|e| e.key.as_deref().is_some_and(|key| key.starts_with("popup-item-")));
        rows.map(|row| {
            let label = all.iter().find(|e| e.key.as_deref() == Some("label") && e.path.starts_with(&row.path));
            (row.key.clone().unwrap(), row.rect, label.expect("a label").text_color)
        })
        .collect()
    }

    #[test]
    fn what_cant_be_undone_is_red() {
        let mut rt = app();
        rt.update(|s, tx| s.server_menu(0, rune::PointerPress { x: 40.0, y: 120.0 }, tx));
        settle(&mut rt);
        let danger = Some(crate::theme::palette().danger);
        let red: Vec<_> = rows(&rt).into_iter().filter(|row| row.2 == danger).map(|row| row.0).collect();
        assert_eq!(red, ["popup-item-leave"]);
    }

    /// Everything but the colours is as Rune's own version of this has it.
    #[test]
    fn menus_open_where_runes_would() {
        let runes = |s: &State, cx: &mut rune::Cx<State>| {
            let mut layer = Vec::new();
            if let Some(request) = s.popup.as_ref().filter(|request| request.is_open()) {
                let _ = Menu::from_popup_menu(KEY, request, answer).build(&Kit::neutral(true), &mut layer);
            }
            crate::ui::window(s, cx).children(layer)
        };
        let places = |rt: &mut Runtime<State>, dropdown| {
            if dropdown {
                click(rt, "voice/input-device");
            } else {
                rt.update(|s, tx| s.server_menu(0, rune::PointerPress { x: 40.0, y: 700.0 }, tx));
            }
            settle(rt);
            rows(rt).into_iter().map(|(key, rect, _)| (key, rect)).collect::<Vec<_>>()
        };
        for dropdown in [true, false] {
            let ours = places(&mut app(), dropdown);
            assert!(ours.len() > 1);
            assert_eq!(ours, places(&mut app_with(runes), dropdown));
        }
    }
}
