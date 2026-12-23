//! Messages waiting for a moderator, in the chat where they'd go, and Server settings → AutoMod.

use fireside_proto::automod::{HeldMessage, MAX_WORDS};
use fireside_proto::{Channel, MessageId, UserInfo};
use rune::{El, Tx, col, el, icon, row, text};

use super::settings::card;
use super::widgets::{Kind, button, field, icon_button, input};
use super::{attachments, markdown, reply, server as chat};
use crate::attach::Item;
use crate::icons;
use crate::state::{Server, ServerForm, ServerTab, State};
use crate::theme::{self, Palette};

/// Messages after the oldest one waiting that leave it in view, about.
const NEAR: usize = 8;

pub fn row_key(id: MessageId) -> String {
    format!("held-{id}")
}

/// One that's waiting: the message as it would look, and what to do about it. `author` if they're
/// online; `nicknames` as for any message, for what gets a mention chip.
pub fn held(
    s: &State,
    server: &Server,
    held: &HeldMessage,
    author: Option<&UserInfo>,
    nicknames: &[&str],
    p: &Palette,
) -> El {
    let m = &held.message;
    let (id, key) = (m.id, row_key(m.id));
    let (picture, heading) = chat::author(s, server, m, author, p);
    let mut content = col().grow(1.0).shrink().gap(3.0).child(heading);
    if !m.body.is_empty() {
        let chips = chat::chips(server, nicknames, m);
        content = content.child(markdown::message(s, (server.bookmark.id, id), &m.body, &chips, false, p));
    }
    let files = Item::of_channel(server.bookmark.id, m);
    content = content.children(attachments::under_message(s, &key, files, p));

    let moderates = server.moderates(m.channel);
    let why = match &held.words[..] {
        _ if !moderates => "Only you can see this until a moderator approves it.".to_owned(),
        [] => "Held by AutoMod. Only moderators and its author can see it.".to_owned(),
        words => format!("Held by AutoMod for {}. Only moderators and its author can see it.", quoted(words)),
    };
    let busy = server.automod.is_deciding(id);
    let decide = |name: &str, label: &str, kind, approve: bool| {
        let b = button(&format!("{key}/{name}"), label, kind, p).h(28.0);
        if busy { b.disabled(true).dim(0.5) } else { b.on_press(move |s: &mut State| s.review_held(id, approve)) }
    };
    let mut buttons = row().gap(8.0).pt(4.0);
    if moderates {
        buttons = buttons.child(decide("approve", "Approve", Kind::Primary, true));
        buttons = buttons.child(decide("decline", "Decline", Kind::Danger, false));
    } else if !server.timed_out() {
        buttons = buttons.child(decide("withdraw", "Delete", Kind::Secondary, false));
    }
    content = content
        .child(
            row()
                .w_full()
                .gap(6.0)
                .pt(2.0)
                .child(el().h(18.0).center().child(icon(&icons::SHIELD, 14.0).color(p.warn)))
                .child(text(why).font(theme::LABEL).color(p.muted).grow(1.0).shrink().wrap_anywhere()),
        )
        .children((moderates || !server.timed_out()).then_some(buttons));

    let mut all = col()
        .key(key.clone())
        .role("group")
        .label(format!("Message from {} waiting for approval", m.author_nickname))
        .w_full()
        .gap(2.0)
        .px(8.0)
        .py(6.0)
        .radius(6.0)
        .fill(p.warn.alpha(0.08))
        .border_sides([0.0, 0.0, 0.0, 2.0], p.warn);
    if let Some(answers) = &m.reply {
        all = all.child(reply::channel_preview(s, server, m, answers, p));
    }
    if s.replies.flashing(&key, crate::slow_mode::now_ms()) {
        all = all.fill(p.flash);
    }
    all.child(row().w_full().gap(12.0).child(picture).child(content))
}

