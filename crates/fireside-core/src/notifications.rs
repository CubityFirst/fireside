//! Which messages alert you (sound and taskbar flash), per server and channel.
//!
//! Kept on this device only, one file per identity ([`Paths::notifications`]): servers are never
//! told. Unread marks and mention counts don't depend on any of this.
//!
//! A server and each of its channels has a [`Rule`]. Whatever a channel's rule leaves out comes
//! from the server's, and whatever that leaves out is Fireside's default: only mentions. Either
//! can also have a [`Temporary`] level on top, which leaves the rule under it as it was, so when
//! it ends that applies again. Whether one has ended is decided from the clock each time it
//! matters, so it ends on time whether or not Fireside was running.

use std::io::{self, ErrorKind};
use std::path::Path;

use fireside_proto::ChannelId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use crate::fs;
use crate::store::{Bookmark, Paths, write_atomic};

/// Which messages alert you.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    All,
    #[default]
    Mentions,
    Nothing,
}

/// A level that applies for a while, over the rule it's set on.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Temporary {
    pub level: Level,
    /// When it was set, Unix milliseconds.
    #[serde(default)]
    pub from: i64,
    /// When it ends, likewise. `None` lasts until it's taken off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
    /// When it ends by the time Fireside has been running, which nobody can change, once
    /// [`Notifications::keep_time`] has seen it.
    #[serde(skip)]
    ends: Option<i64>,
}

impl Temporary {
    pub fn new(level: Level, from: i64, until: Option<i64>) -> Self {
        Self { level, from, until, ends: None }
    }

    pub fn active(&self, now: i64) -> bool {
        self.until.is_none_or(|until| until > now)
    }
}

/// Reads a setting, or leaves it out if it isn't one this version knows: a newer one may have
/// written it, and the rest still counts.
fn if_known<'de, D: Deserializer<'de>, T: DeserializeOwned>(d: D) -> Result<Option<T>, D::Error> {
    Ok(toml::Value::deserialize(d)?.try_into().ok())
}

/// What's been set on one server or channel. `None` is inherited.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Rule {
    #[serde(deserialize_with = "if_known", skip_serializing_if = "Option::is_none")]
    pub level: Option<Level>,
    /// `@everyone` and `@here` count as ordinary messages, not as mentions of you.
    #[serde(deserialize_with = "if_known", skip_serializing_if = "Option::is_none")]
    pub ignore_mass: Option<bool>,
    // Last, because TOML tables follow plain values.
    #[serde(deserialize_with = "if_known", skip_serializing_if = "Option::is_none")]
    pub temporary: Option<Temporary>,
}

impl Rule {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The temporary level, unless it's over.
    pub fn temporary(&self, now: i64) -> Option<Temporary> {
        self.temporary.filter(|t| t.active(now))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct ChannelRule {
    id: ChannelId,
    #[serde(default)]
    rule: Rule,
}

/// What's been set on a server and its channels.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct ServerRules {
    /// The [`Bookmark::id`].
    id: u64,
    /// Which server that was. Channel ids mean nothing on another one, so rules only apply while
    /// the bookmark still leads to the same address and certificate.
    address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint: Option<String>,
    #[serde(default)]
    rule: Rule,
    #[serde(default, rename = "channel", skip_serializing_if = "Vec::is_empty")]
    channels: Vec<ChannelRule>,
}

impl ServerRules {
    fn is_for(&self, server: &Bookmark) -> bool {
        let same_certificate = match (&self.fingerprint, &server.fingerprint) {
            (Some(ours), Some(theirs)) => ours.eq_ignore_ascii_case(theirs),
            // Not learned yet.
            _ => true,
        };
        self.id == server.id && self.address.eq_ignore_ascii_case(&server.address) && same_certificate
    }

    fn channel(&self, id: ChannelId) -> Option<&Rule> {
        self.channels.iter().find(|c| c.id == id).map(|c| &c.rule)
    }
}

/// How a message concerns you.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Not a mention of you.
    Ordinary,
    /// Only through `@everyone` or `@here`.
    Mass,
    /// By name, by replying to you, or through a role you hold.
    Direct,
}

