//! Server settings → Members: a table of everyone who has connected, online or not. Shown with
//! `ASSIGN_ROLES`; roles you outrank can be given and taken here, one member at a time from a
//! row's menu or in bulk from a selection, even while they're away. `PRUNE_MEMBERS` adds pruning.

use fireside_proto::{JoinMethod, Member, Permissions, Role};
use rune::{Color, El, Icon, Tx, col, el, icon, row, spacer, text};

use super::names;
use super::settings::card;
use super::widgets::{self, Kind, button, date, dropdown, input, picture};
use crate::icons;
use crate::state::{MemberColumn, MemberPage, Server, ServerForm, State, unix_now};
use crate::theme::{self, Palette};

/// Column widths. Name takes the rest.
const CHECK_W: f32 = 18.0;
const SINCE_W: f32 = 92.0;
const SEEN_W: f32 = 84.0;
const JOIN_W: f32 = 112.0;
const SECURITY_W: f32 = 60.0;
const ROLES_W: f32 = 124.0;
const MORE_W: f32 = 28.0;
const COL_GAP: f32 = 10.0;
const ROW_PX: f32 = 14.0;

pub fn page(s: &State, server: &Server, form: &ServerForm, p: &Palette) -> El {
    let search = input(&form.member_filter, "members/filter", "Search members", "Search by name, UID or role", p)
        .grow(1.0)
        .on_edit(|s: &mut State| &mut s.form_mut().member_filter);
    let mut top = row().w_full().gap(14.0).center_y().child(search);
    let Some(all) = &server.members else {
        return col()
            .w_full()
            .gap(16.0)
            .child(top)
            .child(card(p).child(text("Loading members…").font(theme::BODY).color(p.faint)));
    };
    let online = server.online_uids();
    let online = all.iter().filter(|m| online.contains(m.uid.as_str())).count();
    top = top.child(
        text(format!("{} {} · {online} online", all.len(), if all.len() == 1 { "member" } else { "members" }))
            .font(theme::LABEL)
            .color(p.faint)
            .single_line(),
    );
    if server.can(Permissions::PRUNE_MEMBERS) {
        top = top.child(
            button("members/prune", "Prune", Kind::Secondary, p)
                .help("Remove members who haven't been seen in a while")
                .on_press(|s: &mut State| s.open_prune()),
        );
    }

    let page = server.member_page(form);
    let mut content = col().w_full().gap(12.0).child(top);
    if let Some(notice) = &server.members_notice {
        content = content.child(notice_bar(notice, p));
    }
    let selected = s.selected_members().len();
    content = content.child(if selected > 0 {
        bulk_bar(selected, p)
    } else {
        row().w_full().h(40.0).center_y().child(
            text(if server.can(Permissions::ASSIGN_ROLES) {
                "Give and take roles ranked below your own, even from people who are offline. Tick members to change roles in bulk."
            } else {
                "You own this server. To hand it on, open the menu on someone's row."
            })
                .font(theme::LABEL)
                .color(p.faint)
                .grow(1.0)
                .shrink()
                .wrap(),
        )
    });
    content.child(table(s, server, form, &page, p)).child(footer(form, &page, p))
}

/// The table: header, then this page's rows.
fn table(s: &State, server: &Server, form: &ServerForm, page: &MemberPage, p: &Palette) -> El {
    let mut t = card(p).key("members/table").padding(0.0).gap(0.0);
    t = t.child(header(server, form, page, p));
    if page.matches.is_empty() {
        let why = if form.member_filter.text.trim().is_empty() {
            "Nobody has connected yet.".to_owned()
        } else {
            format!("No members match \u{201c}{}\u{201d}.", form.member_filter.text.trim())
        };
        return t.child(text(why).font(theme::BODY).color(p.faint).padding(18.0));
    }
    let rows = page.rows();
    for (i, m) in rows.iter().enumerate() {
        let last = i + 1 == rows.len();
        t = t.child(member_row(s, server, form, m, last, p));
    }
    t
}

