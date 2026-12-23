//! Search: the magnifier in the channel header and the panel it opens beside the chat, the search
//! over the conversation list, and the bar under a channel that shows older messages.

use fireside_proto::TextMessage;
use fireside_proto::attachment::{self, MAX_PER_MESSAGE};
use rune::{Align, Color, El, ScrollSpec, Span, Tx, col, el, icon, rich, row, spacer, text};

use super::widgets::{Kind, button as push_button, dropdown, icon_button, input, separator, user_picture};
use super::{integrations, names};
use crate::icons;
use crate::schedule;
use crate::search::{CHANNEL_MENU, DM_INPUT, DmHit, DmHits, Excerpt, Found, INPUT};
use crate::state::{Server, State};
use crate::theme::{self, Palette};
use crate::voice_chat;

pub const WIDTH: f32 = 340.0;
const PAD: f32 = 12.0;

/// The magnifier at the right of the channel header, lit while the panel is open. `None` on a
/// server that can't be searched.
pub fn button(s: &State, server: &Server, p: &Palette) -> Option<El> {
    server.can_search().then(|| {
        let open = s.search_open();
        icon_button("chat/search", &icons::SEARCH, "Search messages", if open { p.text } else { p.muted }, p)
            .fill(if open { p.selected } else { Color::TRANSPARENT })
            .on_press(|s: &mut State, tx: &mut Tx| s.toggle_search(tx))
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
        .child(text("Search").font(theme::TITLE).color(p.text).single_line())
        .child(
            text(server.bookmark.name.clone()).font(theme::LABEL).color(p.faint).single_line().truncate_fade().shrink(),
        )
        .child(spacer())
        .child(
            icon_button("search/close", &icons::CLOSE, "Close search", p.muted, p)
                .on_press(|s: &mut State, _: &mut Tx| s.close_search()),
        );
    col()
        .key("search")
        .role("search")
        .label("Search messages")
        .w(WIDTH)
        .h_full()
        .fill(p.sidebar)
        .on_escape(|s: &mut State, _: &mut Tx| s.close_search())
        .child(header)
        .child(separator(p))
        .child(form(s, server, p))
        .child(separator(p))
        .child(
            col()
                .key("search/results")
                .w_full()
                .grow(1.0)
                .shrink()
                .scroll(ScrollSpec::default())
                .scroll_edge_fade(12.0)
                .padding(PAD)
                .gap(8.0)
                .children(results(s, server, p)),
        )
}

/// What to look for, and the filters.
fn form(s: &State, server: &Server, p: &Palette) -> El {
    let ui = &s.search;
    let words = input(&ui.text, INPUT, "Search messages", "Words or \u{201c}a phrase\u{201d}", p)
        .pt(12.0)
        .on_edit(|s: &mut State| &mut s.search.text)
        .on_submit(|s: &mut State, tx| s.submit_search(tx));
    let go = push_button("search/go", "Search", Kind::Primary, p)
        .h(40.0)
        .px(14.0)
        .on_press(|s: &mut State, tx: &mut Tx| s.submit_search(tx));

    let channel = match ui.channel.and_then(|id| server.channel(id)) {
        Some(c) => voice_chat::label(c),
        None => "Every channel".into(),
    };
    let channel = dropdown(CHANNEL_MENU, &channel, p)
        .h(34.0)
        .role("button")
        .label(format!("In: {channel}"))
        .on_press(|s: &mut State, tx: &mut Tx| s.search_channel_menu(tx));

    let from = match &ui.author {
        Some((uid, name)) => row()
            .w_full()
            .h(34.0)
            .pl(12.0)
            .pr(4.0)
            .gap(8.0)
            .center_y()
            .radius(8.0)
            .fill(p.chrome)
            .child(
                text(server.name_of(uid, name))
                    .font(theme::BODY)
                    .color(p.text)
                    .single_line()
                    .truncate_fade()
                    .grow(1.0)
                    .shrink(),
            )
            .child(
                icon_button("search/from/clear", &icons::CLOSE, "Anyone", p.muted, p)
                    .size(26.0, 26.0)
                    .on_press(|s: &mut State, _: &mut Tx| s.set_search_author(None)),
            ),
        None => small_input(&ui.from, "search/from", "From", "Anyone", p)
            .on_edit(|s: &mut State| &mut s.search.from)
            .on_submit(|s: &mut State, _| s.submit_search_author()),
    };
    let people: Vec<El> = s.search_people().into_iter().map(|(uid, name)| person(server, uid, name, p)).collect();

    let day = |edit, key, label, on_edit: fn(&mut State) -> &mut rune::TextEdit| {
        small_input(edit, key, label, "YYYY-MM-DD", p).on_edit(on_edit).on_submit(|s: &mut State, _| s.run_search())
    };
    let first = day(&ui.first_day, "search/first-day", "First day", |s| &mut s.search.first_day);
    let last = day(&ui.last_day, "search/last-day", "Last day", |s| &mut s.search.last_day);

    col()
        .w_full()
        .padding(PAD)
        .gap(8.0)
        .child(row().w_full().gap(8.0).child(col().grow(1.0).shrink().child(words)).child(go))
        .child(filter("In", channel, p))
        .child(filter("From", from, p))
        .children((!people.is_empty()).then(|| col().w_full().pl(LABEL_W).gap(1.0).children(people)))
        .child(filter(
            "Dates",
            row()
                .w_full()
                .gap(6.0)
                .center_y()
                .child(col().grow(1.0).shrink().child(first))
                .child(text("to").font(theme::LABEL).color(p.faint).single_line())
                .child(col().grow(1.0).shrink().child(last)),
            p,
        ))
}

const LABEL_W: f32 = 48.0;

fn filter(label: &str, control: El, p: &Palette) -> El {
    row()
        .w_full()
        .center_y()
        .child(text(label.to_owned()).font(theme::LABEL).color(p.muted).single_line().w(LABEL_W))
        .child(col().grow(1.0).shrink().child(control))
}

fn small_input(edit: &rune::TextEdit, key: &str, label: &str, placeholder: &str, p: &Palette) -> El {
    input(edit, key, label, placeholder, p).h(34.0).padding(7.0).pt(9.0)
}

/// Someone the "from" filter could mean.
fn person(server: &Server, uid: String, name: String, p: &Palette) -> El {
    // Two people can have the same name.
    let aside = uid.chars().take(8).collect::<String>();
    let color = server.user_by_uid(&uid).and_then(|u| server.name_color(&u.roles));
    let shown = names::colored(text(name.clone()).font(theme::BODY), color, p.text);
    row()
        .key(format!("search/person-{uid}"))
        .role("button")
        .label(format!("From {name}"))
        .w_full()
        .h(30.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(6.0)
        .hover_fill(p.hover)
        .child(shown.single_line().truncate_fade().grow(1.0).shrink())
        .child(text(aside).font(theme::MONO).color(p.faint).single_line())
        .on_press(move |s: &mut State, _: &mut Tx| s.set_search_author(Some((uid.clone(), name.clone()))))
}

pub fn note(message: &str, color: Color) -> El {
    text(message.to_owned()).font(theme::LABEL).color(color).w_full().wrap()
}

fn results(s: &State, server: &Server, p: &Palette) -> Vec<El> {
    let ui = &s.search;
    let mut out = Vec::new();
    if let Some(error) = &ui.error {
        out.push(note(error, p.warn).key("search/error"));
    }
    if ui.searching() {
        out.push(note("Searching\u{2026}", p.faint).key("search/searching"));
        return out;
    }
    let Some(results) = &ui.results else {
        if ui.error.is_none() {
            out.push(note(
                "Finds messages in every channel you can read here, newest first. You can also paste a link to a \
                 message to open it.",
                p.faint,
            ));
        }
        return out;
    };
    if results.found.is_empty() && results.next.is_none() {
        out.push(
            col()
                .key("search/none")
                .w_full()
                .pt(24.0)
                .gap(6.0)
                .items_center()
                .child(icon(&icons::SEARCH, 32.0).color(p.faint))
                .child(text("Nothing found").font(theme::TITLE).color(p.text))
                .child(note("Try fewer words, or fewer filters.", p.faint).align(Align::Center)),
        );
        return out;
    }
    let now = schedule::now();
    out.extend(results.found.iter().map(|f| card(s, server, f, "search/result", None, &now, p)));
    if results.next.is_some() {
        let label = if ui.loading_more() { "Loading\u{2026}" } else { "Show more" };
        out.push(
            push_button("search/more", label, Kind::Secondary, p)
                .w_full()
                .on_press(|s: &mut State, _: &mut Tx| s.search_more()),
        );
    }
    out
}

/// The matched words of an excerpt stand out.
fn excerpt(e: &Excerpt, p: &Palette) -> El {
    let spans = e.matches.iter().map(|r| Span::new(r.start, r.end).color(p.text).bg(p.mention, 2.0)).collect();
    rich(e.text.clone(), spans).font(theme::BODY).color(p.muted).w_full().wrap()
}

/// What the files on a message are called, which may be all there is to it.
fn files(m: &TextMessage, p: &Palette) -> Option<El> {
    let names: Vec<String> =
        m.attachments.iter().take(MAX_PER_MESSAGE).map(|a| attachment::clean_name(&a.name)).collect();
    (!names.is_empty()).then(|| {
        row()
            .w_full()
            .gap(5.0)
            .center_y()
            .child(icon(&icons::ATTACH, 13.0).color(p.faint))
            .child(text(names.join(", ")).font(theme::LABEL).color(p.faint).single_line().truncate_fade().shrink())
    })
}

/// A message in a list of them, with `mark` in its corner. Pressing it goes there.
pub fn card(s: &State, server: &Server, f: &Found, key: &str, mark: Option<El>, now: &jiff::Zoned, p: &Palette) -> El {
    let m = &f.message;
    let (id, channel, message) = (server.bookmark.id, m.channel, m.id);
    let author = server.user_by_uid(&m.author_uid);
    let pic = match author {
        Some(u) => user_picture(s, u, 24.0, false, p),
        None => integrations::author_picture(s, server, &m.author_uid, &m.author_nickname, 24.0, p),
    };
    let name = author.map_or(&m.author_nickname, |u| &u.nickname);
    let place = server.channel(channel).map_or(String::new(), |c| format!("{} \u{b7} ", voice_chat::label(c)));
    let when = schedule::describe_capitalized(&schedule::local(m.sent_at), now);
    col()
        .key(format!("{key}-{message}"))
        .role("button")
        .label(format!("Go to {name}'s message"))
        .w_full()
        .padding(10.0)
        .gap(6.0)
        .radius(8.0)
        .fill(p.bg)
        .hover_fill(p.hover)
        .border(1.0, p.separator)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(pic)
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .child(integrations::badged(
                            names::colored(
                                text(name.clone()).font(theme::TITLE),
                                author.and_then(|u| server.name_color(&u.roles)),
                                p.text,
                            )
                            .single_line()
                            .truncate_fade(),
                            &m.author_uid,
                            p,
                        ))
                        .child(
                            text(format!("{place}{when}"))
                                .font(theme::LABEL)
                                .color(p.faint)
                                .single_line()
                                .truncate_fade(),
                        ),
                )
                .children(mark),
        )
        .children((!f.excerpt.text.is_empty() || m.attachments.is_empty()).then(|| excerpt(&f.excerpt, p)))
        .children(files(m, p))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            // The panel closes with its server, so it's still the one in front.
            if let Some(index) = s.servers.iter().position(|s| s.bookmark.id == id) {
                s.open_message(index, channel, message, tx);
            }
        })
}