/// Where a level in force comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Default,
    Server,
    ServerTemporary,
    Channel,
    ChannelTemporary,
}

/// What applies to a server or channel right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effective {
    pub level: Level,
    pub source: Source,
    /// When a temporary level ends. `None` for the others, and for one without an end.
    pub until: Option<i64>,
    pub ignore_mass: bool,
}

impl Effective {
    pub fn alerts(&self, kind: Kind) -> bool {
        match (self.level, kind) {
            (Level::Nothing, _) => false,
            (Level::All, _) | (Level::Mentions, Kind::Direct) => true,
            (Level::Mentions, Kind::Mass) => !self.ignore_mass,
            (Level::Mentions, Kind::Ordinary) => false,
        }
    }

    pub fn is_temporary(&self) -> bool {
        matches!(self.source, Source::ServerTemporary | Source::ChannelTemporary)
    }
}

/// Why an identity's settings couldn't be loaded. They're still in the file, whatever's wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// It was read, but it isn't a settings file.
    Damaged(String),
    /// It couldn't be read, maybe only for now: another program can have it locked.
    Unreadable(String),
}

impl std::error::Error for LoadError {}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Damaged(why) => write!(f, "the file is damaged: {why}"),
            Self::Unreadable(why) => write!(f, "the file can't be read: {why}"),
        }
    }
}

/// One identity's notification settings.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct Notifications {
    #[serde(default, rename = "server", skip_serializing_if = "Vec::is_empty")]
    servers: Vec<ServerRules>,
}

