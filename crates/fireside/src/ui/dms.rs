//! Direct messages: conversation list | chat.
//!
//! Message rows follow the channel chat's look (`ui/server.rs`). They're drawn here rather than
//! shared because channel chat rendering is being reworked (markdown, embeds); fold them
//! together once that settles.

use fireside_core::dm::{Conversation, DmMessage};
use rune::{Color, El, ScrollSpec, Tx, col, el, icon, row, spacer, text, text_input};

use super::server::user_panel;
use super::rows::{self, List, Row};
use super::widgets::{self, separator};
use super::{attachments, reply};
use crate::attach::{Item, Spot};
use crate::icons;
use crate::replies::{DM_SCROLL, dm_row_key};
use crate::state::State;
use crate::theme::{self, Palette};

/// The message box.
pub const COMPOSER: &str = "dms/composer";

pub fn page(s: &State, window: f32, p: &Palette) -> El {
    row().w_full().h_full().child(sidebar(s, p)).child(chat(s, window, p))
}

// ---------------------------------------------------------------------------------------------
// Conversation list

fn sidebar(s: &State, p: &Palette) -> El {
    let header = row()
        .key("dms/header")
        .h(48.0)
        .w_full()
        .px(16.0)
        .center_y()
        .child(text("Direct messages").font(theme::TITLE).color(p.text).single_line());
    let mut list = col().key("dms/list").w_full().py(6.0).px(8.0).gap(1.0);
    let found = s.dm_hits();
    // The conversations make way for what was found in them.
    let conversations = if found.is_some() { Vec::new() } else { s.dms.sorted() };
    if let Some(found) = found {
        list = list.children(super::search::dm_results(s, &found, p));
    } else if conversations.is_empty() {
        list = list.child(
            text("No conversations yet. Right-click someone on a server and choose Message.")
                .font(theme::LABEL)
                .color(p.faint)
                .w_full()
                .wrap()
                .padding(8.0),
        );
    }
    for c in conversations {
        let selected = s.dms.selected.as_deref() == Some(c.contact.uid.as_str());
        list = list.child(conversation_row(s, c, selected, p));
    }
    col()
        .key("dms/sidebar")
        .w(248.0)
        .h_full()
        .fill(p.sidebar)
        .child(header)
        .child(separator(p))
        .children(super::search::dm_field(s, p))
        .child(col().w_full().grow(1.0).shrink().scroll(ScrollSpec::default()).child(list))
        .child(user_panel(s, p))
}

/// The last message, as a one-line preview.
fn preview(c: &Conversation) -> String {
    let Some(m) = c.messages.last() else { return "No messages yet".into() };
    let mut body: String = m.body.split_whitespace().collect::<Vec<_>>().join(" ");
    if body.is_empty() {
        body = m.attachments.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
    }
    match (m.outgoing, m.queued()) {
        (true, true) => format!("Queued: {body}"),
        (true, false) => format!("You: {body}"),
        (false, _) => body,
    }
}

fn conversation_row(s: &State, c: &Conversation, selected: bool, p: &Palette) -> El {
    let uid = c.contact.uid.clone();
    let unread = c.unread > 0;
    let mut r = row()
        .key(format!("dms/conversation-{uid}"))
        .role("button")
        .label(format!("Conversation with {}", c.contact.nickname))
        .w_full()
        .h(48.0)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .fill(if selected { p.selected } else { Color::TRANSPARENT })
        .hover_fill(if selected { p.selected } else { p.hover })
        .child(contact_picture(s, c, 32.0, if selected { p.selected } else { p.sidebar }, p))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(1.0)
                .child(
                    text(c.contact.nickname.clone())
                        .font(if unread { theme::TITLE } else { theme::BODY })
                        .color(if selected || unread { p.text } else { p.muted })
                        .single_line(),
                )
                .child(
                    text(preview(c))
                        .font(theme::LABEL)
                        .color(if unread { p.muted } else { p.faint })
                        .single_line()
                        .truncate_fade(),
                ),
        );
    if unread {
        r = r.child(unread_pill(c.unread, p));
    }
    r.on_press(move |s: &mut State, tx: &mut Tx| {
        tx.instant();
        s.select_dm(&uid)
    })
}