fn header(server: &Server, form: &ServerForm, page: &MemberPage, p: &Palette) -> El {
    let selectable: Vec<&&Member> = page.rows().iter().filter(|m| server.can_assign_to(&m.uid, &m.roles)).collect();
    let chosen = selectable.iter().filter(|m| form.member_selection.contains(&m.uid)).count();
    let state = match chosen {
        0 => Tick::Off,
        n if n == selectable.len() => Tick::On,
        _ => Tick::Some,
    };
    let mut check = checkbox("members/select-page", "Select everyone on this page", state, p)
        .help("Select everyone on this page you can change");
    check = if selectable.is_empty() {
        check.disabled(true).dim(0.35)
    } else {
        check.on_press(|s: &mut State| s.toggle_member_page_selected())
    };
    let sort = form.member_sort;
    let heading = |column: MemberColumn, label: &str, width: Option<f32>| {
        let active = sort.column == column;
        let mut h = row()
            .key(format!("members/sort-{column:?}"))
            .role("button")
            .label(format!("Sort by {label}"))
            .h(28.0)
            .gap(2.0)
            .center_y()
            .child(
                text(label.to_uppercase())
                    .font(theme::SECTION)
                    .color(if active { p.text } else { p.faint })
                    .truncate_fade(),
            )
            .on_press(move |s: &mut State| s.sort_members_by(column));
        if active {
            let arrow = if sort.descending { &icons::SORT_DOWN } else { &icons::SORT_UP };
            h = h.child(icon(arrow, 16.0).color(p.text));
        }
        match width {
            Some(w) => h.w(w),
            None => h.grow(1.0).shrink(),
        }
    };
    row()
        .w_full()
        .h(40.0)
        .px(ROW_PX)
        .gap(COL_GAP)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.separator)
        .child(row().w(CHECK_W).center().child(check))
        .child(heading(MemberColumn::Name, "Name", None))
        .child(heading(MemberColumn::Since, "Member since", Some(SINCE_W)))
        .child(heading(MemberColumn::LastSeen, "Last seen", Some(SEEN_W)))
        .child(heading(MemberColumn::Join, "Joined with", Some(JOIN_W)))
        .child(heading(MemberColumn::Security, "Security", Some(SECURITY_W)))
        .child(heading(MemberColumn::Roles, "Roles", Some(ROLES_W)))
        .child(el().w(MORE_W))
}

fn member_row(s: &State, server: &Server, form: &ServerForm, m: &Member, last: bool, p: &Palette) -> El {
    let now = unix_now();
    let online = server.online(&m.uid);
    let manageable = server.can_assign_to(&m.uid, &m.roles);
    let ticked = manageable && form.member_selection.contains(&m.uid);

    let check_label = format!("Select {}", m.nickname);
    let mut check = checkbox(&format!("members/{}/select", m.uid), &check_label, ticked.into(), p);
    check = if manageable {
        let uid = m.uid.clone();
        check.on_press(move |s: &mut State| s.toggle_member_selected(&uid))
    } else {
        let why = if server.is_my_uid(&m.uid) {
            "That's you"
        } else if !server.can(Permissions::ASSIGN_ROLES) {
            "Changing roles needs the Assign roles permission"
        } else {
            "Ranked at or above you"
        };
        check.disabled(true).dim(0.35).help(why)
    };

    // Avatar with their status dot while they're online.
    let presence = server.person(&m.uid).filter(|_| online).map(|u| (u.shown_presence(), widgets::presence_words(u)));
    let avatar =
        widgets::with_presence(picture(s, m.avatar, &m.nickname, &m.uid, 32.0, false, p), 32.0, presence, p.sidebar, p);
    let name = names::colored(text(m.nickname.clone()).font(theme::BODY), server.name_color(&m.roles), p.text);
    let mut name_line = row().w_full().gap(6.0).center_y().child(name.truncate_fade().help(m.nickname.clone()));
    if server.is_my_uid(&m.uid) {
        name_line = name_line.child(text("you").font(theme::LABEL).color(p.faint).single_line());
    }
    if server.is_owner(&m.uid) {
        name_line = name_line.child(super::owner::badge(p));
    }
    name_line = name_line.children(super::timeouts::badge(server, &m.uid, p));
    let short_uid: String = m.uid.chars().take(12).collect();
    let name =
        row().grow(1.0).shrink().gap(10.0).center_y().child(avatar).child(
            col().grow(1.0).shrink().gap(1.0).child(name_line).child(
                text(format!("{short_uid}…")).font(theme::MONO).color(p.faint).truncate_fade().help(m.uid.clone()),
            ),
        );

    let since = text(ago(now - m.first_seen))
        .font(theme::LABEL)
        .color(p.muted)
        .truncate_fade()
        .help(format!("First connected {}", date(m.first_seen)));
    let seen = if online {
        text("Online").font(theme::LABEL).color(p.live).single_line()
    } else {
        text(ago(now - m.last_seen))
            .font(theme::LABEL)
            .color(p.muted)
            .truncate_fade()
            .help(format!("Last seen {}", date(m.last_seen)))
    };

    let more_key = format!("members/{}/more", m.uid);
    let uid = m.uid.clone();
    let anchor = more_key.clone();
    let more = el()
        .key(more_key)
        .role("button")
        .label(format!("More for {}", m.nickname))
        .help("More")
        .size(MORE_W, MORE_W)
        .radius(6.0)
        .center()
        .hover_fill(p.raised)
        .child(icon(&icons::MORE_VERT, 18.0).color(p.muted))
        .on_press(move |s: &mut State, tx: &mut Tx| s.member_menu(uid.clone(), &anchor, tx));

    let mut r = row()
        .key(format!("members/{}", m.uid))
        .w_full()
        .h(52.0)
        .px(ROW_PX)
        .gap(COL_GAP)
        .center_y()
        .hover_fill(if ticked { p.selected } else { p.hover })
        .child(row().w(CHECK_W).center().child(check))
        .child(name)
        .child(row().w(SINCE_W).child(since))
        .child(row().w(SEEN_W).child(seen))
        .child(row().w(JOIN_W).child(join_cell(&m.joined_via, p)))
        .child(row().w(SECURITY_W).child(security_cell(m.security_level, p)))
        .child(row().w(ROLES_W).child(roles_cell(server, m, p)))
        .child(more);
    if ticked {
        r = r.fill(p.selected);
    }
    if !last {
        r = r.border_sides([0.0, 0.0, 1.0, 0.0], p.separator);
    }
    r
}

