//! Nickname completion in the message box: an `@` suggestion list like Discord's, and Tab
//! completion like an IRC client's. Pure text work; `state.rs` applies the results.

use fireside_proto::mention::{self, same_name, strip_prefix_ignore_case};
use fireside_proto::{MAX_PINGS, RoleId};

/// Most suggestions the `@` list holds (it scrolls past [`VISIBLE_SUGGESTIONS`]).
pub const MAX_SUGGESTIONS: usize = 25;
/// Rows the `@` list and the "who did you mean" list show before scrolling.
pub const VISIBLE_SUGGESTIONS: usize = 7;

/// Someone online a message could name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Person<'a> {
    pub uid: &'a str,
    pub nickname: &'a str,
}

/// A role a message could name with `@Role`. Only roles you may mention: ones marked mentionable,
/// or any with `MENTION_EVERYONE`. Never `@everyone` itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleName<'a> {
    pub id: RoleId,
    pub name: &'a str,
}

/// Something a name in a message can ping.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    /// Someone, by UID.
    Person(String),
    /// Everyone holding a role.
    Role(RoleId),
}

/// What to send with a message: who it pings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pings {
    pub uids: Vec<String>,
    pub roles: Vec<RoleId>,
}

/// Who a draft pings, or the first name in it that could mean more than one thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    Pings(Pings),
    /// Several people (or a person and a role) go by `name` and nothing was picked: ask which.
    Ambiguous {
        name: String,
        options: Vec<Target>,
    },
}

/// Works out who `body` pings. `people` is everyone online, you included (your name still counts
/// for longest-match, but you never ping yourself). Roles count only as `@Role`, never IRC-style
/// `Role:`. `chosen` holds `(name, target)` picks made in the `@` list or the "who did you mean"
/// list; they settle names that mean more than one thing.
pub fn resolve(
    body: &str,
    people: &[Person],
    roles: &[RoleName],
    me: Option<&str>,
    chosen: &[(String, Target)],
) -> Resolved {
    resolve_with(body, people, roles, me, chosen, true)
}

/// [`resolve`] for an edited message, which can't stop to ask: a name that could mean more than
/// one thing pings whoever of them the message pinged before (`before`), or nobody. People it
/// pinged who are offline now are kept; the server drops any the text no longer names.
pub fn resolve_edit(body: &str, people: &[Person], roles: &[RoleName], me: Option<&str>, before: &Pings) -> Pings {
    let chosen: Vec<(String, Target)> = people
        .iter()
        .filter(|p| before.uids.iter().any(|uid| uid == p.uid))
        .map(|p| (p.nickname.to_owned(), Target::Person(p.uid.to_owned())))
        .chain(roles.iter().filter(|r| before.roles.contains(&r.id)).map(|r| (r.name.to_owned(), Target::Role(r.id))))
        .collect();
    let Resolved::Pings(mut pings) = resolve_with(body, people, roles, me, &chosen, false) else {
        unreachable!("never asks")
    };
    let offline = before.uids.iter().filter(|uid| !people.iter().any(|p| p.uid == *uid));
    pings.uids.extend(offline.filter(|uid| !pings.uids.contains(uid)).cloned().collect::<Vec<_>>());
    pings
}

/// [`resolve`], which asks about a name that could mean several things (`ask`) or leaves it out.
fn resolve_with(
    body: &str,
    people: &[Person],
    roles: &[RoleName],
    me: Option<&str>,
    chosen: &[(String, Target)],
    ask: bool,
) -> Resolved {
    let names: Vec<&str> = people.iter().map(|p| p.nickname).chain(roles.iter().map(|r| r.name)).collect();
    // Each name once (ignoring case), and whether any mention of it used `@`.
    let mut mentioned: Vec<(&str, bool)> = Vec::new();
    for found in mention::find(body, &names) {
        let name = names[found.who];
        let at = body[found.range.start..].starts_with('@');
        match mentioned.iter_mut().find(|(n, _)| same_name(n, name)) {
            Some((_, any_at)) => *any_at |= at,
            None => mentioned.push((name, at)),
        }
    }
    let mut pings = Pings::default();
    for (name, at) in mentioned {
        let mut options: Vec<Target> = people
            .iter()
            .filter(|p| same_name(p.nickname, name) && Some(p.uid) != me)
            .map(|p| Target::Person(p.uid.to_owned()))
            .collect();
        if at {
            options.extend(roles.iter().filter(|r| same_name(r.name, name)).map(|r| Target::Role(r.id)));
        }
        let picked: Vec<Target> = if options.len() <= 1 {
            options
        } else {
            let picked: Vec<Target> = chosen
                .iter()
                .filter(|(n, target)| same_name(n, name) && options.contains(target))
                .map(|(_, target)| target.clone())
                .collect();
            if picked.is_empty() && ask {
                return Resolved::Ambiguous { name: name.to_owned(), options };
            }
            picked
        };
        for target in picked {
            match target {
                Target::Person(uid) if !pings.uids.contains(&uid) => pings.uids.push(uid),
                Target::Role(id) if !pings.roles.contains(&id) => pings.roles.push(id),
                _ => {}
            }
        }
    }
    pings.uids.truncate(MAX_PINGS);
    pings.roles.truncate(MAX_PINGS);
    Resolved::Pings(pings)
}