impl Notifications {
    /// Reads the file at `path`. No file is no settings.
    pub fn load(path: &Path) -> Result<Self, LoadError> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| LoadError::Damaged(e.message().to_owned())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) if e.kind() == ErrorKind::InvalidData => Err(LoadError::Damaged(e.to_string())),
            Err(e) => Err(LoadError::Unreadable(e.to_string())),
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_atomic(path, &toml::to_string_pretty(self)?)
    }

    fn server(&self, server: &Bookmark) -> Option<&ServerRules> {
        self.servers.iter().find(|s| s.is_for(server))
    }

    /// What's been set on `server`, or on one of its channels.
    pub fn rule(&self, server: &Bookmark, channel: Option<ChannelId>) -> Option<&Rule> {
        let rules = self.server(server)?;
        match channel {
            Some(id) => rules.channel(id),
            None => Some(&rules.rule),
        }
    }

    /// Channels of `server` with something set on them.
    pub fn channels(&self, server: &Bookmark) -> impl Iterator<Item = ChannelId> {
        self.server(server).into_iter().flat_map(|s| s.channels.iter().map(|c| c.id))
    }

    /// What applies to `server`, or to one of its channels, at `now`. The most specific setting
    /// wins, temporary before lasting. The exception is a server muted for a while: that covers
    /// every channel, whatever's set on it.
    pub fn effective(&self, server: &Bookmark, channel: Option<ChannelId>, now: i64) -> Effective {
        self.resolve(server, channel, Some(now))
    }

    /// Like [`Self::effective`] with nothing temporary: what's left once they've all ended.
    pub fn lasting(&self, server: &Bookmark, channel: Option<ChannelId>) -> Effective {
        self.resolve(server, channel, None)
    }

    /// What will apply to `channel` once `server` has nothing temporary on it: at the moment that
    /// ends, or now if it lasts until it's taken off.
    pub fn after_server(&self, server: &Bookmark, channel: ChannelId, now: i64) -> Effective {
        let mut rules = self.clone();
        let mut until = None;
        rules.edit(server, None, now, |r| until = r.temporary.take().and_then(|t| t.until));
        rules.effective(server, Some(channel), until.unwrap_or(now))
    }

    fn resolve(&self, server: &Bookmark, channel: Option<ChannelId>, now: Option<i64>) -> Effective {
        let rules = self.server(server);
        let on_server = rules.map(|r| &r.rule);
        let on_channel = rules.zip(channel).and_then(|(r, id)| r.channel(id));
        let temporary = |rule: Option<&Rule>| rule.zip(now).and_then(|(r, now)| r.temporary(now));
        let ignore_mass =
            on_channel.and_then(|r| r.ignore_mass).or_else(|| on_server.and_then(|r| r.ignore_mass)).unwrap_or(false);
        let is = |level, source, until| Effective { level, source, until, ignore_mass };

        let server_temporary = temporary(on_server);
        if let Some(t) = server_temporary.filter(|t| t.level == Level::Nothing) {
            is(t.level, Source::ServerTemporary, t.until)
        } else if let Some(t) = temporary(on_channel) {
            is(t.level, Source::ChannelTemporary, t.until)
        } else if let Some(level) = on_channel.and_then(|r| r.level) {
            is(level, Source::Channel, None)
        } else if let Some(t) = server_temporary {
            is(t.level, Source::ServerTemporary, t.until)
        } else if let Some(level) = on_server.and_then(|r| r.level) {
            is(level, Source::Server, None)
        } else {
            is(Level::default(), Source::Default, None)
        }
    }

    /// Drops temporary levels that are over, so that one can't come back with a change of the
    /// clock, and keeps the others from lasting longer than they were set for when it's set
    /// back. `running` is a clock in milliseconds that only goes forward, from any start that
    /// stays the same while Fireside runs. It may stand still while the computer sleeps: `now`
    /// ends them then. True if anything changed. To be called now and then, and after setting
    /// one.
    pub fn keep_time(&mut self, now: i64, running: i64) -> bool {
        let mut any = false;
        for s in &mut self.servers {
            for rule in std::iter::once(&mut s.rule).chain(s.channels.iter_mut().map(|c| &mut c.rule)) {
                let Some(t) = &mut rule.temporary else { continue };
                let Some(until) = t.until else { continue };
                let by_clock = until.saturating_sub(now);
                // Not seen before: it can't have more left than all of it.
                let most = t.ends.map_or(until.saturating_sub(t.from), |ends| ends.saturating_sub(running));
                let left = by_clock.min(most);
                if left <= 0 {
                    rule.temporary = None;
                    any = true;
                    continue;
                }
                t.ends.get_or_insert(running.saturating_add(left));
                // The two never agree to the millisecond.
                if by_clock - left > 1000 {
                    (t.from, t.until) = (now, Some(now.saturating_add(left)));
                    any = true;
                }
            }
        }
        if any {
            self.tidy(now);
        }
        any
    }

    /// When temporary levels in force at `now` end.
    pub fn endings(&self, now: i64) -> impl Iterator<Item = i64> {
        self.servers
            .iter()
            .flat_map(|s| std::iter::once(&s.rule).chain(s.channels.iter().map(|c| &c.rule)))
            .filter_map(move |r| r.temporary(now)?.until)
    }

    /// Changes what's set on `server`, or on one of its channels, and tidies up: rules with
    /// nothing left in them go, and so do temporary levels that are over.
    pub fn edit(&mut self, server: &Bookmark, channel: Option<ChannelId>, now: i64, change: impl FnOnce(&mut Rule)) {
        // Left over from whatever had this bookmark's id before.
        self.servers.retain(|s| s.id != server.id || s.is_for(server));
        let at = self.servers.iter().position(|s| s.id == server.id).unwrap_or_else(|| {
            self.servers.push(ServerRules {
                id: server.id,
                address: server.address.clone(),
                fingerprint: None,
                rule: Rule::default(),
                channels: Vec::new(),
            });
            self.servers.len() - 1
        });
        let rules = &mut self.servers[at];
        if server.fingerprint.is_some() {
            rules.fingerprint = server.fingerprint.clone();
        }
        let rule = match channel {
            None => &mut rules.rule,
            Some(id) => {
                let at = rules.channels.iter().position(|c| c.id == id).unwrap_or_else(|| {
                    rules.channels.push(ChannelRule { id, rule: Rule::default() });
                    rules.channels.len() - 1
                });
                &mut rules.channels[at].rule
            }
        };
        change(rule);
        self.tidy(now);
    }

    fn tidy(&mut self, now: i64) {
        for s in &mut self.servers {
            s.rule.temporary = s.rule.temporary(now);
            for c in &mut s.channels {
                c.rule.temporary = c.rule.temporary(now);
            }
            s.channels.retain(|c| !c.rule.is_empty());
        }
        self.servers.retain(|s| !s.rule.is_empty() || !s.channels.is_empty());
    }

    /// Notes the certificate of a server whose rules were set before it was known. True if that
    /// changed anything.
    pub fn learned(&mut self, server: &Bookmark) -> bool {
        match self.servers.iter_mut().find(|s| s.is_for(server)) {
            Some(rules) if rules.fingerprint.is_none() && server.fingerprint.is_some() => {
                rules.fingerprint = server.fingerprint.clone();
                true
            }
            _ => false,
        }
    }

    /// Drops everything set on the server with this bookmark id. True if there was anything.
    pub fn forget(&mut self, server: u64) -> bool {
        let before = self.servers.len();
        self.servers.retain(|s| s.id != server);
        self.servers.len() != before
    }
}

