//! The audit log in server settings: the pages that came, and what each entry says in words. The
//! server decides who may read it (see [`fireside_proto::audit`]). Drawing lives in `ui/audit.rs`.

use std::collections::BTreeMap;
use std::ops::Range;

use fireside_proto::audit::{self, AuditChange, AuditEntry, AuditField, AuditFilter, AuditKind, AuditSubject};
use fireside_proto::perms::permission_info;
use fireside_proto::timeouts::in_words;
use fireside_proto::{ChannelKind, ClientMsg, ServerMsg, slow_mode};

use crate::state::{Page, ServerTab, State, Status};
use crate::timeouts::left_in_words;

/// A server's audit log as far back as you've looked, once the tab has asked for it. The server
/// tells of new entries from then on, for as long as you may read it.
#[derive(Default)]
pub struct AuditLog {
    /// What it's asked for. Changing it starts afresh.
    pub filter: AuditFilter,
    /// By id, so newest last.
    pub entries: BTreeMap<i64, AuditEntry>,
    /// Where the next page starts, if there may be one. `None` until the first is here.
    pub next: Option<i64>,
    /// The first page is here.
    pub loaded: bool,
    /// The page at `next` is on its way.
    pub loading: bool,
    /// The server refused to send that page. Stays until it's asked for again.
    pub failed: bool,
}

impl AuditLog {
    fn of(filter: AuditFilter) -> Self {
        Self { filter, ..Default::default() }
    }

    /// Whether any page has been asked for.
    fn asked(&self) -> bool {
        self.loaded || self.loading || self.failed
    }

    /// Follows the server's messages about the log.
    pub fn saw(&mut self, msg: &ServerMsg) {
        match msg {
            ServerMsg::AuditLog { before, filter, entries, next } if *filter == self.filter => {
                // Even after a failure: the error may have been about something else.
                let wanted = (self.loading || self.failed) && *before == self.next;
                // The newest page once more, from switching the filter there and back. What was
                // logged in between may only be in this one.
                let again = self.loaded && before.is_none();
                if wanted || again {
                    self.entries.extend(entries.iter().map(|e| (e.id, e.clone())));
                }
                if wanted {
                    (self.next, self.loaded, self.loading, self.failed) = (*next, true, false, false);
                }
            }
            // From when a page is asked for: it may have been read before this was logged.
            ServerMsg::AuditLogged(entry) if self.asked() && self.filter.includes(entry.kind) => {
                self.entries.insert(entry.id, entry.clone());
            }
            // Errors don't say what they're about. If it was something else, the page still comes.
            ServerMsg::Error { .. } if self.loading => (self.loading, self.failed) = (false, true),
            _ => {}
        }
    }
}

impl State {
    /// Asks for the newest entries if the Audit log tab is waiting for them, and forgets a log you
    /// may not read. Called whenever either could have changed.
    pub fn sync_audit(&mut self, index: usize) {
        let on_tab = self.selected == Some(index) && self.page == Page::ServerSettings(ServerTab::Audit);
        let server = &mut self.servers[index];
        if !server.can_open_tab(ServerTab::Audit) {
            server.audit = AuditLog::default();
        } else if on_tab && !server.audit.asked() {
            self.fetch_audit(index);
        }
    }

    /// Asks for the next page, which is the first one until that's here.
    pub fn fetch_audit(&mut self, index: usize) {
        let server = &mut self.servers[index];
        if server.status != Status::Online || server.audit.loading {
            return;
        }
        (server.audit.loading, server.audit.failed) = (true, false);
        let msg = ClientMsg::FetchAuditLog { before: server.audit.next, filter: server.audit.filter };
        let server = server.bookmark.id;
        self.command(fireside_core::Command::Send { server, msg });
    }

    /// The history of AutoMod: what was decided about messages it held, and changes to its list.
    pub fn open_automod_history(&mut self) {
        let Some(index) = self.selected else { return };
        let audit = &mut self.servers[index].audit;
        if audit.filter != AuditFilter::Automod {
            *audit = AuditLog::of(AuditFilter::Automod);
        }
        self.open_server_settings(ServerTab::Audit);
    }

    pub fn filter_audit(&mut self, filter: AuditFilter) {
        let Some(index) = self.selected.filter(|i| self.servers[*i].audit.filter != filter) else { return };
        self.servers[index].audit = AuditLog::of(filter);
        self.fetch_audit(index);
    }
}

// ---------------------------------------------------------------------------------------------
// In words

/// What an entry says happened, as one plain sentence.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Sentence {
    pub text: String,
    /// The names in it, as byte ranges.
    pub names: Vec<Range<usize>>,
    /// Which of those are voice channels, by where they start. They get an icon where a text
    /// channel has its `#`.
    pub voice: Vec<usize>,
}

impl Sentence {
    fn say(mut self, words: &str) -> Self {
        self.text += words;
        self
    }

    fn name(mut self, name: &str) -> Self {
        let start = self.text.len();
        self.text += name;
        self.names.push(start..self.text.len());
        self
    }

    /// `name`, or `unnamed` if it's blank.
    fn name_or(self, name: &str, unnamed: &str) -> Self {
        if name.trim().is_empty() { self.say(unnamed) } else { self.name(name) }
    }

    fn channel(mut self, name: &str, kind: Option<ChannelKind>) -> Self {
        if name.trim().is_empty() {
            return self.say("an unnamed channel");
        }
        if kind == Some(ChannelKind::Voice) {
            self.voice.push(self.text.len());
            return self.name(name);
        }
        self.name(&format!("#{name}"))
    }

    fn category(self, name: &str) -> Self {
        if name.trim().is_empty() { self.say("an unnamed category") } else { self.say("the category ").name(name) }
    }

    fn role(self, role: Option<&AuditSubject>) -> Self {
        match role.map(|r| r.name.as_str()) {
            Some(name) if name.starts_with('@') => self.name(name),
            Some(name) if !name.trim().is_empty() => self.name(&format!("@{name}")),
            _ => self.say("a role"),
        }
    }
}