/// The `@name` being typed at `caret`: the byte where its `@` is and what follows it up to the
/// caret. The `@` must start a word and be on the caret's line. The query may hold spaces, since
/// nicknames can.
pub fn at_query(text: &str, caret: usize) -> Option<(usize, &str)> {
    let before = text.get(..caret)?;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let line = &before[line_start..];
    let at = line
        .char_indices()
        .rev()
        .find(|&(i, c)| c == '@' && !line[..i].chars().next_back().is_some_and(|p| p.is_alphanumeric() || p == '_'))
        .map(|(i, _)| i)?;
    Some((line_start + at, &line[at + 1..]))
}

/// The word just before `caret` (back to whitespace), for Tab: where it starts and the word.
pub fn word_before(text: &str, caret: usize) -> Option<(usize, &str)> {
    let before = text.get(..caret)?;
    let start = before.char_indices().rev().find(|(_, c)| c.is_whitespace()).map_or(0, |(i, c)| i + c.len_utf8());
    Some((start, &before[start..]))
}

/// Of `nicknames`, the ones starting with `prefix` (ignoring case), each once, sorted the way
/// they'd be listed: exact matches first, then alphabetically.
pub fn complete<'a>(prefix: &str, nicknames: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for nick in nicknames {
        if strip_prefix_ignore_case(nick, prefix).is_some() && !out.iter().any(|n| n == nick) {
            out.push(nick.to_owned());
        }
    }
    let exact = |n: &String| strip_prefix_ignore_case(n, prefix) != Some(n.len());
    out.sort_by_cached_key(|n| (exact(n), n.to_lowercase(), n.clone()));
    out
}

/// A Tab completion in progress, so pressing Tab again cycles to the next name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabCycle {
    /// Where the completed word starts.
    pub start: usize,
    /// The word began with `@`, so the completion keeps it.
    pub at: bool,
    pub names: Vec<String>,
    pub index: usize,
    /// The draft right after the last completion. Any other edit ends the cycle.
    pub text: String,
    pub caret: usize,
}

impl TabCycle {
    /// What to put in place of the word: `@nick ` if it was typed with `@`, IRC's `nick: ` when
    /// it opens the message, else `nick `.
    pub fn replacement(&self) -> String {
        let name = &self.names[self.index];
        match (self.at, self.start) {
            (true, _) => format!("@{name} "),
            (false, 0) => format!("{name}: "),
            (false, _) => format!("{name} "),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn people() -> Vec<Person<'static>> {
        vec![
            Person { uid: "me", nickname: "ember" },
            Person { uid: "k1", nickname: "kestrel" },
            Person { uid: "k2", nickname: "Kestrel" },
            Person { uid: "j", nickname: "Juniper" },
        ]
    }

    fn roles() -> Vec<RoleName<'static>> {
        vec![RoleName { id: 2, name: "Moderator" }, RoleName { id: 5, name: "juniper" }]
    }

    fn uids(list: &[&str]) -> Pings {
        Pings { uids: list.iter().map(|u| (*u).to_owned()).collect(), roles: Vec::new() }
    }

    fn person(uid: &str) -> Target {
        Target::Person(uid.to_owned())
    }

    #[test]
    fn unique_names_resolve_on_their_own() {
        let r = resolve("Juniper: hi, and @juniper again", &people(), &[], Some("me"), &[]);
        assert_eq!(r, Resolved::Pings(uids(&["j"])));
        // Mentioning yourself pings nobody.
        assert_eq!(resolve("@ember", &people(), &[], Some("me"), &[]), Resolved::Pings(Pings::default()));
        assert_eq!(resolve("no names here", &people(), &[], Some("me"), &[]), Resolved::Pings(Pings::default()));
    }

    #[test]
    fn shared_names_need_a_pick() {
        let r = resolve("@kestrel hi", &people(), &[], Some("me"), &[]);
        assert_eq!(r, Resolved::Ambiguous { name: "kestrel".into(), options: vec![person("k1"), person("k2")] });
        let picked = [("Kestrel".to_owned(), person("k2"))];
        assert_eq!(
            resolve("@kestrel hi @Juniper", &people(), &[], Some("me"), &picked),
            Resolved::Pings(uids(&["k2", "j"]))
        );
        // A pick for someone who isn't online any more doesn't count.
        let stale = [("kestrel".to_owned(), person("gone"))];
        assert!(matches!(resolve("@kestrel", &people(), &[], Some("me"), &stale), Resolved::Ambiguous { .. }));
        // Both picked: both pinged.
        let both = [("kestrel".to_owned(), person("k1")), ("kestrel".to_owned(), person("k2"))];
        assert_eq!(resolve("kestrel: hi", &people(), &[], Some("me"), &both), Resolved::Pings(uids(&["k1", "k2"])));
    }

