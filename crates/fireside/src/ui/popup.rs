//! Right-click menus and dropdowns on Linux, which has none of its own for the app to open: Rune
//! hands over each [`rune::PopupMenu`] and the window draws it. Windows, macOS and browsers show
//! theirs without this.

use std::rc::Rc;

use rune::{El, PopupAnchor, PopupEntry, PopupItem, PopupMenuRequest, Tx, el};
use rune_kit::{Kit, Menu, MenuEntry, MenuItem, Placement};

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
        let menu = menu(request).surface_fill(p.surface).inner_border(1.0).border_color(p.separator);
        if let Some([x, y, w, h]) = request.anchor_rect() {
            // Stands in for the button that opens it, which is the app's own: the menu goes by the
            // element with this key. A choice that shows which one it has goes over the button.
            let h = if request.positioned().is_some() { 0.0 } else { h };
            layer.push(el().key(format!("{KEY}-trigger")).absolute(x, y).size(w, h).a11y_hidden());
        }
        menu.build_overlay(&kit, &mut layer);
    }
    layer
}

fn answer(s: &mut State, picked: Option<&str>, tx: &mut Tx) {
    s.popup = None;
    tx.resolve_popup_menu(picked);
}

/// What `Menu::from_popup_menu` makes, except that it leaves out which items are destructive.
fn menu(request: &PopupMenuRequest) -> Menu {
    let menu = Menu::new(KEY)
        .label(rune::labels::label(rune::Label::ContextMenu))
        .min_width(request.min_width().max(160.0))
        .open(true)
        .on_close_tx(|s: &mut State, tx: &mut Tx| answer(s, None, tx));
    let menu = match request.anchor_rect() {
        Some(_) => menu.gutter(if request.positioned().is_some() { 0.0 } else { 4.0 }),
        None => menu.at(request.point().x, request.point().y),
    };
    let menu = menu.placement(Placement::BottomStart);
    let menu = match request.anchor() {
        PopupAnchor::Key(button) => menu.focus_return(button.clone()),
        _ => menu,
    };
    let open = request.submenu_open_path().borrow().clone();
    entries(request, request.menu().entries(), &[], &open).into_iter().fold(menu, |menu, entry| match entry {
        MenuEntry::Item(item) => menu.item(*item),
        _ => menu.separator(),
    })
}

/// The entries of the menu at `path`, which has each submenu's place in the one it's in. `open` is
/// the path of the submenu that's open.
fn entries(request: &PopupMenuRequest, entries: &[PopupEntry], path: &[usize], open: &[usize]) -> Vec<MenuEntry> {
    let entry = |(place, entry): (usize, &PopupEntry)| match entry {
        PopupEntry::Item(entry) => MenuEntry::item(item(entry)),
        PopupEntry::Submenu { title, menu, enabled, .. } => {
            let path = [path, &[place]].concat();
            let places: Vec<String> = path.iter().map(usize::to_string).collect();
            let mut row = MenuItem::new(title).key(format!("{KEY}-sub-{}", places.join("-"))).disabled(!enabled);
            if let Some(key) = menu.access_key_char() {
                row = row.access_key(key);
            }
            let is_open = *enabled && open.starts_with(&path);
            let row = row.submenu(self::entries(request, menu.entries(), &path, open), is_open);
            let shown = request.submenu_open_path();
            MenuEntry::item(row.on_submenu(move |_: &mut State, open| {
                let mut shown = shown.borrow_mut();
                if open {
                    shown.clone_from(&path);
                } else if shown.starts_with(&path) {
                    shown.truncate(path.len() - 1);
                }
            }))
        }
        _ => MenuEntry::Separator,
    };
    entries.iter().enumerate().map(entry).collect()
}

fn item(entry: &PopupItem) -> MenuItem {
    let id: Rc<str> = entry.id().into();
    let mut row = MenuItem::new(entry.title())
        .key(format!("{KEY}-item-{id}"))
        .disabled(!entry.is_enabled())
        .danger(entry.is_destructive());
    if entry.is_checked() {
        row = row.checked(true);
    }
    if let Some(key) = entry.access_key_char() {
        row = row.access_key(key);
    }
    if let Some(shortcut) = entry.key_equivalent_shortcut() {
        row = row.shortcut(shortcut.menu_keycaps().join("+"));
    }
    if let Some(badge) = entry.badge_text() {
        row = row.badge(badge);
    }
    row.on_select_tx(move |s: &mut State, tx: &mut Tx| answer(s, Some(&id), tx))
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