/// How they first got in: an invite, a privilege key (its prefix and group), or unknown.
fn join_cell(how: &JoinMethod, p: &Palette) -> El {
    let (glyph, label, help): (Option<&'static Icon>, String, String) = match how {
        JoinMethod::Invite => (Some(&icons::LINK), "Invite".to_owned(), "Joined with an invite link".to_owned()),
        JoinMethod::PrivilegeKey { key, group } => (
            Some(&icons::KEY),
            format!("{key} \u{b7} {group}"),
            format!("Joined with privilege key {key}… for the {group} group"),
        ),
        JoinMethod::Unknown => (None, "Unknown".to_owned(), "Joined before the server recorded this".to_owned()),
    };
    let mut cell = row().w_full().gap(6.0).center_y().help(help);
    match glyph {
        Some(g) => {
            cell = cell
                .child(icon(g, 15.0).color(p.muted))
                .child(text(label).font(theme::LABEL).color(p.muted).truncate_fade());
        }
        None => cell = cell.child(text(label).font(theme::LABEL).color(p.faint).single_line()),
    }
    cell
}

/// Their identity's security level, as a small pill.
fn security_cell(level: u8, p: &Palette) -> El {
    row()
        .h(22.0)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .radius(11.0)
        .fill(p.surface)
        .help(format!("Identity security level {level}"))
        .child(icon(&icons::SHIELD, 12.0).color(p.faint))
        .child(text(level.to_string()).font(theme::LABEL).color(p.muted).single_line())
}

/// Their top role as a chip, then "+N" with the rest in its tooltip.
fn roles_cell(server: &Server, m: &Member, p: &Palette) -> El {
    let held: Vec<&Role> =
        server.sorted_roles().into_iter().filter(|r| !r.is_everyone() && m.roles.contains(&r.id)).collect();
    let Some((top, rest)) = held.split_first() else {
        return text("No roles").font(theme::LABEL).color(p.faint).single_line();
    };
    let mut cell = row().w_full().gap(4.0).center_y().child(chip(top, p));
    if !rest.is_empty() {
        let names: Vec<&str> = rest.iter().map(|r| r.name.as_str()).collect();
        cell = cell.child(
            el().h(22.0)
                .px(7.0)
                .center()
                .radius(11.0)
                .border(1.0, p.separator)
                .help(names.join(", "))
                .child(text(format!("+{}", rest.len())).font(theme::LABEL).color(p.muted).single_line()),
        );
    }
    cell
}

/// A role pill: colour dot and name.
fn chip(role: &Role, p: &Palette) -> El {
    row()
        .shrink()
        .h(22.0)
        .pl(8.0)
        .pr(9.0)
        .gap(6.0)
        .center_y()
        .radius(11.0)
        .fill(p.surface)
        .help(role.name.clone())
        .child(names::dot(role.name_color(), 8.0, p))
        .child(text(role.name.clone()).font(theme::LABEL).color(p.text).truncate_fade())
}