/// A contact's picture with their status dot, as the servers you share with them show it. No
/// dot while none does.
fn contact_picture(s: &State, c: &Conversation, size: f32, bezel: Color, p: &Palette) -> El {
    let picture = widgets::picture(s, c.contact.avatar, &c.contact.nickname, &c.contact.uid, size, false, p);
    let presence = s.presence_of(&c.contact.uid).map(|presence| (presence, presence.label()));
    widgets::with_presence(picture, size, presence, bezel, p)
}

/// A red count, like the badge on the rail's direct messages button.
pub fn unread_pill(count: u32, p: &Palette) -> El {
    let label = if count > 99 { "99+".to_owned() } else { count.to_string() };
    el().h(18.0)
        .min_w(18.0)
        .px(5.0)
        .radius(9.0)
        .center()
        .fill(p.danger)
        .child(text(label).font(theme::SECTION).color(rune::oklch(0.99, 0.0, 0.0)).single_line())
}

// ---------------------------------------------------------------------------------------------
// Chat

fn chat(s: &State, window: f32, p: &Palette) -> El {
    let Some(c) = s.dms.current() else {
        return col()
            .key("dms/chat")
            .grow(1.0)
            .shrink()
            .h_full()
            .fill(p.bg)
            .center()
            .gap(10.0)
            .child(icon(&icons::CHAT, 40.0).color(p.faint))
            .child(
                text("Pick a conversation, or start one from someone's right-click menu.")
                    .font(theme::BODY)
                    .color(p.faint),
            );
    };
    let uid = &c.contact.uid;
    let reachable = s.dms.reachable.contains(uid);
    let routes = s.dm_routes(uid);

    let reach = if reachable {
        text(route_label(&routes)).font(theme::LABEL).color(p.faint).single_line().shrink().help(format!(
            "Messages are handed to these servers to pass on. A server confirms it has stored one, not that {} got \
             it.",
            c.contact.nickname
        ))
    } else {
        text("Not on any server you're connected to").font(theme::LABEL).color(p.warn).single_line().shrink()
    };
    let header = row()
        .key("dms/chat-header")
        .h(48.0)
        .w_full()
        .px(16.0)
        .gap(10.0)
        .center_y()
        .child(contact_picture(s, c, 26.0, p.bg, p))
        .child(text(c.contact.nickname.clone()).font(theme::TITLE).color(p.text).single_line())
        .child(
            row()
                .gap(4.0)
                .center_y()
                .help(format!(
                    "End-to-end encrypted to the identity {uid}. Servers pass messages along but can't read them."
                ))
                .child(icon(&icons::LOCK, 14.0).color(p.faint))
                .child(text(short_uid(uid)).font(theme::MONO).color(p.faint).single_line()),
        )
        .child(el().w(1.0).h(20.0).fill(p.separator))
        .child(reach)
        .child(spacer());

    let mut body = col().key("dms/chat").grow(1.0).shrink().h_full().fill(p.bg).child(header).child(separator(p));
    if !reachable {
        body = body.child(unreachable_banner(&c.contact.nickname, c.has_queued(), p));
    }
    if let Some(problem) = s.dms.problems.get(uid) {
        body = body.child(
            text(format!("Not sent yet. {problem}")).font(theme::LABEL).color(p.warn).px(16.0).py(6.0).w_full().wrap(),
        );
    }
    if let Some(reason) = s.dms.unsaved.get(uid) {
        let warning = format!("Couldn't save this conversation: {reason}");
        body = body.child(text(warning).font(theme::LABEL).color(p.warn).px(16.0).py(6.0).w_full().wrap());
    }

    let mut messages = col().w_full().gap(12.0).px(8.0).py(16.0).child(conversation_start(s, c, p));
    if !c.messages.is_empty() {
        let now = crate::slow_mode::now_ms();
        let of_message = |(i, m): (usize, &DmMessage)| Row {
            id: u128::from_le_bytes(m.id),
            gap: if i == 0 { 0.0 } else { 12.0 },
            height: None,
            look: rows::look((m.queued(), m.files_lost(), m.attachments.len())),
            keep: s.replies.dm_hovered == Some(m.id),
        };
        let list = List {
            name: DM_SCROLL,
            of: rows::look(&c.contact.uid),
            width: window,
            below: 16.0,
            from_bottom: true,
        };
        messages = messages.child(s.rows.rows(
            list,
            &c.messages.iter().enumerate().map(of_message).collect::<Vec<_>>(),
            |i| c.messages[i].body.contains("://") || !c.messages[i].attachments.is_empty(),
            |i| dm_row_key(&c.messages[i].id),
            |i| message_row(s, c, &c.messages[i], now, p),
        ));
    }

    let field = text_input(&s.dms.draft, theme::BODY)
        .key(COMPOSER)
        .label("Message")
        .placeholder(format!("Message @{}", c.contact.nickname), p.faint)
        .color(p.text)
        .grow(1.0)
        .h(44.0)
        .padding(12.0)
        .on_edit(|s: &mut State| &mut s.dms.draft)
        .on_input_key(|s: &mut State, event, _: &mut Tx| s.dm_reply_key(event))
        .on_input_paste(|s: &mut State, content, _| s.paste_attachments(content))
        .on_submit(|s: &mut State, _| s.send_dm());
    let spot = Spot::Dm(uid.clone());
    let attach = attachments::attach_button(s, &spot, true, p);
    let mut composer = row()
        .grow(1.0)
        .shrink()
        .h(44.0)
        .center_y()
        .radius(10.0)
        .fill(p.surface)
        .children(attach.map(|b| row().pl(5.0).child(b).child(super::voice_messages::record_button(s, &spot, true, p))))
        .child(field);
    if let Some(bar) = reply::dm_bar(s, c, p) {
        composer = col().grow(1.0).shrink().child(bar).child(composer.w_full().corners([0.0, 0.0, 10.0, 10.0]));
    }

    let scroll = col()
        .key(DM_SCROLL)
        .w_full()
        .grow(1.0)
        .shrink()
        .scroll(ScrollSpec { stick_bottom: true })
        .scroll_edge_fade(16.0)
        .child(messages);
    let body = body
        .child(s.rows.watch(DM_SCROLL, scroll))
        .children(attachments::tray(s, &spot, p))
        .child(row().w_full().px(16.0).pb(16.0).child(composer));
    attachments::drop_target(body).children(attachments::drop_hint(s, &spot, &c.contact.nickname, p))
}

