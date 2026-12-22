//! Catching up: the `@` in the channel header and the list of mentions it opens beside the chat,
//! and in the chat, the line where unread messages begin and the bar that leads there.

use fireside_proto::TextMessage;
use rune::{Align, Color, El, ScrollSpec, Tx, col, el, icon, row, spacer, text};

use super::search::{WIDTH, card, note};
use super::widgets::{Kind, button as push_button, icon_button, ping_badge, separator};
use crate::icons;
use crate::reads::Line;
use crate::schedule;
use crate::state::{Server, State};
use crate::theme::{self, Palette};

const PAD: f32 = 12.0;
/// With fewer unread messages than this, all loaded, the line is likely on screen already.
const FAR: usize = 8;

/// The `@` at the right of the channel header, with how many unread messages here mention you.
/// `None` on a server that keeps no list.
pub fn button(s: &State, server: &Server, p: &Palette) -> Option<El> {
    server.keeps_reads().then(|| {
        let open = s.mentions_open();
        let unread = server.ping_total();
        let help = match unread {
            0 => "Mentions".to_owned(),
            1 => "Mentions, 1 unread".to_owned(),
            n => format!("Mentions, {n} unread"),
        };
        let button = icon_button("chat/mentions", &icons::AT, &help, if open { p.text } else { p.muted }, p)
            .fill(if open { p.selected } else { Color::TRANSPARENT })
            .on_press(|s: &mut State, _: &mut Tx| s.toggle_mentions());
        row().center_y().gap(2.0).child(button).children((unread > 0).then(|| ping_badge(unread, p)))
    })
}

pub fn panel(s: &State, server: &Server, p: &Palette) -> El {
    let header = row()
        .h(48.0)
        .w_full()
        .pl(PAD)
        .pr(8.0)
        .gap(8.0)
        .center_y()
        .child(text("Mentions").font(theme::TITLE).color(p.text).single_line())
        .child(
            text(server.bookmark.name.clone()).font(theme::LABEL).color(p.faint).single_line().truncate_fade().shrink(),
        )
        .child(spacer())
        .child(
            icon_button("mentions/close", &icons::CLOSE, "Close mentions", p.muted, p)
                .on_press(|s: &mut State, _: &mut Tx| s.close_mentions()),
        );
    let tab = |key: &str, label: &str, unread_only: bool| {
        let on = s.mentions.unread_only == unread_only;
        push_button(key, label, if on { Kind::Secondary } else { Kind::Ghost }, p)
            .h(30.0)
            .on_press(move |s: &mut State, _: &mut Tx| s.set_mentions_unread(unread_only))
    };
    let mut filters = row()
        .w_full()
        .px(PAD)
        .py(8.0)
        .gap(4.0)
        .center_y()
        .child(tab("mentions/all", "All", false))
        .child(tab("mentions/unread", "Unread", true))
        .child(spacer());
    if server.reads.any_unread() {
        let id = server.bookmark.id;
        filters = filters.child(
            push_button("mentions/read-all", "Mark all as read", Kind::Ghost, p)
                .h(30.0)
                .help(format!("Marks every channel on {} read, on all your devices", server.bookmark.name))
                .on_press(move |s: &mut State, _: &mut Tx| {
                    if let Some(index) = s.servers.iter().position(|s| s.bookmark.id == id) {
                        s.mark_all_read(index, None);
                    }
                }),
        );
    }
    col()
        .key("mentions")
        .role("region")
        .label("Mentions")
        .w(WIDTH)
        .h_full()
        .fill(p.sidebar)
        .on_escape(|s: &mut State, _: &mut Tx| s.close_mentions())
        .child(header)
        .child(separator(p))
        .child(filters)
        .child(separator(p))
        .child(
            col()
                .key("mentions/list")
                .w_full()
                .grow(1.0)
                .shrink()
                .scroll(ScrollSpec::default())
                .scroll_edge_fade(12.0)
                .padding(PAD)
                .gap(8.0)
                .children(list(s, server, p)),
        )
}

fn list(s: &State, server: &Server, p: &Palette) -> Vec<El> {
    let ui = &s.mentions;
    let Some(found) = &ui.list else { return vec![note("Loading\u{2026}", p.faint).key("mentions/loading")] };
    if found.is_empty() && ui.next.is_none() {
        let (title, about) = if ui.unread_only {
            ("You're all caught up", "New messages that mention you show up here.")
        } else {
            ("No mentions yet", "Messages that mention you, or a role you have, show up here.")
        };
        return vec![
            col()
                .key("mentions/none")
                .w_full()
                .pt(24.0)
                .gap(6.0)
                .items_center()
                .child(icon(&icons::AT, 32.0).color(p.faint))
                .child(text(title).font(theme::TITLE).color(p.text))
                .child(note(about, p.faint).align(Align::Center)),
        ];
    }
    let now = schedule::now();
    let mut out: Vec<El> = found
        .iter()
        .map(|f| {
            let new = server.reads.is_new(f.message.channel, f.message.id);
            let mark = new.then(|| el().size(8.0, 8.0).radius(4.0).fill(p.ping).label("Unread"));
            card(s, server, f, "mentions/message", mark, &now, p)
        })
        .collect();
    if ui.next.is_some() {
        let label = if ui.loading_more() { "Loading\u{2026}" } else { "Show more" };
        out.push(
            push_button("mentions/more", label, Kind::Secondary, p)
                .w_full()
                .on_press(|s: &mut State, _: &mut Tx| s.more_mentions()),
        );
    }
    out
}

