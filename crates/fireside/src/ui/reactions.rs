//! The reactions under a chat message: one chip per emoji with how many chose it, yours outlined
//! in the accent colour. Pressing one adds yours or takes it back; hovering says who reacted. While
//! the message is hovered, a last chip opens the picker to add another.

use fireside_proto::TextMessage;
use fireside_proto::reaction::{self, Key, Reaction};
use rune::{Color, El, TextStyle, Tx, el, icon, row, text};

use super::custom_emoji;
use crate::icons;
use crate::state::{Server, State, Status};
use crate::theme::{self, Palette};

/// Height of a reaction chip.
const CHIP_H: f32 = 26.0;

/// Key of the chip for `emoji` under message `id`. The server's own go by id, so a renamed one
/// keeps its chip.
pub fn chip_key(id: fireside_proto::MessageId, emoji: &str) -> String {
    match reaction::key(emoji) {
        Key::Server(e) => format!("msg-{id}/reaction/server-{e}"),
        Key::Standard(text) => format!("msg-{id}/reaction/{text}"),
    }
}

/// The row of reactions under `m`, if it has any. `active` (hovered, or the picker is reacting to
/// it) adds the chip that opens the picker.
pub fn under_message(s: &State, server: &Server, m: &TextMessage, active: bool, p: &Palette) -> Option<El> {
    if m.reactions.is_empty() || !server.supports(crate::reactions::SINCE) {
        return None;
    }
    let (channel, id) = (m.channel, m.id);
    let can_react = server.can_react(channel);
    let can_join = server.can_join_reactions(channel);
    let online = server.status == Status::Online;
    let mut chips = row().key(format!("msg-{id}/reactions")).w_full().flex_wrap().gap(4.0).pt(4.0);
    for r in &m.reactions {
        chips = chips.child(chip(s, server, m, r, online && (can_join || server.reacted(r)), p));
    }
    if active && can_react && m.reactions.len() < reaction::MAX_KINDS {
        let key = format!("msg-{id}/reaction-add");
        let add = el()
            .key(key.clone())
            .role("button")
            .label("Add reaction")
            .help("Add reaction")
            .size(34.0, CHIP_H)
            .center()
            .radius(8.0)
            .fill(p.surface)
            .hover_fill(p.raised)
            .child(icon(&icons::ADD_REACTION, 16.0).color(p.muted))
            .on_press(move |s: &mut State, tx: &mut Tx| s.open_reaction_picker(channel, id, key.clone(), tx));
        chips = chips.child(add);
    }
    Some(chips)
}

/// One emoji's chip. `enabled` when pressing it would do something: yours can always be taken
/// back, and others joined if you may join them.
fn chip(s: &State, server: &Server, m: &TextMessage, r: &Reaction, enabled: bool, p: &Palette) -> El {
    let (channel, id) = (m.channel, m.id);
    let mine = r.by(&s.me.uid);
    let tip = s.reactors(server, r);
    let (fill, border, count) =
        if mine { (p.mention, p.accent, p.mention_text) } else { (p.surface, Color::TRANSPARENT, p.muted) };
    let looked_up = r.emoji.clone();
    let mut c = row()
        .key(chip_key(id, &r.emoji))
        .role("button")
        .label(tip.clone())
        .help(tip)
        .h(CHIP_H)
        .px(7.0)
        .gap(5.0)
        .center_y()
        .radius(8.0)
        .fill(fill)
        .border(1.0, border)
        .child(glyph(s, server, &r.emoji, p))
        .child(text(r.count.to_string()).font(theme::LABEL_STRONG).color(count).single_line())
        // So the tooltip can name people who aren't online.
        .on_hover_change(move |s: &mut State, inside, _: &mut Tx| {
            if inside {
                s.look_up_reactors(channel, id, &looked_up);
            }
        });
    if enabled {
        let emoji = r.emoji.clone();
        c = c
            .hover_border(if mine { p.accent_hover } else { p.faint })
            .on_press(move |s: &mut State| s.toggle_reaction(channel, id, &emoji));
    }
    c
}