/// "N selected" with bulk role changes.
fn bulk_bar(count: usize, p: &Palette) -> El {
    row()
        .key("members/bulk")
        .w_full()
        .h(40.0)
        .pl(14.0)
        .pr(6.0)
        .gap(8.0)
        .center_y()
        .radius(10.0)
        .fill(p.raised)
        .child(text(format!("{count} selected")).font(theme::TITLE).color(p.text).single_line())
        .child(spacer())
        .child(
            menu_button("members/bulk-add", "Add role", p)
                .on_press(|s: &mut State, tx: &mut Tx| s.bulk_role_menu(true, "members/bulk-add", tx)),
        )
        .child(
            menu_button("members/bulk-remove", "Remove role", p)
                .on_press(|s: &mut State, tx: &mut Tx| s.bulk_role_menu(false, "members/bulk-remove", tx)),
        )
        .child(
            button("members/bulk-clear", "Clear", Kind::Ghost, p).on_press(|s: &mut State| s.clear_member_selection()),
        )
}

/// A button that opens a menu.
fn menu_button(key: &str, label: &str, p: &Palette) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .h(30.0)
        .pl(12.0)
        .pr(8.0)
        .gap(4.0)
        .center_y()
        .radius(8.0)
        .fill(p.surface)
        .hover_fill(p.hover)
        .child(text(label.to_owned()).font(theme::LABEL).color(p.text).single_line())
        .child(icon(&icons::CHEVRON_DOWN, 16.0).color(p.muted))
}

/// The outcome of the last prune, until dismissed.
fn notice_bar(notice: &str, p: &Palette) -> El {
    row()
        .key("members/notice")
        .w_full()
        .h(40.0)
        .pl(14.0)
        .pr(6.0)
        .gap(10.0)
        .center_y()
        .radius(10.0)
        .border(1.0, p.separator)
        .child(icon(&icons::CHECK, 16.0).color(p.live))
        .child(text(notice.to_owned()).font(theme::BODY).color(p.text).grow(1.0).truncate_fade())
        .child(
            el().key("members/notice-close")
                .role("button")
                .label("Dismiss")
                .help("Dismiss")
                .size(28.0, 28.0)
                .radius(6.0)
                .center()
                .hover_fill(p.hover)
                .child(icon(&icons::CLOSE, 14.0).color(p.muted))
                .on_press(|s: &mut State| s.dismiss_members_notice()),
        )
}

/// "Showing [12 ▾] members of N", then the page buttons.
fn footer(form: &ServerForm, page: &MemberPage, p: &Palette) -> El {
    let size = dropdown("members/page-size", &form.member_page_size.to_string(), p)
        .w(76.0)
        .h(32.0)
        .role("button")
        .label("Members per page")
        .on_press(|s: &mut State, tx: &mut Tx| s.member_page_size_menu("members/page-size", tx));
    let total = page.matches.len();
    let mut pages = row().gap(4.0).center_y();
    if page.pages > 1 {
        let current = page.page;
        let step = |key: &str, label: &str, glyph: &'static Icon, to: Option<usize>, before: bool| {
            let mut b = row()
                .key(key.to_owned())
                .role("button")
                .label(label.to_owned())
                .h(32.0)
                .px(8.0)
                .gap(2.0)
                .center_y()
                .radius(8.0);
            let words = text(label.to_owned()).font(theme::LABEL).color(p.muted).single_line();
            let arrow = icon(glyph, 18.0).color(p.muted);
            b = if before { b.child(arrow).child(words) } else { b.child(words).child(arrow) };
            match to {
                Some(to) => b.hover_fill(p.hover).on_press(move |s: &mut State| s.set_member_page(to)),
                None => b.disabled(true).dim(0.4),
            }
        };
        pages = pages.child(step("members/page-prev", "Previous", &icons::CHEVRON_LEFT, current.checked_sub(1), true));
        for slot in page_slots(current, page.pages) {
            pages = pages.child(match slot {
                Some(n) => {
                    let on = n == current;
                    el().key(format!("members/page-{n}"))
                        .role("button")
                        .label(format!("Page {}", n + 1))
                        .h(32.0)
                        .min_w(32.0)
                        .px(6.0)
                        .center()
                        .radius(8.0)
                        .fill(if on { p.accent } else { Color::TRANSPARENT })
                        .hover_fill(if on { p.accent } else { p.hover })
                        .child(
                            text((n + 1).to_string())
                                .font(theme::LABEL)
                                .color(if on { p.on_accent } else { p.muted })
                                .single_line(),
                        )
                        .on_press(move |s: &mut State| s.set_member_page(n))
                }
                None => text("…").font(theme::LABEL).color(p.faint).px(4.0),
            });
        }
        pages = pages.child(step(
            "members/page-next",
            "Next",
            &icons::CHEVRON_RIGHT,
            (current + 1 < page.pages).then_some(current + 1),
            false,
        ));
    }
    row()
        .key("members/footer")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(text("Showing").font(theme::LABEL).color(p.faint).single_line())
        .child(size)
        .child(
            text(format!("{} of {total}", if total == 1 { "member" } else { "members" }))
                .font(theme::LABEL)
                .color(p.faint)
                .single_line(),
        )
        .child(spacer())
        .child(pages)
}