// ---------------------------------------------------------------------------------------------
// In the chat

/// Which of `list`, a channel's loaded messages, the line goes above. `None` while it isn't among
/// them. `start`: the channel's oldest message is loaded.
fn place(line: &Line, list: &[TextMessage], start: bool) -> Option<usize> {
    let at = list.iter().position(|m| m.id >= line.first)?;
    (at > 0 || start || list[0].id == line.first).then_some(at)
}

/// The id of the message the line goes above, if it's loaded.
pub fn line_above(s: &State, list: &[TextMessage]) -> Option<i64> {
    place(s.new_line()?, list, s.at_start()).map(|at| list[at].id)
}

pub fn line(p: &Palette) -> El {
    let rule = || el().h(1.0).grow(1.0).shrink().fill(p.ping);
    row()
        .key("chat/new-messages")
        .role("separator")
        .label("New messages")
        .w_full()
        .px(8.0)
        .gap(8.0)
        .center_y()
        .child(rule())
        .child(text("New messages").font(theme::SECTION).color(p.ping).single_line())
        .child(rule())
}

fn count(n: u32) -> String {
    match n {
        1 => "1 new message".to_owned(),
        n if n > 99 => "99+ new messages".to_owned(),
        n => format!("{n} new messages"),
    }
}

/// Over the messages of a channel with more unread ones than fit: how many, and the way to the
/// first.
pub fn bar(s: &State, p: &Palette) -> Option<El> {
    let line = s.new_line().filter(|l| !l.hidden)?;
    let list = s.current()?.messages.get(&line.channel)?;
    if place(line, list, s.at_start()).is_some_and(|at| list.len() - at < FAR) {
        return None;
    }
    Some(
        row()
            .key("chat/new-bar")
            .w_full()
            .pl(16.0)
            .pr(8.0)
            .py(6.0)
            .gap(8.0)
            .center_y()
            .fill(p.surface)
            .child(
                text(count(line.count))
                    .font(theme::LABEL_STRONG)
                    .color(p.text)
                    .single_line()
                    .truncate_fade()
                    .grow(1.0)
                    .shrink(),
            )
            .child(
                push_button("chat/first-unread", "Jump to first unread", Kind::Primary, p)
                    .h(28.0)
                    .on_press(|s: &mut State, tx: &mut Tx| s.jump_to_new(tx)),
            )
            .child(
                icon_button("chat/new-bar/close", &icons::CLOSE, "Dismiss", p.muted, p)
                    .size(28.0, 28.0)
                    .on_press(|s: &mut State, _: &mut Tx| s.hide_new_bar()),
            ),
    )
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use super::*;

    #[test]
    fn the_line_goes_above_the_first_unread_message_only_when_thats_known() {
        let list = |ids: &[i64]| -> Vec<TextMessage> {
            ids.iter().map(|id| crate::chat_message(*id, "Wren", 0, "hi", None)).collect()
        };
        let line = Line { channel: 1, first: 10, count: 3, hidden: false };
        assert_eq!(place(&line, &list(&[8, 9, 10, 11]), false), Some(2));
        // Deleted since: above the next one.
        assert_eq!(place(&line, &list(&[8, 9, 12]), false), Some(2));
        assert_eq!(place(&line, &list(&[10, 11]), false), Some(0));
        // Further back than what's loaded, unless there's nothing further back.
        assert_eq!(place(&line, &list(&[11, 12]), false), None);
        assert_eq!(place(&line, &list(&[11, 12]), true), Some(0));
        assert_eq!(place(&line, &list(&[8, 9]), false), None);
        assert_eq!(place(&line, &[], true), None);
    }

    #[test]
    fn the_chat_header_fits_every_window() {
        const BUTTONS: [&str; 4] = ["chat/search", "chat/mentions", "chat/pins-button", "chat/members-toggle"];
        fn unread(s: &mut State) {
            crate::unread(s);
            s.servers[0].protocol = fireside_proto::PROTOCOL_VERSION;
        }
        fn mentions(s: &mut State) {
            unread(s);
            s.toggle_mentions();
        }
        fn search(s: &mut State) {
            unread(s);
            s.toggle_search(&mut Tx::default());
        }
        // The smallest window there is, and one with room for everything.
        for width in [940.0, 1240.0] {
            for (scene, panel) in [(unread as fn(&mut State), 232.0), (mentions, WIDTH), (search, WIDTH)] {
                let mut s = crate::offline_state();
                scene(&mut s);
                assert!(s.servers[0].ping_total() > 0, "with the badge");
                let name = "a-rather-long-channel-name";
                s.servers[0].channels.iter_mut().find(|c| c.id == 1).unwrap().name = name.into();
                let mut rt = Runtime::new(s, crate::ui::view, (width, 560.0), Env::new(true, 1.0));
                rt.frame(0.0);
                let mut right = 320.0;
                for key in BUTTONS {
                    let (x, _) = rt.find(key).expect(key);
                    assert!(x - 16.0 >= right, "{key} at {x} in {width}");
                    right = x + 16.0;
                }
                assert!(right <= width - panel, "ends at {right} in {width}");
            }
        }
    }
}