/// The sentence for `e`. Whatever's missing from it is worded around.
pub fn sentence(e: &AuditEntry) -> Sentence {
    let by = match e.by.name.as_str() {
        // The server's host, or the server: not a name anyone has.
        name if e.by.id.is_empty() && !name.trim().is_empty() => Sentence::default().say(name),
        name => Sentence::default().name_or(name, "Someone"),
    };
    let target = e.target.name.as_str();
    let person = |s: Sentence| s.name_or(target, "someone");
    let place = |s: Sentence| s.channel(e.place.as_ref().map_or("", |p| p.name.as_str()), e.channel);
    match e.kind {
        AuditKind::Kick => person(by.say(" kicked ")),
        AuditKind::Ban => person(by.say(" banned ")),
        AuditKind::Unban => person(by.say(" unbanned ")),
        AuditKind::TimedOut => match (replaced(e), secs(e, AuditField::Timeout, |c| &c.new)) {
            (Some(_), Some(new)) => person(by.say(" changed ")).say(&format!("'s timeout to {}", in_words(new))),
            (Some(_), None) => person(by.say(" changed ")).say("'s timeout"),
            (None, Some(new)) => person(by.say(" timed out ")).say(&format!(" for {}", in_words(new))),
            (None, None) => person(by.say(" timed out ")),
        },
        AuditKind::TimeoutLifted => person(by.say(" ended ")).say("'s timeout early"),
        AuditKind::TimeoutEnded => {
            let whose = Sentence::default().name_or(target, "Someone");
            match secs(e, AuditField::Timeout, |c| &c.old) {
                Some(was) => whose.say(&format!("'s timeout of {} ended", in_words(was))),
                None => whose.say("'s timeout ended"),
            }
        }
        AuditKind::ChannelCreated => by.say(" created ").channel(target, e.channel),
        AuditKind::ChannelUpdated => updated(by, e),
        AuditKind::ChannelDeleted => by.say(" deleted ").channel(target, e.channel),
        AuditKind::ChannelMoved => {
            let moved = by.say(" moved ").channel(target, e.channel);
            match change(e, AuditField::Category).map(|c| (c.old.trim(), c.new.trim())) {
                None | Some(("", "")) => moved.say(ELSEWHERE),
                Some((from, "")) => moved.say(" out of ").name(from),
                Some(("", to)) => moved.say(" into ").name(to),
                Some((from, to)) => moved.say(" from ").name(from).say(" to ").name(to),
            }
        }
        AuditKind::ChannelPermissions => {
            by.say(" changed what ").role(e.role.as_ref()).say(" can do in ").channel(target, e.channel)
        }
        AuditKind::CategoryCreated => by.say(" created ").category(target),
        AuditKind::CategoryRenamed => match change(e, AuditField::Name) {
            Some(c) => by.say(" renamed ").category(&c.old).say(" to ").name_or(&c.new, "a blank name"),
            None => by.say(" renamed ").category(target),
        },
        AuditKind::CategoryDeleted => by.say(" deleted ").category(target),
        AuditKind::CategoryMoved => by.say(" moved ").category(target).say(ELSEWHERE),
        AuditKind::HeldApproved => place(person(by.say(" approved a message from ")).say(" in ")),
        AuditKind::HeldDeclined => place(person(by.say(" declined a message from ")).say(" in ")),
        AuditKind::HeldWithdrawn => place(by.say(" deleted their message, which was waiting for approval in ")),
        AuditKind::AutomodWords => match (words(e, |c| &c.old), words(e, |c| &c.new)) {
            ((_, 0), (_, 0)) | ((_, 1..), (_, 1..)) => by.say(" changed AutoMod's list"),
            ((_, 0), (list, count)) => by.say(&format!(" added {} to AutoMod's list", one_or_count(&list, count))),
            ((list, count), _) => by.say(&format!(" took {} off AutoMod's list", one_or_count(&list, count))),
        },
        AuditKind::Unknown => by.say(" did something this version of Fireside doesn't know about. Update to see it."),
    }
}

/// One side of the change of `field`, if that's a number of seconds, and not none.
fn secs(e: &AuditEntry, field: AuditField, side: fn(&AuditChange) -> &String) -> Option<u32> {
    side(change(e, field)?).parse().ok().filter(|secs| *secs > 0)
}

/// How long the timeout this one replaced was for, if there was one.
fn replaced(e: &AuditEntry) -> Option<u32> {
    secs(e, AuditField::Timeout, |c| &c.old)
}

/// The words an entry has on one side of its changes, and how many there were with those it doesn't
/// list.
fn words(e: &AuditEntry, side: fn(&AuditChange) -> &str) -> (Vec<&str>, usize) {
    let of = |field| e.changes.iter().filter(move |c| c.field == field).map(side);
    let list: Vec<&str> = of(AuditField::Word).filter(|w| !w.trim().is_empty()).collect();
    let more: usize = of(AuditField::MoreWords).filter_map(|n| n.parse::<usize>().ok()).fold(0, usize::saturating_add);
    let count = list.len().saturating_add(more);
    (list, count)
}

fn quoted(word: &str) -> String {
    format!("\u{201c}{word}\u{201d}")
}

fn one_or_count(list: &[&str], count: usize) -> String {
    match list {
        [word] if count == 1 => quoted(word),
        _ if count == 1 => "1 word".to_owned(),
        _ => format!("{count} words"),
    }
}

/// `list` in quotes, and how many of `count` that leaves out. `None` if there's nothing to list.
fn listed((list, count): (Vec<&str>, usize)) -> Option<String> {
    let shown: Vec<String> = list.iter().map(|w| quoted(w)).collect();
    match count - list.len() {
        _ if list.is_empty() => None,
        0 => Some(shown.join(", ")),
        more => Some(format!("{} and {more} more", shown.join(", "))),
    }
}