/// Page buttons to show (from 0), `None` for a gap: the first and last, and those next to the
/// current one (four at either end).
fn page_slots(current: usize, pages: usize) -> Vec<Option<usize>> {
    let mut slots = Vec::new();
    for n in 0..pages {
        let near = n.abs_diff(current) <= 1 || (current < 3 && n < 4) || (current + 4 > pages && n + 4 >= pages);
        if n == 0 || n + 1 == pages || near {
            slots.push(Some(n));
        } else if slots.last() != Some(&None) {
            slots.push(None);
        }
    }
    slots
}

#[derive(Clone, Copy, PartialEq)]
enum Tick {
    Off,
    Some,
    On,
}

impl From<bool> for Tick {
    fn from(on: bool) -> Self {
        if on { Tick::On } else { Tick::Off }
    }
}

/// A square checkbox. `Some` (part of a group ticked) shows a dash.
fn checkbox(key: &str, label: &str, state: Tick, p: &Palette) -> El {
    let b = el().key(key.to_owned()).role("checkbox").label(label.to_owned()).size(18.0, 18.0).radius(5.0).center();
    match state {
        Tick::Off => b.checked(false).border(1.5, p.faint).hover_fill(p.hover),
        Tick::On => b.checked(true).fill(p.accent).child(icon(&icons::CHECK, 14.0).color(p.on_accent)),
        Tick::Some => b.checked_mixed().fill(p.accent).child(icon(&icons::MINUS, 14.0).color(p.on_accent)),
    }
}

/// "3 days ago"-style age of a timestamp, from its distance in seconds.
pub fn ago(secs: i64) -> String {
    let plural = |n: i64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match secs.max(0) {
        s if s < 60 => "just now".to_owned(),
        s if s < 3600 => plural(s / 60, "minute"),
        s if s < 86_400 => plural(s / 3600, "hour"),
        s if s < 2 * 86_400 => "yesterday".to_owned(),
        s if s < 30 * 86_400 => plural(s / 86_400, "day"),
        s if s < 365 * 86_400 => plural(s / (30 * 86_400), "month"),
        s => plural(s / (365 * 86_400), "year"),
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::{Event, ServerEvent};
    use fireside_proto::ServerMsg;
    use rune::{Env, Runtime};

    use super::{ago, page_slots};
    use crate::state::State;

    #[test]
    fn the_bulk_bar_counts_only_who_you_can_still_change() {
        let mut s = crate::offline_state();
        crate::members_bulk(&mut s);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let says = |rt: &Runtime<State>, words: &str| rt.elements().iter().any(|e| e.text.as_deref() == Some(words));
        assert!(says(&rt, "4 selected"));
        // One of them is given a role as high as yours.
        let mut moss = rt.state.servers[0].members.iter().flatten().find(|m| m.nickname == "Moss").unwrap().clone();
        moss.roles = vec![crate::ADMIN];
        let event = ServerEvent::Message(ServerMsg::MemberUpdated(moss));
        rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
        rt.frame(0.1);
        assert!(says(&rt, "3 selected"));
    }

    #[test]
    fn ages_read_naturally() {
        assert_eq!(ago(-5), "just now");
        assert_eq!(ago(61), "1 minute ago");
        assert_eq!(ago(3 * 3600), "3 hours ago");
        assert_eq!(ago(30 * 3600), "yesterday");
        assert_eq!(ago(5 * 86_400), "5 days ago");
        assert_eq!(ago(65 * 86_400), "2 months ago");
        assert_eq!(ago(400 * 86_400), "1 year ago");
        assert_eq!(ago(800 * 86_400), "2 years ago");
    }

    #[test]
    fn page_buttons_skip_the_middle() {
        let shown = |current, pages| -> Vec<String> {
            page_slots(current, pages).into_iter().map(|s| s.map_or("…".to_owned(), |n| (n + 1).to_string())).collect()
        };
        assert_eq!(shown(0, 1), ["1"]);
        assert_eq!(shown(0, 3), ["1", "2", "3"]);
        assert_eq!(shown(0, 10), ["1", "2", "3", "4", "…", "10"]);
        assert_eq!(shown(5, 10), ["1", "…", "5", "6", "7", "…", "10"]);
        assert_eq!(shown(9, 10), ["1", "…", "7", "8", "9", "10"]);
    }
}
