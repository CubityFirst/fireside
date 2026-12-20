//! "Leave server?": asked before a server is removed from the rail.

use rune::{Color, El, Tx, col, el, row, spacer, text};

use super::widgets::{Kind, button};
use crate::state::State;
use crate::theme::{self, Palette};

/// The confirmation over everything else, or `None` when nothing is being left.
pub fn overlay(s: &State, p: &Palette) -> Option<El> {
    let id = s.confirm_leave?;
    let server = s.servers.iter().find(|sv| sv.bookmark.id == id)?;
    let title = format!("Leave {}?", server.bookmark.name);
    let what = "It's removed from your server list and you're disconnected. \
                You can join again later with an invite.";
    let buttons = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(spacer())
        .child(button("leave-dialog/cancel", "Cancel", Kind::Ghost, p).on_press(|s: &mut State| s.confirm_leave = None))
        .child(
            button("leave-dialog/confirm", "Leave server", Kind::Danger, p)
                .on_press(move |s: &mut State| s.remove_server(id)),
        );
    let card = col()
        .key("leave-dialog")
        .role("dialog")
        .label(title.clone())
        .modal_tx(true, |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.confirm_leave = None
        })
        .w(420.0)
        .padding(22.0)
        .gap(20.0)
        .radius(12.0)
        .fill(p.surface)
        .border(1.0, p.separator)
        .shadow(8.0, 28.0, Color::BLACK.alpha(0.35))
        .child(text(title).font(theme::HEADING).color(p.text).w_full().wrap())
        .child(text(what).font(theme::BODY).color(p.muted).w_full().wrap())
        .child(buttons);
    Some(
        el().key("leave-dialog/scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(Color::BLACK.alpha(0.5))
            .center()
            .child(card),
    )
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use crate::state::{Page, ServerTab};

    fn runtime() -> Runtime<crate::state::State> {
        let mut s = crate::offline_state();
        crate::demo(&mut s);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn right_click(rt: &mut Runtime<crate::state::State>, key: &str) {
        let (x, y) = rt.find(key).expect(key);
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
    }

    /// Right-click a rail icon, Leave server, confirm: it's gone and the next one shows.
    #[test]
    fn leave_from_the_rail_asks_first() {
        let mut rt = runtime();
        rt.state.select(0);
        rt.frame(0.0);
        right_click(&mut rt, "rail/server-1");
        let menu = rt.popup_menu().expect("a menu opens");
        assert!(menu.find("settings").is_some() && menu.find("leave").is_some());
        rt.resolve_popup(Some("leave")).unwrap();
        rt.frame(0.0);
        assert_eq!(rt.state.servers.len(), 3, "nothing is removed before confirming");
        assert!(rt.find("leave-dialog").is_some());

        rt.click("leave-dialog/cancel");
        rt.frame(0.0);
        assert!(rt.find("leave-dialog").is_none());
        assert_eq!(rt.state.servers.len(), 3);

        right_click(&mut rt, "rail/server-1");
        rt.resolve_popup(Some("leave")).unwrap();
        rt.frame(0.0);
        rt.click("leave-dialog/confirm");
        rt.frame(0.0);
        let names: Vec<&str> = rt.state.servers.iter().map(|s| s.bookmark.name.as_str()).collect();
        assert_eq!(names, ["The Workshop", "Raid Group"]);
        assert_eq!(rt.state.selected, Some(0));
        assert_eq!(rt.state.page, Page::Server);
        assert!(rt.find("leave-dialog").is_none());
    }

    /// Leaving a server that isn't showing keeps the one that is.
    #[test]
    fn leaving_another_server_keeps_the_selection() {
        let mut rt = runtime();
        rt.state.select(2);
        rt.frame(0.0);
        right_click(&mut rt, "rail/server-1");
        rt.resolve_popup(Some("leave")).unwrap();
        rt.frame(0.0);
        rt.click("leave-dialog/confirm");
        rt.frame(0.0);
        assert_eq!(rt.state.current().map(|s| s.bookmark.name.as_str()), Some("Raid Group"));
    }

    /// Server settings from the menu of a server that isn't showing opens that server's.
    #[test]
    fn settings_from_the_rail() {
        let mut rt = runtime();
        rt.state.select(0);
        rt.frame(0.0);
        right_click(&mut rt, "rail/server-3");
        rt.resolve_popup(Some("settings")).unwrap();
        rt.frame(0.0);
        assert_eq!(rt.state.current().map(|s| s.bookmark.id), Some(3));
        assert_eq!(rt.state.page, Page::ServerSettings(ServerTab::Local));
    }
}