/// How a reaction's emoji draws: the emoji itself, the server's picture for one of its own, or
/// `:name:` for one it has since deleted.
fn glyph(s: &State, server: &Server, emoji: &str, p: &Palette) -> El {
    match reaction::key(emoji) {
        Key::Server(e) => match custom_emoji::by_id(custom_emoji::of(s, server.bookmark.id), e) {
            Some(e) => custom_emoji::picture(s, e, 18.0, p),
            None => text(s.reaction_name(server, emoji)).font(theme::LABEL).color(p.muted).single_line(),
        },
        Key::Standard(text_) => text(text_.to_owned()).font(TextStyle::new(16.0, 400.0)).single_line(),
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::{Command, CoreHandle};
    use fireside_proto::{ClientMsg, ServerMsg};
    use rune::{Env, Runtime};

    use super::*;

    /// The reactions asked for by the commands `next` hands out: (message, emoji, add).
    fn reacts(next: &mut dyn FnMut() -> Option<Command>) -> Vec<(i64, String, bool)> {
        std::iter::from_fn(next)
            .filter_map(|c| match c {
                Command::Send { msg: ClientMsg::React { message, emoji, add, .. }, .. } => Some((message, emoji, add)),
                _ => None,
            })
            .collect()
    }

    /// Pressing chips takes yours back or adds yours; the toolbar's button opens the picker on
    /// that message, and picking from it reacts.
    #[test]
    fn chips_and_the_picker_react() {
        let mut s = crate::offline_state();
        crate::reactions_chat(&mut s);
        let (core, mut rx) = CoreHandle::detached();
        let mut sent = move || rx.try_recv().ok();
        s.core = Some(core);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);

        rt.click(&chip_key(1, "🔥"));
        rt.frame(0.0);
        rt.click(&chip_key(1, "👀"));
        rt.frame(0.0);
        rt.click(&chip_key(1, "<:campfire:2>"));
        rt.frame(0.0);
        let want = [(1, "🔥".to_owned(), false), (1, "👀".to_owned(), true), (1, "<:campfire:2>".to_owned(), true)];
        assert_eq!(reacts(&mut sent), want, "yours comes off, others' you join");

        rt.state.hovered_message = Some(3);
        rt.frame(0.0);
        rt.click(&crate::reactions::button_key(3));
        rt.frame(0.0);
        let react = rt.state.chat.picker.as_ref().and_then(|p| p.react.as_ref()).map(|r| r.message);
        assert_eq!(react, Some(3));
        assert!(rt.find("emoji-picker").is_some());
        // Still up with the pointer gone from the message, so the picker keeps its place.
        rt.state.hovered_message = None;
        rt.frame(0.0);
        assert!(rt.find(&crate::reactions::button_key(3)).is_some());
        rt.click("emoji-picker/:campfire:");
        rt.frame(0.0);
        assert!(rt.state.chat.picker.is_none(), "picking closes it");
        assert_eq!(reacts(&mut sent), [(3, "<:campfire:2>".to_owned(), true)]);
        let recent = rt.state.settings.recent_emoji.first().map(|e| e.emoji.as_str());
        assert_eq!(recent, Some("campfire"), "a reaction counts as using the emoji");

        // One you've already used is left as it is.
        rt.state.hovered_message = Some(1);
        rt.frame(0.0);
        rt.click("msg-1/reaction-add");
        rt.frame(0.0);
        rt.click("emoji-picker/tab-server");
        rt.frame(0.0);
        rt.click("emoji-picker/:ember_blob:");
        rt.frame(0.0);
        assert_eq!(reacts(&mut sent), []);
    }

    /// Whether the message menu, opened on message `id`, has Add reaction.
    fn menu_reacts(rt: &mut Runtime<State>, id: i64) -> bool {
        let (x, y) = rt.find(&format!("msg-{id}")).expect("message on screen");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
        let found = rt.popup_menu().expect("the message menu").find("react").is_some();
        rt.resolve_popup(None).unwrap();
        rt.frame(0.0);
        found
    }

    /// Without Add new reactions, chips there still join and come off, and nothing offers another
    /// emoji: not the toolbar, the chip after the others, the menu, or a picker left open.
    #[test]
    fn without_the_permission_only_chips_react() {
        let mut s = crate::offline_state();
        crate::reactions_join_only(&mut s);
        s.servers[0].protocol = reaction::JOIN_SINCE;
        let (core, mut rx) = CoreHandle::detached();
        let mut sent = move || rx.try_recv().ok();
        s.core = Some(core);
        s.hovered_message = Some(1);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let offered = |rt: &Runtime<State>| {
            let button = crate::reactions::button_key(1);
            (rt.find(&button).is_some(), rt.find("msg-1/reaction-add").is_some())
        };
        assert_eq!(offered(&rt), (false, false));
        assert!(!menu_reacts(&mut rt, 1));

        rt.click(&chip_key(1, "🔥"));
        rt.frame(0.0);
        rt.click(&chip_key(1, "👀"));
        rt.frame(0.0);
        rt.click(&chip_key(1, "<:campfire:2>"));
        rt.frame(0.0);
        let want = [(1, "🔥".to_owned(), false), (1, "👀".to_owned(), true), (1, "<:campfire:2>".to_owned(), true)];
        assert_eq!(reacts(&mut sent), want);

        // Its last one goes just before the click: the chip goes, and the refusal shows.
        let from_server =
            |msg| fireside_core::Event::Server { server: 1, event: fireside_core::ServerEvent::Message(msg) };
        let kestrel = rt.state.servers[0].message(1, 1).unwrap().reactions[4].uids[0].clone();
        let gone = ServerMsg::Reacted { channel: 1, message: 1, emoji: "😂".into(), uid: kestrel, added: false };
        rt.click(&chip_key(1, "😂"));
        assert_eq!(reacts(&mut sent), [(1, "😂".to_owned(), true)]);
        rt.state.apply(from_server(gone));
        rt.state.apply(from_server(ServerMsg::Error { message: "that reaction isn't on the message now".into() }));
        rt.invalidate();
        rt.frame(0.0);
        assert!(rt.find(&chip_key(1, "😂")).is_none());
        assert_eq!(rt.state.current().unwrap().notice.as_deref(), Some("that reaction isn't on the message now"));

        // With it, they're back; a picker open when it's taken away goes, and stays closed when
        // it's given back.
        rt.state.servers[0].channels.iter_mut().find(|c| c.id == 1).unwrap().overwrites.clear();
        rt.state.hovered_message = Some(1);
        rt.invalidate();
        rt.frame(0.0);
        assert_eq!(offered(&rt), (true, true));
        assert!(menu_reacts(&mut rt, 1));
        rt.state.hovered_message = Some(1);
        rt.invalidate();
        rt.frame(0.0);
        rt.click("msg-1/reaction-add");
        rt.frame(0.0);
        assert!(rt.find("emoji-picker").is_some());
        let deny = fireside_proto::Overwrite {
            role: fireside_proto::EVERYONE_ROLE,
            allow: fireside_proto::Permissions::NONE,
            deny: fireside_proto::Permissions::ADD_REACTIONS,
        };
        for (overwrites, may) in [(vec![deny], false), (Vec::new(), true)] {
            let mut channels = rt.state.servers[0].channels.clone();
            channels.iter_mut().find(|c| c.id == 1).unwrap().overwrites = overwrites;
            rt.state.apply(from_server(ServerMsg::ChannelsUpdated(channels)));
            rt.invalidate();
            rt.frame(0.0);
            assert_eq!(rt.state.current().unwrap().can_react(1), may);
            assert!(rt.find("emoji-picker").is_none(), "may react: {may}");
        }
        assert_eq!(reacts(&mut sent), []);
    }

    /// A server from before joining was free wants the permission for that too, so only your own
    /// chips can be pressed there.
    #[test]
    fn an_older_server_needs_the_permission_to_join() {
        let mut s = crate::offline_state();
        crate::reactions_join_only(&mut s);
        s.servers[0].protocol = reaction::JOIN_SINCE - 1;
        let (core, mut rx) = CoreHandle::detached();
        s.core = Some(core);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        for emoji in ["👀", "<:campfire:2>", "🔥"] {
            rt.click(&chip_key(1, emoji));
            rt.frame(0.0);
        }
        assert_eq!(reacts(&mut || rx.try_recv().ok()), [(1, "🔥".to_owned(), false)]);
    }

    /// Losing the connection leaves the chips under the messages, with nothing to press.
    #[test]
    fn chips_stay_while_offline() {
        let mut s = crate::offline_state();
        crate::reactions_chat(&mut s);
        let (core, mut rx) = CoreHandle::detached();
        s.core = Some(core);
        let lost = fireside_core::ServerEvent::Disconnected { reason: "lost".into() };
        s.apply(fireside_core::Event::Server { server: 1, event: lost });
        s.hovered_message = Some(1);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("msg-1/reaction-add").is_none());
        for emoji in ["🔥", "👀"] {
            assert!(rt.find(&chip_key(1, emoji)).is_some());
            rt.click(&chip_key(1, emoji));
            rt.frame(0.0);
        }
        assert_eq!(reacts(&mut || rx.try_recv().ok()), []);
    }
}