/// Moves a damaged file out of the way of the next [`Notifications::save`], beside it under a name
/// that isn't taken. Fine if it's gone already.
pub fn set_aside(path: &Path) -> io::Result<()> {
    let free = (1..).map(|n| path.with_extension(format!("damaged-{n}"))).find(|p| !fs::exists(p));
    match fs::rename(path, &free.expect("a free name")) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        moved => moved,
    }
}

/// Drops what every identity on this device set on a server you've left. The server list is
/// shared between identities, so it's gone for all of them.
pub fn forget_server(paths: &Paths, server: u64) {
    for path in fs::entries(&paths.notifications_dir()) {
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        let forgotten = Notifications::load(&path)
            .map_err(anyhow::Error::from)
            .and_then(|mut rules| if rules.forget(server) { rules.save(&path) } else { Ok(()) });
        if let Err(e) = forgotten {
            tracing::warn!("forgetting a server's notification settings: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;

    fn bookmark(id: u64) -> Bookmark {
        Bookmark { id, name: "s".into(), address: format!("host{id}:7710"), fingerprint: Some(format!("AA{id}")) }
    }

    fn level(n: &Notifications, channel: Option<ChannelId>, now: i64) -> (Level, Source) {
        let e = n.effective(&bookmark(1), channel, now);
        (e.level, e.source)
    }

    fn set(n: &mut Notifications, channel: Option<ChannelId>, level: Option<Level>) {
        n.edit(&bookmark(1), channel, NOW, |r| r.level = level);
    }

    fn for_a_while(n: &mut Notifications, channel: Option<ChannelId>, level: Level, until: Option<i64>) {
        n.edit(&bookmark(1), channel, NOW, |r| r.temporary = Some(Temporary::new(level, NOW, until)));
    }

    #[test]
    fn channels_inherit_until_they_have_their_own_level() {
        let mut n = Notifications::default();
        assert_eq!(level(&n, Some(5), NOW), (Level::Mentions, Source::Default));
        set(&mut n, None, Some(Level::All));
        assert_eq!(level(&n, Some(5), NOW), (Level::All, Source::Server));
        set(&mut n, Some(5), Some(Level::Nothing));
        assert_eq!(level(&n, Some(5), NOW), (Level::Nothing, Source::Channel));
        assert_eq!(level(&n, Some(6), NOW), (Level::All, Source::Server));
        // A channel can be the exception on a server that's otherwise quiet.
        set(&mut n, None, Some(Level::Nothing));
        set(&mut n, Some(5), Some(Level::All));
        assert_eq!(level(&n, Some(5), NOW).0, Level::All);
        assert_eq!(level(&n, Some(6), NOW).0, Level::Nothing);
        // Back to inheriting, and then nothing is left to store.
        set(&mut n, Some(5), None);
        assert_eq!(level(&n, Some(5), NOW), (Level::Nothing, Source::Server));
        set(&mut n, None, None);
        assert_eq!(n, Notifications::default());
    }

    #[test]
    fn what_each_level_alerts_for() {
        let e = |level, ignore_mass| Effective { level, source: Source::Default, until: None, ignore_mass };
        let kinds = [Kind::Ordinary, Kind::Mass, Kind::Direct];
        for (level, ignore, alerts) in [
            (Level::All, false, [true, true, true]),
            (Level::All, true, [true, true, true]),
            (Level::Mentions, false, [false, true, true]),
            (Level::Mentions, true, [false, false, true]),
            (Level::Nothing, false, [false; 3]),
            (Level::Nothing, true, [false; 3]),
        ] {
            assert_eq!(kinds.map(|k| e(level, ignore).alerts(k)), alerts, "{level:?} {ignore}");
        }
    }

    #[test]
    fn mass_mentions_are_inherited_separately_from_the_level() {
        let mut n = Notifications::default();
        let ignores = |n: &Notifications, c| n.effective(&bookmark(1), c, NOW).ignore_mass;
        n.edit(&bookmark(1), None, NOW, |r| r.ignore_mass = Some(true));
        set(&mut n, Some(5), Some(Level::All));
        assert!(ignores(&n, Some(5)) && ignores(&n, Some(6)));
        n.edit(&bookmark(1), Some(5), NOW, |r| r.ignore_mass = Some(false));
        assert!(!ignores(&n, Some(5)) && ignores(&n, Some(6)));
    }

    #[test]
    fn a_temporary_level_ends_and_the_rule_under_it_is_back() {
        let mut n = Notifications::default();
        set(&mut n, Some(5), Some(Level::All));
        for_a_while(&mut n, Some(5), Level::Nothing, Some(NOW + 100));
        assert_eq!(level(&n, Some(5), NOW), (Level::Nothing, Source::ChannelTemporary));
        assert_eq!(n.endings(NOW).collect::<Vec<_>>(), [NOW + 100]);
        assert_eq!(level(&n, Some(5), NOW + 99).0, Level::Nothing);
        assert_eq!(level(&n, Some(5), NOW + 100), (Level::All, Source::Channel));
        assert_eq!(n.lasting(&bookmark(1), Some(5)).level, Level::All);
        // The rule under it can change meanwhile, and that's what comes back.
        set(&mut n, Some(5), Some(Level::Mentions));
        assert_eq!(level(&n, Some(5), NOW).0, Level::Nothing);
        assert_eq!(level(&n, Some(5), NOW + 100), (Level::Mentions, Source::Channel));
        // One without an end stays until it's taken off.
        for_a_while(&mut n, Some(5), Level::Nothing, None);
        assert_eq!(level(&n, Some(5), i64::MAX).0, Level::Nothing);
        n.edit(&bookmark(1), Some(5), NOW, |r| r.temporary = None);
        assert_eq!(level(&n, Some(5), NOW).0, Level::Mentions);
    }

    #[test]
    fn muting_the_server_for_a_while_covers_every_channel() {
        let mut n = Notifications::default();
        set(&mut n, Some(5), Some(Level::All));
        for_a_while(&mut n, Some(6), Level::All, None);
        for_a_while(&mut n, None, Level::Nothing, Some(NOW + 100));
        for channel in [None, Some(5), Some(6), Some(7)] {
            assert_eq!(level(&n, channel, NOW), (Level::Nothing, Source::ServerTemporary));
        }
        assert_eq!(level(&n, Some(5), NOW + 100), (Level::All, Source::Channel));
        assert_eq!(level(&n, Some(6), NOW + 100), (Level::All, Source::ChannelTemporary));
        // Any other temporary level on the server is only its default: it doesn't unmute a
        // channel that's muted.
        set(&mut n, Some(5), Some(Level::Nothing));
        for_a_while(&mut n, None, Level::All, Some(NOW + 100));
        assert_eq!(level(&n, Some(5), NOW), (Level::Nothing, Source::Channel));
        assert_eq!(level(&n, Some(7), NOW), (Level::All, Source::ServerTemporary));
    }

    #[test]
    fn rules_only_apply_to_the_server_they_were_set_on() {
        let mut n = Notifications::default();
        let server = bookmark(1);
        set(&mut n, Some(5), Some(Level::Nothing));
        assert_eq!(n.effective(&bookmark(2), Some(5), NOW).level, Level::Mentions, "the same channel id elsewhere");
        let mut same = server.clone();
        same.fingerprint = Some("aa1".into());
        same.address = "HOST1:7710".into();
        assert_eq!(n.effective(&same, Some(5), NOW).level, Level::Nothing);
        for other in [
            Bookmark { fingerprint: Some("BB".into()), ..server.clone() },
            Bookmark { address: "elsewhere:7710".into(), ..server.clone() },
        ] {
            assert_eq!(n.effective(&other, Some(5), NOW).level, Level::Mentions);
            // Setting something there replaces what the old server left behind.
            let mut n = n.clone();
            n.edit(&other, None, NOW, |r| r.ignore_mass = Some(true));
            assert_eq!(n.effective(&other, Some(5), NOW).level, Level::Mentions);
            assert_eq!(n.effective(&server, Some(5), NOW).level, Level::Mentions);
        }
    }

    #[test]
    fn a_certificate_learned_later_is_noted() {
        let mut n = Notifications::default();
        let new = Bookmark { fingerprint: None, ..bookmark(1) };
        n.edit(&new, None, NOW, |r| r.level = Some(Level::All));
        assert!(n.learned(&bookmark(1)));
        assert!(!n.learned(&bookmark(1)));
        let reinstalled = Bookmark { fingerprint: Some("BB".into()), ..new };
        assert_eq!(n.effective(&reinstalled, None, NOW).level, Level::Mentions);
    }

    const MIN: i64 = 60_000;

    /// How long an hour's mute lasts in all, in minutes, if `clock` and `running` say what the
    /// two clocks show (in minutes since it was set) after so many.
    fn lasts(clock: impl Fn(i64) -> i64, running: impl Fn(i64) -> i64) -> i64 {
        let mut n = Notifications::default();
        for_a_while(&mut n, None, Level::Nothing, Some(NOW + 60 * MIN));
        for passed in 0..1000 {
            let now = NOW + clock(passed) * MIN;
            n.keep_time(now, running(passed) * MIN);
            if level(&n, None, now).0 != Level::Nothing {
                return passed;
            }
            // Nor does it say it will be longer.
            assert!(n.endings(now).all(|until| until <= now + (60 - running(passed)) * MIN));
        }
        panic!("it never ended")
    }

    #[test]
    fn a_mute_never_lasts_longer_than_it_was_set_for() {
        const YEAR: i64 = 365 * 24 * 60;
        let steady = |passed| passed;
        assert_eq!(lasts(steady, steady), 60);
        // The clock is set back after 50 minutes, within the hour and by a year.
        for back in [45, 50, YEAR] {
            assert_eq!(lasts(|p| if p < 50 { p } else { p - back }, steady), 60, "back {back}");
        }
        // Set back twice.
        assert_eq!(lasts(|p| p - p / 20 * 15, steady), 60);
        // Set forward, it ends when it said it would.
        assert_eq!(lasts(|p| if p < 20 { p } else { p + 30 }, steady), 30);
    }

    #[test]
    fn sleep_counts_and_never_ends_a_mute_early() {
        let steady = |passed| passed;
        // Asleep from the 10th to the 40th minute, on systems whose running clock stands still
        // meanwhile and on those where it goes on.
        let stands_still = |p: i64| if p < 10 { p } else { (p - 30).max(10) };
        assert_eq!(lasts(steady, stands_still), 60);
        assert_eq!(lasts(steady, steady), 60);
        // Asleep past the end.
        assert_eq!(lasts(|p| if p < 10 { p } else { p + 300 }, steady), 10);
    }

    #[test]
    fn time_away_is_measured_by_the_clock() {
        let hour = NOW + 60 * MIN;
        let mut n = Notifications::default();
        for_a_while(&mut n, None, Level::Nothing, Some(hour));
        for_a_while(&mut n, Some(5), Level::All, None);
        n.keep_time(NOW, 5_000 * MIN);
        // Fireside starts again, and with it the running clock.
        let restart = |n: &Notifications| toml::from_str::<Notifications>(&toml::to_string(n).unwrap()).unwrap();
        let mut later = restart(&n);
        assert!(!later.keep_time(NOW + 50 * MIN, 0));
        assert_eq!(later.endings(NOW).collect::<Vec<_>>(), [hour]);
        assert!(later.keep_time(NOW + 51 * MIN, 10 * MIN), "ten minutes were left");
        // The clock was years ahead when it was set, and is right now.
        let then = NOW - 1_000_000 * MIN;
        let mut fixed = restart(&n);
        assert!(fixed.keep_time(then, 0) && !fixed.keep_time(then, 0));
        assert_eq!(level(&fixed, None, then + 60 * MIN - 1), (Level::Nothing, Source::ServerTemporary));
        assert_eq!(level(&fixed, None, then + 60 * MIN), (Level::Mentions, Source::Default));
        assert_eq!(level(&fixed, Some(5), i64::MAX).0, Level::All, "until it's taken off");
        // Once it's over it stays over.
        assert!(n.keep_time(hour, 5_060 * MIN));
        n.keep_time(then, 5_060 * MIN);
        assert_eq!(level(&n, None, then).0, Level::Mentions);
        assert_eq!(level(&n, Some(5), then).0, Level::All);
    }

    #[test]
    fn what_comes_after_the_servers_mute() {
        let mut n = Notifications::default();
        let after = |n: &Notifications| {
            let e = n.after_server(&bookmark(1), 5, NOW);
            (e.level, e.source)
        };
        set(&mut n, Some(5), Some(Level::All));
        for until in [Some(NOW + 100), None] {
            for_a_while(&mut n, None, Level::Nothing, until);
            assert_eq!(after(&n), (Level::All, Source::Channel));
        }
        // Its own mute outlasts the server's, ends with it, or is over before.
        for (own, server, expected) in [
            (Some(200), Some(100), Source::ChannelTemporary),
            (None, Some(100), Source::ChannelTemporary),
            (Some(100), Some(100), Source::Channel),
            (Some(50), Some(100), Source::Channel),
            // Taken off this moment, the channel's is still there.
            (Some(50), None, Source::ChannelTemporary),
        ] {
            for_a_while(&mut n, Some(5), Level::Nothing, own.map(|t| NOW + t));
            for_a_while(&mut n, None, Level::Nothing, server.map(|t| NOW + t));
            assert_eq!(after(&n).1, expected, "{own:?} under {server:?}");
        }
        n.edit(&bookmark(1), Some(5), NOW, |r| *r = Rule::default());
        set(&mut n, None, Some(Level::All));
        assert_eq!(after(&n), (Level::All, Source::Server));
    }

    #[test]
    fn a_file_that_cant_be_loaded_is_kept() {
        let dir = std::env::temp_dir().join(format!("fireside-test-notify-damaged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("me.toml");
        assert_eq!(Notifications::load(&path), Ok(Notifications::default()), "none yet");
        for (n, bytes) in [(1, &b"[[server"[..]), (2, b"\xff\xfe"), (3, b"server = 5")] {
            std::fs::write(&path, bytes).unwrap();
            assert!(matches!(Notifications::load(&path), Err(LoadError::Damaged(_))), "{n}");
            set_aside(&path).unwrap();
            assert!(!path.exists());
            assert_eq!(std::fs::read(dir.join(format!("me.damaged-{n}"))).unwrap(), bytes);
        }
        assert_eq!(std::fs::read(dir.join("me.damaged-1")).unwrap(), b"[[server", "the first is still there");
        set_aside(&path).expect("nothing left to move");
        assert!(!dir.join("me.damaged-4").exists());
        // Something there that can't be read as a file.
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(Notifications::load(&path), Err(LoadError::Unreadable(_))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_from_other_versions_keep_what_is_known() {
        let dir = std::env::temp_dir().join(format!("fireside-test-notify-versions-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("me.toml");
        // A level, a field and a table that aren't known here, and a temporary level without the
        // time it was set.
        let newer = r#"
            sounds = "soft"
            [[server]]
            id = 1
            address = "host1:7710"
            [server.rule]
            level = "highlights"
            ignore_mass = true
            [server.schedule]
            from = "22:00"
            [[server.channel]]
            id = 5
            [server.channel.rule]
            level = "nothing"
            [server.channel.rule.temporary]
            level = "highlights"
            until = 2000000
            [[server.channel]]
            id = 6
            [server.channel.rule.temporary]
            level = "nothing"
            until = 2000000
        "#;
        std::fs::write(&path, newer).unwrap();
        let mut n = Notifications::load(&path).unwrap();
        assert!(!n.keep_time(NOW, 0));
        assert_eq!(level(&n, None, NOW), (Level::Mentions, Source::Default));
        assert!(n.effective(&bookmark(1), None, NOW).ignore_mass);
        assert_eq!(level(&n, Some(5), NOW), (Level::Nothing, Source::Channel));
        assert_eq!(level(&n, Some(6), NOW), (Level::Nothing, Source::ChannelTemporary));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn survives_a_restart() {
        let paths = Paths { dir: std::env::temp_dir().join(format!("fireside-test-notify-{}", std::process::id())) };
        let me = fireside_identity::Identity::generate("me").unwrap().uid();
        let other = fireside_identity::Identity::generate("other").unwrap().uid();
        assert_eq!(Notifications::load(&paths.notifications(me)).unwrap(), Notifications::default());

        let mut n = Notifications::default();
        n.edit(&bookmark(1), None, NOW, |r| {
            r.level = Some(Level::All);
            r.ignore_mass = Some(true);
            r.temporary = Some(Temporary::new(Level::Nothing, NOW, Some(NOW + 100)));
        });
        for_a_while(&mut n, Some(5), Level::Mentions, None);
        n.edit(&bookmark(2), Some(5), NOW, |r| r.level = Some(Level::Nothing));
        n.save(&paths.notifications(me)).unwrap();
        n.save(&paths.notifications(other)).unwrap();
        let loaded = Notifications::load(&paths.notifications(me)).unwrap();
        assert_eq!(loaded, n);
        // It ran out while Fireside was closed.
        assert_eq!(loaded.effective(&bookmark(1), None, NOW + 100).level, Level::All);

        // Leaving a server drops it for every identity, and only it.
        forget_server(&paths, 1);
        for uid in [me, other] {
            let n = Notifications::load(&paths.notifications(uid)).unwrap();
            assert_eq!(n.effective(&bookmark(1), None, NOW).source, Source::Default);
            assert_eq!(n.effective(&bookmark(2), Some(5), NOW).level, Level::Nothing);
        }
        // Forgetting an identity takes its settings with it, and only its.
        crate::store::save_saved_identity(
            &paths,
            &fireside_identity::Identity::generate("third").unwrap(),
            &Default::default(),
        )
        .unwrap();
        let third = crate::store::list_saved_identities(&paths, me)[0].identity.uid();
        for uid in [me, third] {
            std::fs::write(paths.notifications(uid), "damaged").unwrap();
            set_aside(&paths.notifications(uid)).unwrap();
            n.save(&paths.notifications(uid)).unwrap();
        }
        crate::store::forget_identity(&paths, third).unwrap();
        let mine = paths.notifications(me);
        let mut left = fs::entries(&paths.notifications_dir());
        left.retain(|p| *p != paths.notifications(other));
        left.sort();
        assert_eq!(left, [mine.with_extension("damaged-1"), mine]);
        std::fs::remove_dir_all(&paths.dir).unwrap();
    }
}
