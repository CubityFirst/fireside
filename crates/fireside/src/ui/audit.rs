//! Server settings → Audit log. All the text people typed is drawn as it is: no markup, links or
//! pings.

use fireside_proto::audit::{AuditEntry, AuditFilter, AuditKind, KEPT_DAYS};
use fireside_proto::{ImageHash, automod, bans, timeouts};
use rune::{El, InlineIcon, Span, col, el, icon, rich, row, text};

use super::settings::card;
use super::widgets::{Kind, button, picture, segment, segments};
use crate::audit::{details, sentence};
use crate::icons;
use crate::state::{Server, State, unix_now};
use crate::theme::{self, Palette};

pub fn page(s: &State, server: &Server, p: &Palette) -> El {
    let log = &server.audit;
    let has_timeouts = server.supports(timeouts::SINCE);
    let removals = if has_timeouts { "Kicks, bans and timeouts" } else { "Kicks and bans" };
    let mut filters =
        vec![(AuditFilter::All, "All"), (AuditFilter::Members, removals), (AuditFilter::Channels, "Channels")];
    if server.supports(automod::SINCE) {
        filters.push((AuditFilter::Automod, "AutoMod"));
    }
    let filters = filters.into_iter().map(|(filter, label)| {
        segment(format!("audit/filter-{filter:?}"), label, log.filter == filter, p)
            .role("radio")
            .checked(log.filter == filter)
            .on_press(move |s: &mut State| s.filter_audit(filter))
    });
    let top = row().w_full().gap(14.0).center_y().child(segments(filters.collect(), p)).child(
        text(format!("Entries are kept for {KEPT_DAYS} days."))
            .font(theme::LABEL)
            .color(p.faint)
            .grow(1.0)
            .shrink()
            .wrap(),
    );
    let content = col().w_full().gap(12.0).child(top);
    let note = |what: &str| card(p).child(text(what.to_owned()).font(theme::BODY).color(p.faint).w_full().wrap());
    if !log.loaded {
        return content.child(if log.failed {
            note("The audit log couldn't be loaded.").child(row().child(retry(p)))
        } else {
            note("Loading the audit log…")
        });
    }
    let mut content = content;
    if !log.entries.is_empty() {
        let mut list = card(p).key("audit/list").padding(0.0).gap(0.0);
        for (i, entry) in log.entries.values().rev().enumerate() {
            list = list.child(entry_row(s, server, entry, i + 1 == log.entries.len(), p));
        }
        content = content.child(list);
    } else if log.next.is_none() {
        let nothing = match log.filter {
            AuditFilter::All => "Nothing has been logged yet.",
            AuditFilter::Members if has_timeouts => "No kicks, bans or timeouts have been logged.",
            AuditFilter::Members => "No kicks or bans have been logged.",
            AuditFilter::Channels => "No changes to channels have been logged.",
            AuditFilter::Automod => "No messages AutoMod held have been decided on, and its list hasn't changed.",
        };
        content = content.child(note(nothing).key("audit/empty"));
    }
    if log.failed {
        return content.child(note("Older entries couldn't be loaded.").child(row().child(retry(p))));
    }
    if log.next.is_none() {
        return content;
    }
    let (label, busy) = if log.loading { ("Loading…", true) } else { ("Show more", false) };
    let more = button("audit/more", label, Kind::Secondary, p);
    content.child(row().child(if busy { more.disabled(true).dim(0.5) } else { more.on_press(fetch) }))
}

/// Asks again for the page that didn't come.
fn retry(p: &Palette) -> El {
    button("audit/retry", "Try again", Kind::Secondary, p).on_press(fetch)
}

fn fetch(s: &mut State) {
    if let Some(index) = s.selected {
        s.fetch_audit(index);
    }
}

/// What happened, why, what exactly changed, and when.
fn entry_row(s: &State, server: &Server, e: &AuditEntry, last: bool, p: &Palette) -> El {
    let said = sentence(e);
    let names = said.names.iter().map(|r| Span::new(r.start, r.end).weight(600.0).color(p.text)).collect();
    let mut what = rich(said.text, names).font(theme::BODY).color(p.muted).w_full().wrap_anywhere().selectable(true);
    for at in said.voice {
        what = what.inline_icon(at, InlineIcon::glyph(&icons::SPEAKER).size(14.0).gap(3.0).label("voice channel"));
    }
    let mut words = col().grow(1.0).shrink().gap(3.0).child(what);
    if let Some(reason) = bans::given(&e.reason) {
        words = words.child(
            text(format!("Reason: {reason}")).font(theme::BODY).color(p.text).w_full().wrap_anywhere().selectable(true),
        );
    }
    for change in details(e) {
        words = words.child(text(change).font(theme::LABEL).color(p.muted).w_full().wrap_anywhere().selectable(true));
    }
    // Names can be anyone's, so the tooltip has the UIDs.
    let nobody = e.by.id.is_empty();
    let mut exact = super::timestamp::full(e.at);
    if !nobody {
        exact += &format!(" by {} ({})", e.by.name, e.by.id);
    }
    let to_someone = matches!(
        e.kind,
        AuditKind::Kick
            | AuditKind::Ban
            | AuditKind::Unban
            | AuditKind::TimedOut
            | AuditKind::TimeoutLifted
            | AuditKind::TimeoutEnded
            | AuditKind::HeldApproved
            | AuditKind::HeldDeclined
    );
    if to_someone {
        exact += &format!(", to {} ({})", e.target.name, e.target.id);
    }
    let ago = super::members::ago(unix_now().saturating_sub(e.at));
    words = words.child(row().child(text(ago).font(theme::LABEL).color(p.faint).single_line().help(exact)));
    let mut r = row()
        .key(format!("audit/{}", e.id))
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(12.0)
        .child(if nobody {
            el().size(36.0, 36.0).radius(18.0).center().fill(p.surface).child(icon(&icons::GEAR, 20.0).color(p.muted))
        } else {
            picture(s, avatar(server, &e.by.id), &e.by.name, &e.by.id, 36.0, false, p)
        })
        .child(words);
    if !last {
        r = r.border_sides([0.0, 0.0, 1.0, 0.0], p.separator);
    }
    r
}

/// The picture someone has now, if they're still a member.
fn avatar(server: &Server, uid: &str) -> Option<ImageHash> {
    let online = server.users.iter().find(|u| u.uid == uid).map(|u| u.avatar);
    online.or_else(|| server.members.iter().flatten().find(|m| m.uid == uid).map(|m| m.avatar)).flatten()
}