fn short_uid(uid: &str) -> String {
    uid.chars().take(8).collect()
}

/// The header's line about where messages to this contact go. It says "sent", never
/// "delivered": a server confirms only that it took a message, and it could be lying or lose it.
/// Nothing from the contact's own client says a message arrived.
fn route_label(routes: &[String]) -> String {
    let via = if routes.is_empty() { "a connected server".to_owned() } else { routes.join(", ") };
    format!("Sent through {via}")
}

fn unreachable_banner(nickname: &str, queued: bool, p: &Palette) -> El {
    let what = if queued { "Your queued messages" } else { "Messages you send" };
    row()
        .key("dms/unreachable")
        .w_full()
        .px(16.0)
        .py(10.0)
        .gap(10.0)
        .center_y()
        .fill(rune::oklcha(0.80, 0.14, 85.0, 0.10))
        .child(icon(&icons::CLOCK, 18.0).color(p.warn))
        .child(
            text(format!(
                "{nickname} isn't on any server you're connected to. {what} wait on this device and go out when you \
                 connect to a server you share."
            ))
            .font(theme::LABEL)
            .color(p.text)
            .grow(1.0)
            .shrink()
            .wrap(),
        )
}

/// The top of the history: who this is and what protects it.
fn conversation_start(s: &State, c: &Conversation, p: &Palette) -> El {
    col()
        .w_full()
        .gap(8.0)
        .px(8.0)
        .pb(8.0)
        .child(widgets::picture(s, c.contact.avatar, &c.contact.nickname, &c.contact.uid, 64.0, false, p))
        .child(text(c.contact.nickname.clone()).font(theme::HERO).color(p.text))
        .child(
            text(format!(
                "This is the start of your direct messages with {}. They're end-to-end encrypted: the servers you \
                 share store and pass them along but can't read them.",
                c.contact.nickname
            ))
            .font(theme::BODY)
            .color(p.muted)
            .w_full()
            .wrap(),
        )
        .child(text(format!("UID {}", c.contact.uid)).font(theme::MONO).color(p.faint).selectable(true))
}