    #[test]
    fn edits_keep_earlier_picks_and_never_ask() {
        let before = uids(&["k2"]);
        let r = resolve_edit("@kestrel, fixed it @Juniper", &people(), &[], Some("me"), &before);
        assert_eq!(r, uids(&["k2", "j"]));
        // A shared name nobody was picked for before pings nobody.
        assert_eq!(resolve_edit("@kestrel", &people(), &[], Some("me"), &Pings::default()), Pings::default());
        let role = Pings { uids: Vec::new(), roles: vec![5] };
        assert_eq!(resolve_edit("@Juniper look", &people(), &roles(), Some("me"), &role), role);
        // Someone pinged who's offline now stays pinged; the server checks the text names them.
        assert_eq!(resolve_edit("@gone typo fixed", &people(), &[], Some("me"), &uids(&["gone"])), uids(&["gone"]));
    }

    #[test]
    fn sharing_your_own_name_is_not_ambiguous() {
        let people = [Person { uid: "me", nickname: "nepp" }, Person { uid: "other", nickname: "nepp" }];
        assert_eq!(resolve("@nepp", &people, &[], Some("me"), &[]), Resolved::Pings(uids(&["other"])));
    }

    #[test]
    fn roles_ping_with_at_only() {
        let r = resolve("@moderator can someone help", &people(), &roles(), Some("me"), &[]);
        assert_eq!(r, Resolved::Pings(Pings { uids: Vec::new(), roles: vec![2] }));
        // IRC style names people, not roles.
        assert_eq!(resolve("Moderator: help", &people(), &roles(), Some("me"), &[]), Resolved::Pings(Pings::default()));
        // A role you may not mention isn't passed in, so it's plain text.
        assert_eq!(resolve("@Moderator", &people(), &[], Some("me"), &[]), Resolved::Pings(Pings::default()));
    }

    #[test]
    fn a_person_and_a_role_with_one_name_need_a_pick() {
        let r = resolve("@Juniper look", &people(), &roles(), Some("me"), &[]);
        assert_eq!(r, Resolved::Ambiguous { name: "Juniper".into(), options: vec![person("j"), Target::Role(5)] });
        let role = [("juniper".to_owned(), Target::Role(5))];
        assert_eq!(
            resolve("@Juniper look", &people(), &roles(), Some("me"), &role),
            Resolved::Pings(Pings { uids: Vec::new(), roles: vec![5] })
        );
        // Without the `@` only the person fits, so there's nothing to ask.
        assert_eq!(resolve("Juniper: look", &people(), &roles(), Some("me"), &[]), Resolved::Pings(uids(&["j"])));
    }

    #[test]
    fn at_query_finds_the_nearest_at_on_the_line() {
        assert_eq!(at_query("hi @ne", 6), Some((3, "ne")));
        assert_eq!(at_query("@", 1), Some((0, "")));
        assert_eq!(at_query("@Ash Ke", 7), Some((0, "Ash Ke")));
        assert_eq!(at_query("@a then @b", 10), Some((8, "b")));
        assert_eq!(at_query("@a\nb", 4), None);
        assert_eq!(at_query("me@ex", 5), None);
        assert_eq!(at_query("no at here", 10), None);
        // Only what's before the caret counts.
        assert_eq!(at_query("@nepp hi", 3), Some((0, "ne")));
    }

    #[test]
    fn word_before_stops_at_whitespace() {
        assert_eq!(word_before("ne", 2), Some((0, "ne")));
        assert_eq!(word_before("hello ne", 8), Some((6, "ne")));
        assert_eq!(word_before("hello ", 6), Some((6, "")));
        assert_eq!(word_before("a\u{3000}zo", "a\u{3000}zo".len()), Some(("a\u{3000}".len(), "zo")));
    }

    #[test]
    fn complete_sorts_exact_matches_first_and_dedups() {
        let names = ["nepper", "Nepp", "ember", "nepp", "Nepp"];
        assert_eq!(complete("nepp", names), ["Nepp", "nepp", "nepper"]);
        assert_eq!(complete("", ["b", "A"]), ["A", "b"]);
        assert!(complete("zz", names).is_empty());
    }

    #[test]
    fn tab_replacement_depends_on_position() {
        let cycle =
            |start, at| TabCycle { start, at, names: vec!["nepp".into()], index: 0, text: String::new(), caret: 0 };
        assert_eq!(cycle(0, false).replacement(), "nepp: ");
        assert_eq!(cycle(4, false).replacement(), "nepp ");
        assert_eq!(cycle(0, true).replacement(), "@nepp ");
    }

    #[test]
    fn replacing_a_selection_with_insert() {
        // How `State` swaps a typed word for a completion.
        let mut edit = rune::TextEdit::new("hi @ne");
        edit.set_selection(3, 6);
        edit.insert("@nepp ");
        assert_eq!(edit.text, "hi @nepp ");
        assert_eq!(edit.focus, edit.text.len());
    }
}