const ELSEWHERE: &str = " to another place in the list";

fn change(e: &AuditEntry, field: AuditField) -> Option<&AuditChange> {
    e.changes.iter().find(|c| c.field == field)
}

fn updated(by: Sentence, e: &AuditEntry) -> Sentence {
    let target = |s: Sentence| s.channel(&e.target.name, e.channel);
    // One this version doesn't know is only listed underneath.
    let known: Vec<(&AuditChange, &str)> = e.changes.iter().filter_map(|c| Some((c, noun(c.field)?))).collect();
    match known.as_slice() {
        [] => target(by.say(" changed ")),
        [(c, _)] if c.field == AuditField::Name => {
            by.say(" renamed ").channel(&c.old, e.channel).say(" to ").channel(&c.new, e.channel)
        }
        [(c, _)] if c.field == AuditField::SlowMode && c.old == "0" => target(by.say(" turned on slow mode in ")),
        [(c, _)] if c.field == AuditField::SlowMode && c.new == "0" => target(by.say(" turned off slow mode in ")),
        [(c, _)] if c.field == AuditField::Topic && c.new.is_empty() => target(by.say(" removed the topic of ")),
        [(c, _)] if c.field == AuditField::SlowMode => target(by.say(" changed slow mode in ")),
        [(_, noun)] => target(by.say(&format!(" changed the {noun} of "))),
        [first @ .., (_, last)] => {
            let first: Vec<&str> = first.iter().map(|(_, noun)| *noun).collect();
            target(by.say(&format!(" changed the {} and {last} of ", first.join(", "))))
        }
    }
}

fn noun(field: AuditField) -> Option<&'static str> {
    Some(match field {
        AuditField::Name => "name",
        AuditField::Topic => "topic",
        AuditField::SlowMode => "slow mode",
        AuditField::Bitrate => "bitrate",
        AuditField::Category => "category",
        AuditField::Permission => "permissions",
        AuditField::Word
        | AuditField::MoreWords
        | AuditField::Timeout
        | AuditField::TimeoutLeft
        | AuditField::Unknown => return None,
    })
}

/// One line for each change, old → new, but for those the sentence has already said in full.
pub fn details(e: &AuditEntry) -> Vec<String> {
    match e.kind {
        AuditKind::HeldApproved | AuditKind::HeldDeclined | AuditKind::HeldWithdrawn => {
            return listed(words(e, |c| &c.new)).map(|words| format!("Held for {words}")).into_iter().collect();
        }
        AuditKind::AutomodWords => {
            let (off, on) = (words(e, |c| &c.old), words(e, |c| &c.new));
            if off.1 + on.1 == 1 {
                return Vec::new();
            }
            let on = listed(on).map(|words| format!("Added: {words}"));
            return on.into_iter().chain(listed(off).map(|words| format!("Taken off: {words}"))).collect();
        }
        AuditKind::TimedOut | AuditKind::TimeoutLifted | AuditKind::TimeoutEnded => {
            let Some(left) = change(e, AuditField::TimeoutLeft).and_then(|c| c.old.parse().ok()) else {
                return Vec::new();
            };
            let mut line = format!("{} left", left_in_words(left));
            if let Some(was) = replaced(e) {
                line += &format!(" of {}", in_words(was));
            }
            return vec![if e.kind == AuditKind::TimedOut { format!("Before: {line}") } else { capitalised(&line) }];
        }
        _ => {}
    }
    let said = |c: &AuditChange| match (e.kind, c.field) {
        // Nothing's known of what these are about.
        (AuditKind::Unknown, _) => true,
        (AuditKind::ChannelUpdated, AuditField::Name) => {
            e.changes.iter().filter(|c| noun(c.field).is_some()).count() == 1
        }
        (AuditKind::CategoryRenamed, AuditField::Name) | (AuditKind::ChannelMoved, AuditField::Category) => true,
        _ => false,
    };
    e.changes.iter().filter(|c| !said(c)).map(detail).collect()
}