/// Up to three of `words`, in quotes.
fn quoted(words: &[String]) -> String {
    let shown: Vec<String> = words.iter().take(3).map(|w| format!("\u{201c}{w}\u{201d}")).collect();
    match words.len() - shown.len() {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

fn waiting(count: usize) -> String {
    if count == 1 {
        "1 message waiting for approval".to_owned()
    } else {
        format!("{count} messages waiting for approval")
    }
}

/// Over a channel's messages when some further back are waiting for you, and the way there.
pub fn bar(s: &State, server: &Server, p: &Palette) -> Option<El> {
    let channel = server.text_channel?;
    let count = server.to_review(channel);
    let oldest = server.held_in(channel).next().filter(|_| count > 0)?.message.id;
    let list = server.messages.get(&channel)?;
    let shown = s.held_shown(server, channel).first().is_some_and(|h| h.message.id == oldest);
    if shown && list.iter().rev().take_while(|m| m.id > oldest).count() < NEAR {
        return None;
    }
    Some(
        row()
            .key("chat/held-bar")
            .w_full()
            .px(16.0)
            .py(6.0)
            .gap(8.0)
            .center_y()
            .fill(p.surface)
            .child(icon(&icons::SHIELD, 16.0).color(p.warn))
            .child(
                text(waiting(count))
                    .font(theme::LABEL_STRONG)
                    .color(p.text)
                    .single_line()
                    .truncate_fade()
                    .grow(1.0)
                    .shrink(),
            )
            .child(
                button("chat/held-show", "Show", Kind::Secondary, p)
                    .h(28.0)
                    .on_press(|s: &mut State, tx: &mut Tx| s.jump_to_held(tx)),
            ),
    )
}

/// How many messages in a channel are waiting for you, for its row in the sidebar.
pub fn badge(server: &Server, c: &Channel, p: &Palette) -> Option<El> {
    let count = server.to_review(c.id);
    (count > 0).then(|| {
        row()
            .key(format!("channel-{}/held", c.id))
            .gap(2.0)
            .center_y()
            .label(waiting(count))
            .help(waiting(count))
            .child(icon(&icons::SHIELD, 13.0).color(p.warn))
            .child(text(count.to_string()).font(theme::SECTION).color(p.warn).single_line())
    })
}

// ---------------------------------------------------------------------------------------------
// Server settings → AutoMod

pub fn page(server: &Server, form: &ServerForm, p: &Palette) -> El {
    let words = &server.automod.words;
    let note = |what: &str| card(p).child(text(what.to_owned()).font(theme::BODY).color(p.faint).w_full().wrap());
    let Some(list) = &words.list else {
        if !words.failed {
            return note("Loading the list…");
        }
        return note("The list couldn't be loaded.").child(row().child(
            button("automod/retry", "Try again", Kind::Secondary, p).on_press(|s: &mut State| {
                if let Some(index) = s.selected {
                    s.fetch_words(index);
                }
            }),
        ));
    };
    let about = "A message with one of these is held back. People who can delete messages see it in the chat and \
                 approve or decline it. Their own messages, webhooks, apps and direct messages aren't checked.";
    let hint = "Whole words count, in any case. Add * to match part of a word: bad* also holds \u{201c}badly\u{201d}. \
                Put commas between several.";
    let add = row()
        .w_full()
        .gap(8.0)
        .child(
            input(&form.automod_word, "automod/word", "Word or phrase", "Word or phrase", p)
                .grow(1.0)
                .on_edit(|s: &mut State| &mut s.form_mut().automod_word)
                .on_submit(|s: &mut State, _| s.add_words()),
        )
        .child(button("automod/add", "Add", Kind::Primary, p).h(40.0).on_press(|s: &mut State| s.add_words()));
    let mut top = card(p).child(text(about).font(theme::BODY).color(p.muted).w_full().wrap()).child(field(
        "Hold messages with",
        Some(hint),
        add,
        p,
    ));
    if server.can_open_tab(ServerTab::Audit) {
        let history = button("automod/history", "View history", Kind::Secondary, p)
            .help("What was decided about held messages, and changes to the list")
            .on_press(|s: &mut State| s.open_automod_history());
        top = top.child(row().child(history));
    }
    let content = col().w_full().gap(16.0).child(top);
    if list.is_empty() {
        return content.child(note("Nothing is on the list, so no messages are held.").key("automod/empty"));
    }
    let count = format!("{} of {MAX_WORDS}", list.len());
    let mut rows = card(p).key("automod/list").gap(2.0).child(
        row()
            .w_full()
            .center_y()
            .child(text("On the list").font(theme::TITLE).color(p.text).grow(1.0))
            .child(text(count).font(theme::LABEL).color(p.faint).single_line()),
    );
    for word in list {
        let gone = word.clone();
        let remove = icon_button(&format!("automod/remove-{word}"), &icons::TRASH, "Remove", p.danger, p)
            .on_press(move |s: &mut State| s.remove_word(gone.clone()));
        rows = rows.child(
            row()
                .key(format!("automod/word-{word}"))
                .w_full()
                .h(36.0)
                .pl(10.0)
                .pr(4.0)
                .gap(10.0)
                .center_y()
                .radius(8.0)
                .hover_fill(p.hover)
                .child(
                    text(word.clone()).font(theme::BODY).color(p.text).single_line().truncate_fade().grow(1.0).shrink(),
                )
                .child(remove),
        );
    }
    content.child(rows)
}