// ---------------------------------------------------------------------------------------------
// Older messages

/// At the top of a channel that shows older messages: the page before them.
pub fn show_older(s: &State, p: &Palette) -> Option<El> {
    (s.detached() && !s.at_start()).then(|| {
        row().w_full().center().child(
            push_button("chat/older", "Show older messages", Kind::Secondary, p)
                .h(30.0)
                .on_press(|s: &mut State, _: &mut Tx| s.show_older()),
        )
    })
}

/// Under a channel that shows older messages: the way forward.
pub fn detached_bar(s: &State, p: &Palette) -> Option<El> {
    s.detached().then(|| {
        row()
            .key("chat/detached")
            .w_full()
            .px(16.0)
            .py(6.0)
            .gap(8.0)
            .center_y()
            .fill(p.surface)
            .child(icon(&icons::CLOCK, 16.0).color(p.muted))
            .child(
                text("You're looking at older messages")
                    .font(theme::LABEL)
                    .color(p.text)
                    .single_line()
                    .truncate_fade()
                    .grow(1.0)
                    .shrink(),
            )
            .child(
                push_button("chat/newer", "Show newer", Kind::Secondary, p)
                    .h(28.0)
                    .on_press(|s: &mut State, _: &mut Tx| s.show_newer()),
            )
            .child(
                push_button("chat/latest", "Jump to latest", Kind::Primary, p)
                    .h(28.0)
                    .on_press(|s: &mut State, _: &mut Tx| s.show_latest()),
            )
    })
}