/// "less than a minute left" starts a line.
fn capitalised(line: &str) -> String {
    let mut chars = line.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

fn detail(c: &AuditChange) -> String {
    let what = match c.field {
        AuditField::Name => "Name",
        AuditField::Topic => "Topic",
        AuditField::SlowMode => "Slow mode",
        AuditField::Bitrate => "Bitrate",
        AuditField::Category => "Category",
        AuditField::Permission => permission_info(c.permission)
            .map_or("A permission this version of Fireside doesn't know about", |info| info.label),
        // Nor would its values mean anything.
        AuditField::Word
        | AuditField::MoreWords
        | AuditField::Timeout
        | AuditField::TimeoutLeft
        | AuditField::Unknown => {
            return "Something this version of Fireside doesn't know about".to_owned();
        }
    };
    format!("{what}: {} → {}", value(c.field, &c.old), value(c.field, &c.new))
}

/// A stored value as people read it. One that isn't what it should be is shown as it is.
fn value(field: AuditField, raw: &str) -> String {
    let number = raw.parse::<u32>().ok();
    match (field, raw, number) {
        (AuditField::SlowMode, _, Some(secs)) => slow_mode::label(secs),
        (AuditField::Bitrate, _, Some(bps)) => format!("{} kbps", bps / 1000),
        (AuditField::Permission, audit::ALLOW, _) => "Allowed".to_owned(),
        (AuditField::Permission, audit::DENY, _) => "Denied".to_owned(),
        (AuditField::Permission, audit::INHERIT, _) => "Not overridden".to_owned(),
        _ if raw.trim().is_empty() => "none".to_owned(),
        // So that one which is "none", or has an arrow in it, reads as what it is.
        (AuditField::Topic, ..) => format!("\u{201c}{}\u{201d}", raw.trim()),
        _ => raw.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::{Command, Event, ServerEvent};
    use fireside_proto::{PROTOCOL_VERSION, Permissions, Role};
    use rune::{Env, Runtime};

    use super::*;
    use crate::test_support::{click, says};

    /// A page that was asked for: what it's before, and the filter.
    type Asked = (Option<i64>, AuditFilter);

    /// The demo server with you an administrator, and what's sent of the audit log.
    fn window(version: u32) -> (Runtime<State>, impl FnMut() -> Vec<Asked>) {
        let mut s = crate::offline_state();
        crate::members_offline(&mut s);
        s.servers[0].protocol = version;
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 3000.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let asked = move || {
            std::iter::from_fn(|| commands.try_recv().ok())
                .filter_map(|c| match c {
                    Command::Send { msg: ClientMsg::FetchAuditLog { before, filter }, .. } => Some((before, filter)),
                    _ => None,
                })
                .collect()
        };
        (rt, asked)
    }

    fn event(rt: &mut Runtime<State>, event: ServerEvent) {
        rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
        rt.frame(1.0);
    }

    fn refuse(rt: &mut Runtime<State>) {
        says(rt, ServerMsg::Error { message: "slow down".into() });
    }

    fn open(rt: &mut Runtime<State>, tab: ServerTab) {
        rt.update(|s, _| s.open_server_settings(tab));
        rt.frame(1.0);
    }

    fn page(
        rt: &mut Runtime<State>,
        before: Option<i64>,
        filter: AuditFilter,
        entries: Vec<AuditEntry>,
        next: Option<i64>,
    ) {
        says(rt, ServerMsg::AuditLog { before, filter, entries, next });
    }

    /// What's listed, from the top.
    fn ids(rt: &Runtime<State>) -> Vec<i64> {
        let ids: Vec<i64> = rt.state.servers[0].audit.entries.keys().rev().copied().collect();
        if rt.state.servers[0].audit.loaded {
            assert!(ids.iter().all(|id| rt.find(&format!("audit/{id}")).is_some()));
        }
        ids
    }

    fn roles(rt: &mut Runtime<State>, change: impl FnOnce(&mut Role)) {
        let mut roles = rt.state.servers[0].roles.clone();
        change(roles.iter_mut().find(|r| r.name == "Admin").unwrap());
        says(rt, ServerMsg::RolesUpdated(roles));
    }

    fn subject(name: &str) -> AuditSubject {
        AuditSubject { id: "7".into(), name: name.into() }
    }

    fn entry(id: i64, kind: AuditKind) -> AuditEntry {
        let target = match kind {
            AuditKind::Kick
            | AuditKind::Ban
            | AuditKind::Unban
            | AuditKind::TimedOut
            | AuditKind::TimeoutLifted
            | AuditKind::TimeoutEnded
            | AuditKind::HeldApproved
            | AuditKind::HeldDeclined
            | AuditKind::HeldWithdrawn => "Rook",
            AuditKind::CategoryCreated
            | AuditKind::CategoryRenamed
            | AuditKind::CategoryDeleted
            | AuditKind::CategoryMoved => "Games",
            _ => "general",
        };
        AuditEntry {
            id,
            at: 1000 + id,
            by: subject("Juniper"),
            kind,
            target: subject(target),
            channel: Some(ChannelKind::Text),
            place: None,
            role: None,
            reason: String::new(),
            changes: Vec::new(),
        }
    }

    fn kick(id: i64) -> AuditEntry {
        entry(id, AuditKind::Kick)
    }

    fn changed(kind: AuditKind, changes: &[(AuditField, &str, &str)]) -> AuditEntry {
        let changes = changes
            .iter()
            .map(|&(field, old, new)| AuditChange {
                field,
                permission: Permissions::NONE,
                old: old.into(),
                new: new.into(),
            })
            .collect();
        AuditEntry { changes, ..entry(1, kind) }
    }

    use AuditFilter::{All, Channels, Members};

    #[test]
    fn pages_come_when_asked_for() {
        let (mut rt, mut asked) = window(PROTOCOL_VERSION);
        says(&mut rt, ServerMsg::AuditLogged(kick(1)));
        assert!(ids(&rt).is_empty() && asked().is_empty(), "not asked for until it's looked at");
        open(&mut rt, ServerTab::Audit);
        assert_eq!(asked(), [(None, All)]);
        page(&mut rt, None, All, vec![kick(9), kick(8)], Some(8));
        assert!(asked().is_empty(), "the rest waits for you");
        click(&mut rt, "audit/more");
        assert_eq!(asked(), [(Some(8), All)]);
        click(&mut rt, "audit/more");
        assert!(asked().is_empty(), "once");
        page(&mut rt, Some(5), All, vec![kick(4)], Some(4));
        assert_eq!(ids(&rt), [9, 8], "not the page that's wanted");
        page(&mut rt, Some(8), All, vec![kick(7), kick(6)], None);
        assert_eq!(ids(&rt), [9, 8, 7, 6]);
        assert!(rt.find("audit/more").is_none() && rt.find("audit/retry").is_none());
        // Here already.
        open(&mut rt, ServerTab::Overview);
        open(&mut rt, ServerTab::Audit);
        assert!(asked().is_empty());
    }

    #[test]
    fn what_happens_meanwhile_is_there_once() {
        let (mut rt, _asked) = window(PROTOCOL_VERSION);
        open(&mut rt, ServerTab::Audit);
        says(&mut rt, ServerMsg::AuditLogged(kick(10)));
        says(&mut rt, ServerMsg::AuditLogged(kick(11)));
        page(&mut rt, None, All, vec![kick(10), kick(9)], Some(9));
        assert_eq!(ids(&rt), [11, 10, 9]);
        says(&mut rt, ServerMsg::AuditLogged(kick(12)));
        says(&mut rt, ServerMsg::AuditLogged(kick(12)));
        assert_eq!(ids(&rt), [12, 11, 10, 9]);
        click(&mut rt, "audit/more");
        says(&mut rt, ServerMsg::AuditLogged(kick(13)));
        page(&mut rt, Some(9), All, vec![kick(8)], None);
        assert_eq!(ids(&rt), [13, 12, 11, 10, 9, 8]);
    }

    #[test]
    fn a_filter_starts_afresh_and_drops_late_answers() {
        let (mut rt, mut asked) = window(PROTOCOL_VERSION);
        open(&mut rt, ServerTab::Audit);
        page(&mut rt, None, All, vec![kick(9)], Some(9));
        click(&mut rt, "audit/more");
        asked();
        click(&mut rt, "audit/filter-Channels");
        assert_eq!(asked(), [(None, Channels)]);
        assert!(ids(&rt).is_empty());
        page(&mut rt, Some(9), All, vec![kick(8)], Some(8));
        says(&mut rt, ServerMsg::AuditLogged(kick(20)));
        says(&mut rt, ServerMsg::AuditLogged(entry(21, AuditKind::ChannelDeleted)));
        page(&mut rt, None, Channels, vec![entry(5, AuditKind::ChannelCreated)], None);
        assert_eq!(ids(&rt), [21, 5]);
        click(&mut rt, "audit/filter-Channels");
        assert!(asked().is_empty(), "it's on already");
        click(&mut rt, "audit/filter-Members");
        assert_eq!(asked(), [(None, Members)]);
        page(&mut rt, None, Members, Vec::new(), None);
        assert!(rt.find("audit/empty").is_some());
        says(&mut rt, ServerMsg::AuditLogged(kick(22)));
        assert!(rt.find("audit/empty").is_none() && ids(&rt) == [22]);
    }

    /// Two newest pages are on their way. What was logged between them is only in the second.
    #[test]
    fn switching_the_filter_there_and_back_loses_nothing() {
        let (mut rt, mut asked) = window(PROTOCOL_VERSION);
        open(&mut rt, ServerTab::Audit);
        says(&mut rt, ServerMsg::AuditLogged(kick(10)));
        click(&mut rt, "audit/filter-Channels");
        click(&mut rt, "audit/filter-All");
        assert_eq!(asked(), [(None, All), (None, Channels), (None, All)]);
        page(&mut rt, None, All, vec![kick(9), kick(8)], Some(8));
        page(&mut rt, None, Channels, Vec::new(), None);
        click(&mut rt, "audit/more");
        page(&mut rt, None, All, vec![kick(10), kick(9)], Some(9));
        assert_eq!(ids(&rt), [10, 9, 8]);
        // Still at the page after 8.
        page(&mut rt, Some(8), All, vec![kick(7)], None);
        assert_eq!(ids(&rt), [10, 9, 8, 7]);
    }

    #[test]
    fn a_page_that_doesnt_come_can_be_asked_for_again() {
        let (mut rt, mut asked) = window(PROTOCOL_VERSION);
        open(&mut rt, ServerTab::Audit);
        asked();
        says(&mut rt, ServerMsg::AuditLogged(kick(9)));
        refuse(&mut rt);
        assert!(asked().is_empty(), "no asking over and over");
        click(&mut rt, "audit/retry");
        assert_eq!(asked(), [(None, All)]);
        page(&mut rt, None, All, vec![kick(8)], Some(8));
        assert_eq!(ids(&rt), [9, 8]);

        // Later pages too, keeping what's here.
        click(&mut rt, "audit/more");
        refuse(&mut rt);
        assert_eq!(ids(&rt), [9, 8]);
        assert!(rt.find("audit/more").is_none());
        asked();
        // Opening the tab again is another try.
        open(&mut rt, ServerTab::Overview);
        assert!(asked().is_empty());
        open(&mut rt, ServerTab::Audit);
        assert_eq!(asked(), [(Some(8), All)]);
        // The error was about something else: the page comes after all.
        refuse(&mut rt);
        page(&mut rt, Some(8), All, vec![kick(7)], None);
        assert_eq!(ids(&rt), [9, 8, 7]);
        assert!(rt.find("audit/retry").is_none());
        // Errors after that aren't about the log.
        refuse(&mut rt);
        assert!(rt.find("audit/retry").is_none());
    }

    #[test]
    fn losing_the_permission_forgets_it() {
        let (mut rt, mut asked) = window(PROTOCOL_VERSION);
        open(&mut rt, ServerTab::Audit);
        page(&mut rt, None, All, vec![kick(9)], Some(9));
        click(&mut rt, "audit/more");
        asked();
        roles(&mut rt, |admin| admin.permissions = Permissions::BAN_MEMBERS);
        assert!(rt.find("audit/9").is_none() && rt.find("server-settings/tab-Audit log").is_none());
        assert!(rt.find("server-settings/tab-Bans").is_some());
        page(&mut rt, Some(9), All, vec![kick(8)], None);
        says(&mut rt, ServerMsg::AuditLogged(kick(10)));
        assert!(ids(&rt).is_empty() && asked().is_empty());
        // Back with only this one, and afresh.
        roles(&mut rt, |admin| admin.permissions = Permissions::VIEW_AUDIT_LOG);
        assert_eq!(rt.state.servers[0].default_settings_tab(), ServerTab::Audit);
        assert!(rt.find("server-settings/tab-Audit log").is_some());
        assert_eq!(asked(), [(None, All)]);
    }

    #[test]
    fn reconnecting_starts_afresh() {
        let (mut rt, mut asked) = window(PROTOCOL_VERSION);
        open(&mut rt, ServerTab::Audit);
        page(&mut rt, None, All, vec![kick(9)], Some(9));
        asked();
        let sv = &rt.state.servers[0];
        let connected = ServerEvent::Connected {
            version: PROTOCOL_VERSION,
            session: sv.session.unwrap(),
            info: sv.info.clone().unwrap(),
            roles: sv.roles.clone(),
            channels: sv.channels.clone(),
            users: sv.users.clone(),
            categories: sv.categories.clone(),
        };
        event(&mut rt, ServerEvent::Disconnected { reason: "connection lost".into() });
        assert!(ids(&rt).is_empty() && rt.find("audit/9").is_none() && asked().is_empty());
        event(&mut rt, connected);
        assert_eq!(asked(), [(None, All)]);
        page(&mut rt, None, All, vec![kick(12)], None);
        assert_eq!(ids(&rt), [12]);
        // Nor does it stay for another identity.
        rt.update(|s, _| s.apply(Event::IdentitySwitched));
        says(&mut rt, ServerMsg::AuditLogged(kick(13)));
        assert!(ids(&rt).is_empty() && asked().is_empty());
    }

    #[test]
    fn older_servers_have_no_log() {
        let (mut rt, mut asked) = window(audit::SINCE - 1);
        open(&mut rt, ServerTab::Audit);
        assert!(rt.find("server-settings/tab-Bans").is_some());
        assert!(rt.find("server-settings/tab-Audit log").is_none() && rt.find("audit/filter-All").is_none());
        assert!(asked().is_empty());
    }

    #[test]
    fn the_role_editor_offers_the_permission() {
        for (version, offered) in [(audit::SINCE, true), (audit::SINCE - 1, false)] {
            let (mut rt, _asked) = window(version);
            open(&mut rt, ServerTab::Roles);
            assert_eq!(rt.find("roles/perm-view_audit_log").is_some(), offered, "{version}");
        }
    }

    #[test]
    fn every_kind_is_a_sentence() {
        use AuditKind as K;
        let words = |kind| match kind {
            K::Kick => "Juniper kicked Rook",
            K::Ban => "Juniper banned Rook",
            K::Unban => "Juniper unbanned Rook",
            K::TimedOut => "Juniper timed out Rook",
            K::TimeoutLifted => "Juniper ended Rook's timeout early",
            K::TimeoutEnded => "Rook's timeout ended",
            K::ChannelCreated => "Juniper created #general",
            K::ChannelUpdated => "Juniper changed #general",
            K::ChannelDeleted => "Juniper deleted #general",
            K::ChannelMoved => "Juniper moved #general to another place in the list",
            K::ChannelPermissions => "Juniper changed what a role can do in #general",
            K::CategoryCreated => "Juniper created the category Games",
            K::CategoryRenamed => "Juniper renamed the category Games",
            K::CategoryDeleted => "Juniper deleted the category Games",
            K::CategoryMoved => "Juniper moved the category Games to another place in the list",
            K::HeldApproved => "Juniper approved a message from Rook in an unnamed channel",
            K::HeldDeclined => "Juniper declined a message from Rook in an unnamed channel",
            K::HeldWithdrawn => "Juniper deleted their message, which was waiting for approval in an unnamed channel",
            K::AutomodWords => "Juniper changed AutoMod's list",
            K::Unknown => "Juniper did something this version of Fireside doesn't know about. Update to see it.",
        };
        // Whatever's missing or odd, there's a sentence, and the names in it are where they're said to be.
        let odd = ["", " ", "\u{1F525}\u{1F525}", "a b\nc", "→"];
        let fields = [
            AuditField::Name,
            AuditField::Topic,
            AuditField::SlowMode,
            AuditField::Bitrate,
            AuditField::Category,
            AuditField::Permission,
            AuditField::Word,
            AuditField::MoreWords,
            AuditField::Timeout,
            AuditField::TimeoutLeft,
            AuditField::Unknown,
        ];
        for kind in K::ALL.into_iter().chain([K::Unknown]) {
            assert_eq!(sentence(&entry(1, kind)).text, words(kind));
            for channel in [None, Some(ChannelKind::Text), Some(ChannelKind::Voice)] {
                for name in odd {
                    for field in fields {
                        let mut e = changed(kind, &[(field, name, ""), (field, "", name)]);
                        e.channel = channel;
                        (e.by, e.target, e.role) = (subject(name), subject(name), Some(subject(name)));
                        e.place = Some(subject(name));
                        for some in [2, 1, 0] {
                            e.changes.truncate(some);
                            let said = sentence(&e);
                            assert!(said.names.iter().all(|r| !said.text[r.clone()].trim().is_empty()), "{said:?}");
                            assert!(said.voice.iter().all(|at| said.names.iter().any(|r| r.start == *at)));
                            assert!(details(&e).iter().all(|d| !d.is_empty()));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn updates_say_what_changed() {
        use AuditField as F;
        type Changes<'a> = &'a [(F, &'a str, &'a str)];
        let update = |changes: Changes| {
            let e = changed(AuditKind::ChannelUpdated, changes);
            (sentence(&e).text, details(&e).join("; "))
        };
        let cases: [(Changes, &str, &str); 11] = [
            (&[(F::Name, "general", "lobby")], "renamed #general to #lobby", ""),
            (
                &[(F::Topic, "none", "Say hi")],
                "changed the topic of #general",
                "Topic: \u{201c}none\u{201d} → \u{201c}Say hi\u{201d}",
            ),
            (&[(F::Topic, "Hi", "")], "removed the topic of #general", "Topic: \u{201c}Hi\u{201d} → none"),
            (&[(F::SlowMode, "0", "90")], "turned on slow mode in #general", "Slow mode: Off → 1m 30s"),
            (&[(F::SlowMode, "30", "0")], "turned off slow mode in #general", "Slow mode: 30s → Off"),
            (&[(F::SlowMode, "30", "3600")], "changed slow mode in #general", "Slow mode: 30s → 1h"),
            (&[(F::Bitrate, "64000", "96000")], "changed the bitrate of #general", "Bitrate: 64 kbps → 96 kbps"),
            // Not numbers, as they should be.
            (&[(F::Bitrate, "", "lots")], "changed the bitrate of #general", "Bitrate: none → lots"),
            (
                &[(F::Name, "a", "general"), (F::Topic, "", "Hi"), (F::SlowMode, "0", "5")],
                "changed the name, topic and slow mode of #general",
                "Name: a → general; Topic: none → \u{201c}Hi\u{201d}; Slow mode: Off → 5s",
            ),
            (&[(F::Unknown, "1", "2")], "changed #general", "Something this version of Fireside doesn't know about"),
            (
                &[(F::Name, "general", "lobby"), (F::Unknown, "1", "2")],
                "renamed #general to #lobby",
                "Something this version of Fireside doesn't know about",
            ),
        ];
        for (changes, says, listed) in cases {
            assert_eq!(update(changes), (format!("Juniper {says}"), listed.to_owned()));
        }
    }

    #[test]
    fn automod_entries_name_the_channel_and_the_words() {
        use AuditField::{MoreWords, Word};
        let says = |kind, changes: &[_]| {
            let e = AuditEntry { place: Some(subject("general")), ..changed(kind, changes) };
            (sentence(&e).text, details(&e).join("; "))
        };
        let (text, why) = says(AuditKind::HeldDeclined, &[(Word, "", "bad*"), (Word, "", "free money")]);
        assert_eq!(text, "Juniper declined a message from Rook in #general");
        assert_eq!(why, "Held for \u{201c}bad*\u{201d}, \u{201c}free money\u{201d}");
        let cases: [(&[_], &str, &str); 5] = [
            (&[(Word, "", "bad")], "added \u{201c}bad\u{201d} to AutoMod's list", ""),
            (&[(Word, "bad", "")], "took \u{201c}bad\u{201d} off AutoMod's list", ""),
            (
                &[(Word, "", "a"), (Word, "", "b"), (MoreWords, "0", "30")],
                "added 32 words to AutoMod's list",
                "Added: \u{201c}a\u{201d}, \u{201c}b\u{201d} and 30 more",
            ),
            (
                &[(Word, "a", ""), (Word, "b", "")],
                "took 2 words off AutoMod's list",
                "Taken off: \u{201c}a\u{201d}, \u{201c}b\u{201d}",
            ),
            (
                &[(Word, "a", ""), (Word, "", "b")],
                "changed AutoMod's list",
                "Added: \u{201c}b\u{201d}; Taken off: \u{201c}a\u{201d}",
            ),
        ];
        for (changes, text, listed) in cases {
            assert_eq!(says(AuditKind::AutomodWords, changes), (format!("Juniper {text}"), listed.to_owned()));
        }
    }

    #[test]
    fn timeouts_say_how_long_and_what_was_left() {
        use AuditField::{Timeout, TimeoutLeft};
        let says = |kind, changes: &[_]| {
            let e = changed(kind, changes);
            (sentence(&e).text, details(&e).join("; "))
        };
        let cases: [(AuditKind, &[_], &str, &str); 9] = [
            (AuditKind::TimedOut, &[(Timeout, "0", "3600")], "Juniper timed out Rook for 1 hour", ""),
            (
                AuditKind::TimedOut,
                &[(Timeout, "3600", "86400"), (TimeoutLeft, "1200", "0")],
                "Juniper changed Rook's timeout to 1 day",
                "Before: 20 minutes left of 1 hour",
            ),
            // The same length again is news.
            (
                AuditKind::TimedOut,
                &[(Timeout, "3600", "3600"), (TimeoutLeft, "20", "0")],
                "Juniper changed Rook's timeout to 1 hour",
                "Before: less than a minute left of 1 hour",
            ),
            (
                AuditKind::TimeoutLifted,
                &[(Timeout, "3600", "0"), (TimeoutLeft, "1200", "0")],
                "Juniper ended Rook's timeout early",
                "20 minutes left of 1 hour",
            ),
            (
                AuditKind::TimeoutLifted,
                &[(Timeout, "60", "0"), (TimeoutLeft, "3", "0")],
                "Juniper ended Rook's timeout early",
                "Less than a minute left of 1 minute",
            ),
            (AuditKind::TimeoutEnded, &[(Timeout, "3600", "0")], "Rook's timeout of 1 hour ended", ""),
            // Not all there, or not numbers, as they should be.
            (AuditKind::TimedOut, &[(Timeout, "3600", "soon")], "Juniper changed Rook's timeout", ""),
            (
                AuditKind::TimeoutLifted,
                &[(TimeoutLeft, "1200", "0")],
                "Juniper ended Rook's timeout early",
                "20 minutes left",
            ),
            (AuditKind::TimeoutEnded, &[(Timeout, "", "0")], "Rook's timeout ended", ""),
        ];
        for (kind, changes, text, more) in cases {
            assert_eq!(says(kind, changes), (text.to_owned(), more.to_owned()));
        }
    }

    /// What the server's host did, or the server by itself.
    #[test]
    fn nobody_behind_it_isnt_a_name() {
        let host = AuditSubject { id: String::new(), name: "The server's host".into() };
        let mut e = AuditEntry { by: host, ..changed(AuditKind::TimedOut, &[(AuditField::Timeout, "0", "3600")]) };
        let said = sentence(&e);
        assert_eq!(said.text, "The server's host timed out Rook for 1 hour");
        let names: Vec<&str> = said.names.iter().map(|r| &said.text[r.clone()]).collect();
        assert_eq!(names, ["Rook"]);
        // An app that doesn't know of timeouts, which is what this one is to later kinds.
        e.kind = AuditKind::Unknown;
        let text = "The server's host did something this version of Fireside doesn't know about. Update to see it.";
        assert_eq!((sentence(&e).text.as_str(), details(&e)), (text, Vec::new()));
        e.by.name = String::new();
        assert!(sentence(&e).text.starts_with("Someone did"));
    }

    #[test]
    fn timeouts_are_with_the_kicks_and_bans() {
        for (version, label) in
            [(PROTOCOL_VERSION, "Kicks, bans and timeouts"), (fireside_proto::timeouts::SINCE - 1, "Kicks and bans")]
        {
            let (mut rt, _asked) = window(version);
            open(&mut rt, ServerTab::Audit);
            let said = format!("{:?}", rt.accessibility_tree());
            assert!(said.contains(&format!("\"{label}\"")), "{version}");
            click(&mut rt, "audit/filter-Members");
            page(&mut rt, None, Members, vec![entry(3, AuditKind::TimeoutEnded)], None);
            says(&mut rt, ServerMsg::AuditLogged(entry(4, AuditKind::TimedOut)));
            says(&mut rt, ServerMsg::AuditLogged(entry(5, AuditKind::ChannelCreated)));
            assert_eq!(ids(&rt), [4, 3]);
        }
    }

    /// The server sends none of it meanwhile, so what's missing is asked for after.
    #[test]
    fn while_you_re_timed_out_it_s_forgotten() {
        let (mut rt, mut asked) = window(PROTOCOL_VERSION);
        open(&mut rt, ServerTab::Audit);
        page(&mut rt, None, All, vec![kick(9)], None);
        asked();
        let own = fireside_proto::timeouts::OwnTimeout { left_secs: 60, reason: String::new() };
        says(&mut rt, ServerMsg::TimedOut(Some(own)));
        assert!(ids(&rt).is_empty() && rt.find("audit/9").is_none() && asked().is_empty());
        says(&mut rt, ServerMsg::TimedOut(None));
        open(&mut rt, ServerTab::Audit);
        assert_eq!(asked(), [(None, All)]);
    }

    #[test]
    fn automod_has_its_history_a_click_away() {
        let (mut rt, mut asked) = window(PROTOCOL_VERSION);
        open(&mut rt, ServerTab::Audit);
        asked();
        open(&mut rt, ServerTab::Automod);
        says(&mut rt, ServerMsg::AutomodWords(Vec::new()));
        click(&mut rt, "automod/history");
        assert_eq!(asked(), [(None, AuditFilter::Automod)], "and not everything first");
        page(&mut rt, None, AuditFilter::Automod, Vec::new(), None);
        assert!(rt.find("audit/empty").is_some());
        says(&mut rt, ServerMsg::AuditLogged(kick(3)));
        says(&mut rt, ServerMsg::AuditLogged(entry(4, AuditKind::HeldDeclined)));
        assert_eq!(ids(&rt), [4]);
        // It takes the permission for the log.
        open(&mut rt, ServerTab::Automod);
        roles(&mut rt, |admin| admin.permissions = Permissions::EDIT_SERVER);
        assert!(rt.find("automod/word").is_some() && rt.find("automod/history").is_none());
    }

    #[test]
    fn servers_without_automod_have_no_filter_for_it() {
        for (version, there) in [(fireside_proto::automod::SINCE, true), (audit::SINCE, false)] {
            let (mut rt, _asked) = window(version);
            open(&mut rt, ServerTab::Audit);
            assert_eq!(rt.find("audit/filter-Automod").is_some(), there, "{version}");
        }
    }

    #[test]
    fn moves_and_renames_name_both_ends() {
        use AuditField as F;
        let says = |kind, field, old, new| {
            let e = changed(kind, &[(field, old, new)]);
            assert!(details(&e).is_empty(), "said already");
            sentence(&e).text
        };
        let moved = |old, new| says(AuditKind::ChannelMoved, F::Category, old, new);
        assert_eq!(moved("Games", "Archive"), "Juniper moved #general from Games to Archive");
        assert_eq!(moved("Games", ""), "Juniper moved #general out of Games");
        assert_eq!(moved("", "Archive"), "Juniper moved #general into Archive");
        let renamed = says(AuditKind::CategoryRenamed, F::Name, "Games", "Fun");
        assert_eq!(renamed, "Juniper renamed the category Games to Fun");
    }

    /// Voice channels have no `#`: an icon goes where it'd be.
    #[test]
    fn voice_channels_are_marked() {
        let mut e = changed(AuditKind::ChannelUpdated, &[(AuditField::Name, "Lounge", "Den")]);
        e.channel = Some(ChannelKind::Voice);
        let said = sentence(&e);
        assert_eq!(said.text, "Juniper renamed Lounge to Den");
        let at = |name| said.text.find(name).unwrap();
        assert_eq!(said.voice, [at("Lounge"), at("Den")]);
    }

    #[test]
    fn overrides_list_each_permission() {
        let with = |permission, old: &str, new: &str| AuditChange {
            field: AuditField::Permission,
            permission,
            old: old.into(),
            new: new.into(),
        };
        let mut e = entry(1, AuditKind::ChannelPermissions);
        e.changes = vec![
            with(Permissions::SEND_MESSAGES, audit::INHERIT, audit::DENY),
            with(Permissions::ATTACH_FILES, audit::DENY, audit::ALLOW),
            with(Permissions(1 << 63), audit::ALLOW, "maybe"),
            with(Permissions::NONE, "", audit::ALLOW),
        ];
        let label = |perm| permission_info(perm).unwrap().label;
        assert_eq!(
            details(&e),
            [
                format!("{}: Not overridden → Denied", label(Permissions::SEND_MESSAGES)),
                format!("{}: Denied → Allowed", label(Permissions::ATTACH_FILES)),
                "A permission this version of Fireside doesn't know about: Allowed → maybe".to_owned(),
                "A permission this version of Fireside doesn't know about: none → Allowed".to_owned(),
            ]
        );
        for (name, shown) in [("Members", "@Members"), ("@everyone", "@everyone"), ("", "a role")] {
            e.role = Some(subject(name));
            assert_eq!(sentence(&e).text, format!("Juniper changed what {shown} can do in #general"));
        }
    }
}