fn message_row(s: &State, c: &Conversation, m: &DmMessage, now: i64, p: &Palette) -> El {
    let (avatar, name, seed) = if m.outgoing {
        (s.me.avatar, s.me.nickname.clone(), s.me.uid.clone())
    } else {
        (c.contact.avatar, c.contact.nickname.clone(), c.contact.uid.clone())
    };
    let heading = row().gap(8.0).center_y().child(text(name.clone()).font(theme::TITLE).color(p.text)).child(
        text(super::timestamp::header(m.sent_at))
            .font(theme::LABEL)
            .color(p.faint)
            .single_line()
            .help(super::timestamp::full(m.sent_at)),
    );
    let mut content = col().grow(1.0).shrink().gap(3.0).child(heading);
    if !m.body.is_empty() || m.attachments.is_empty() {
        content = content.child(
            super::markdown::with_message_links(s, &m.body, p)
                .font(theme::BODY)
                .color(if m.queued() { p.muted } else { p.text })
                .w_full()
                .wrap()
                .selectable(true),
        );
    }
    let files = Item::of_dm(&c.contact.uid, m);
    let row_key = dm_row_key(&m.id);
    content = content.children(attachments::under_message(s, &row_key, files, p));
    if m.files_lost() {
        content = content.child(
            row().gap(5.0).center_y().child(icon(&icons::INFO, 13.0).color(p.danger)).child(
                text("Not sent: no server has its files any more. Send them again.")
                    .font(theme::LABEL)
                    .color(p.danger)
                    .shrink()
                    .wrap(),
            ),
        );
    } else if m.queued() {
        content = content.child(
            row()
                .gap(5.0)
                .center_y()
                .help("Not on any server yet. It goes out when you connect to a server you share.")
                .child(icon(&icons::CLOCK, 13.0).color(p.warn))
                .child(text("Queued on this device").font(theme::LABEL).color(p.warn)),
        );
    }
    let key = row_key;
    let id = m.id;
    let mut msg = col().key(key.clone()).w_full().gap(2.0).px(8.0).py(2.0).radius(6.0).hover_fill(p.hover);
    if let Some(answers) = &m.reply {
        msg = msg.child(reply::dm_preview(s, c, m, answers, p));
    }
    msg = msg
        .child(row().w_full().gap(12.0).child(widgets::picture(s, avatar, &name, &seed, 38.0, false, p)).child(content))
        .on_hover_change(move |s: &mut State, inside, _: &mut Tx| s.hover_dm(id, inside))
        .on_secondary_press(move |s: &mut State, at, tx: &mut Tx| s.dm_message_menu(id, at, tx));
    if s.replies.flashing(&key, now) {
        msg = msg.fill(p.flash);
    }
    if s.replies.dm_hovered == Some(id) {
        let button = reply::button(format!("{key}/reply-button"), p)
            .on_press(move |s: &mut State, tx: &mut Tx| s.dm_reply_to(id, tx));
        let actions = row()
            .key(format!("{key}/actions"))
            .padding(2.0)
            .radius(8.0)
            .fill(p.surface)
            .border(1.0, p.separator)
            .shadow(2.0, 8.0, Color::BLACK.alpha(0.3))
            .child(button);
        msg = msg.child(actions.pin(None, Some(-14.0), Some(12.0), None));
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server's confirmation isn't proof the contact has the message, so the header mustn't
    /// claim it.
    #[test]
    fn the_route_line_says_sent_and_never_delivered() {
        assert_eq!(route_label(&["Night Owls".into(), "Raid HQ".into()]), "Sent through Night Owls, Raid HQ");
        assert_eq!(route_label(&[]), "Sent through a connected server");
    }
}