// ---------------------------------------------------------------------------------------------
// Direct messages

/// The search over the conversation list, once there's something to search.
pub fn dm_field(s: &State, p: &Palette) -> Option<El> {
    if s.dms.conversations.is_empty() {
        return None;
    }
    let mut field = small_input(&s.search.dm_text, DM_INPUT, "Search direct messages", "Search messages", p)
        .on_edit(|s: &mut State| &mut s.search.dm_text);
    let searching = !s.search.dm_text.text.is_empty();
    if searching {
        field = field.on_escape(|s: &mut State, _: &mut Tx| s.close_dm_search());
    }
    let mut bar = row().w_full().px(8.0).pt(8.0).gap(4.0).center_y().child(col().grow(1.0).shrink().child(field));
    if searching {
        bar = bar.child(
            icon_button("dms/search/clear", &icons::CLOSE, "Clear search", p.muted, p)
                .size(28.0, 28.0)
                .on_press(|s: &mut State, _: &mut Tx| s.close_dm_search()),
        );
    }
    Some(bar)
}

pub fn dm_results(s: &State, found: &DmHits, p: &Palette) -> Vec<El> {
    let mut out = vec![
        row()
            .w_full()
            .px(8.0)
            .pb(4.0)
            .gap(6.0)
            .child(el().pt(2.0).child(icon(&icons::LOCK, 12.0).color(p.faint)))
            .child(note("Searched on this device only.", p.faint)),
    ];
    if found.hits.is_empty() {
        out.push(note("Nothing found in your conversations.", p.muted).key("dms/search/none").px(8.0).py(4.0));
    }
    let now = schedule::now();
    out.extend(found.hits.iter().map(|hit| dm_result(s, hit, &now, p)));
    if found.more {
        out.push(note("Only the newest are listed. Add a word to narrow it down.", p.faint).padding(8.0));
    }
    out
}

fn dm_result(s: &State, hit: &DmHit, now: &jiff::Zoned, p: &Palette) -> El {
    let (peer, id) = (hit.peer.clone(), hit.id);
    let nickname = s.dms.conversations.get(&peer).map_or("", |c| c.contact.nickname.as_str());
    let who = if hit.outgoing { format!("You to {nickname}") } else { nickname.to_owned() };
    col()
        .key(format!("dms/hit-{}", crate::replies::dm_row_key(&id)))
        .role("button")
        .label(format!("Go to this message in your conversation with {nickname}"))
        .w_full()
        .padding(8.0)
        .gap(3.0)
        .radius(6.0)
        .hover_fill(p.hover)
        .child(text(who).font(theme::TITLE).color(p.text).single_line().truncate_fade())
        .child(
            text(schedule::describe_capitalized(&schedule::local(hit.sent_at), now))
                .font(theme::LABEL)
                .color(p.faint)
                .single_line(),
        )
        .child(excerpt(&hit.excerpt, p))
        .on_press(move |s: &mut State, tx: &mut Tx| s.open_dm_hit(&peer, id, tx))
}
