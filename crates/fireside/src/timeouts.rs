//! Timeouts: your own, who else is in one (for people who may time others out), and picking how
//! long. The server keeps the time and says when one is over (see [`fireside_proto::timeouts`]);
//! the clocks here only count down what it said. Drawing lives in `ui/timeouts.rs`.

use fireside_core::Command;
use fireside_proto::timeouts::{MAX_SECS, MIN_SECS, SINCE, Timeout, in_words};
use fireside_proto::{ClientMsg, Permissions, ServerMsg};
use rune::{Cx, TextEdit};
use web_time::{Duration, Instant};

use crate::state::{Server, State, Status};

/// Key of the field for a length of your own.
pub const AMOUNT: &str = "moderation/amount";
/// The lengths offered in the dialog, in seconds.
pub const PRESETS: [(u32, &str); 4] =
    [(5 * 60, "5 minutes"), (3600, "1 hour"), (86_400, "1 day"), (7 * 86_400, "1 week")];

/// Until when, by this device's own clock, from what the server said was left.
fn until(left_secs: u32) -> Instant {
    Instant::now() + Duration::from_secs(left_secs.min(MAX_SECS).into())
}

/// What's left until then, in seconds, rounded up.
fn left(until: Instant) -> u32 {
    until.saturating_duration_since(Instant::now()).as_millis().div_ceil(1000) as u32
}

/// What's left, in words. Once this device's clock runs out it's still not over: the server says.
pub fn left_in_words(secs: u32) -> String {
    if secs < 60 { "less than a minute".to_owned() } else { in_words(secs) }
}

/// The timeout you're in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Own {
    until: Instant,
    /// Empty if none was given.
    pub reason: String,
}

impl Own {
    pub fn left(&self) -> String {
        left_in_words(left(self.until))
    }
}

/// Someone else's.
#[derive(Debug, Clone)]
pub struct Held {
    pub timeout: Timeout,
    until: Instant,
}

impl Held {
    fn new(timeout: Timeout) -> Self {
        Self { until: until(timeout.left_secs), timeout }
    }

    pub fn left(&self) -> String {
        left_in_words(left(self.until))
    }
}

/// What a server said about timeouts.
#[derive(Default)]
pub struct Timeouts {
    pub own: Option<Own>,
    /// Everyone's, while you may time people out. The server keeps it current.
    pub list: Vec<Held>,
    /// The first page of it is here.
    loaded: bool,
    loading: bool,
    /// The server refused to send it, or the rest of it.
    failed: bool,
}

impl Timeouts {
    fn put(&mut self, timeout: Timeout) {
        self.list.retain(|h| h.timeout.uid != timeout.uid);
        self.list.push(Held::new(timeout));
    }

    /// Follows the server's messages. Returns where the next page starts, if there's one.
    pub fn saw(&mut self, msg: &ServerMsg) -> Option<String> {
        match msg {
            ServerMsg::TimedOut(own) => {
                self.own = own
                    .as_ref()
                    .map(|t| Own { until: until(t.left_secs), reason: fireside_proto::bans::clean_reason(&t.reason) });
            }
            ServerMsg::Timeouts { after, timeouts, next } => {
                if after.is_none() {
                    self.list.clear();
                }
                timeouts.iter().for_each(|t| self.put(t.clone()));
                (self.loaded, self.loading, self.failed) = (true, next.is_some(), false);
                return next.clone();
            }
            // Until the first page is here, that will have them.
            ServerMsg::TimeoutSet(timeout) if self.loaded => self.put(timeout.clone()),
            ServerMsg::TimeoutEnded { uid } => self.list.retain(|h| h.timeout.uid != *uid),
            ServerMsg::Error { .. } if self.loading => (self.loading, self.failed) = (false, true),
            _ => {}
        }
        None
    }

    fn forget_list(&mut self) {
        *self = Self { own: self.own.take(), ..Self::default() };
    }
}

impl Server {
    /// The timeout `uid` is in, as far as you may know.
    pub fn timeout_of(&self, uid: &str) -> Option<&Held> {
        self.timeouts.list.iter().find(|h| h.timeout.uid == uid)
    }

    /// Whether you're timed out here. The server refuses everything others would notice, so
    /// nothing of it is offered.
    pub fn timed_out(&self) -> bool {
        self.timeouts.own.is_some()
    }

    /// `perms`, less what a timeout takes away: all but seeing and listening.
    pub fn while_timed_out(&self, perms: Permissions) -> Permissions {
        let left = Permissions::VIEW_CHANNELS | Permissions::CONNECT_VOICE;
        if self.timed_out() { perms.intersection(left) } else { perms }
    }

    fn may_time_out(&self) -> bool {
        self.status == Status::Online && self.supports(SINCE) && self.can(Permissions::TIMEOUT_MEMBERS)
    }
}

impl State {
    /// Asks who's timed out as soon as you may know, and forgets it once you may not. Called
    /// whenever that could have changed.
    pub fn sync_timeouts(&mut self, index: usize) {
        let server = &mut self.servers[index];
        let t = &server.timeouts;
        let asked = t.loaded || t.loading || t.failed;
        match server.may_time_out() {
            false if asked => server.timeouts.forget_list(),
            true if !asked => self.fetch_timeouts(index, None),
            _ => {}
        }
    }

    /// Asks again for a list that didn't all come.
    pub fn retry_timeouts(&mut self, index: usize) {
        if self.servers[index].timeouts.failed && self.servers[index].may_time_out() {
            self.fetch_timeouts(index, None);
        }
    }

    /// Asks for the timeouts after the UID `after`.
    pub fn fetch_timeouts(&mut self, index: usize, after: Option<String>) {
        let server = &mut self.servers[index];
        if server.status != Status::Online {
            return;
        }
        (server.timeouts.loading, server.timeouts.failed) = (true, false);
        let server = server.bookmark.id;
        self.command(Command::Send { server, msg: ClientMsg::FetchTimeouts { after } });
    }

    /// The server says you're timed out (or for how long now), or aren't any more.
    pub fn own_timeout_changed(&mut self, index: usize, was: bool) {
        let server = &self.servers[index];
        let id = server.bookmark.id;
        if !server.timed_out() {
            if was {
                // The server kept these as they were. It gets them again as they are now.
                let me = &self.me;
                let (nickname, avatar, profile) = (me.nickname.clone(), me.avatar, me.profile.clone());
                self.command(Command::Send { server: id, msg: ClientMsg::SetProfile { nickname, avatar, profile } });
            }
            return;
        }
        // What was on its way is refused: back in the message box with it.
        self.slow_mode.refuse_texts(id);
        self.restore_refused();
        if self.edit.target.is_some_and(|(server, ..)| server == id) {
            self.stop_editing();
        }
        let recording = self.voice_messages.recording.as_ref().map(|r| &r.spot);
        if matches!(recording, Some(crate::attach::Spot::Channel(server, _)) if *server == id) {
            self.stop_recording(Some("You were timed out, so the recording stopped here.".to_owned()));
        }
        // The browser app has none: it sends no video.
        #[cfg(not(target_arch = "wasm32"))]
        if self.voice_server().is_some_and(|s| s.bookmark.id == id) {
            self.close_share_picker();
            self.close_camera_picker();
        }
    }

    /// The timeout that keeps you from being heard or seen in the call you're in.
    pub fn call_timeout(&self) -> Option<&Own> {
        self.voice_server()?.timeouts.own.as_ref()
    }
}

/// Rebuilds the view as what's left of the timeouts on screen changes, once a minute at most.
pub fn wake(s: &State, cx: &mut Cx<State>) {
    let shown = [s.current(), s.voice_server()].into_iter().flatten();
    let own = shown.filter_map(|server| server.timeouts.own.as_ref()).map(|o| o.until);
    // Others' only show on their card and in the dialog.
    let looking = s.profile_card.is_some() || s.moderation.is_some();
    let others = s.current().filter(|_| looking).into_iter().flat_map(|server| &server.timeouts.list).map(|h| h.until);
    let now = Instant::now();
    let step = |until: Instant| {
        let left = until.saturating_duration_since(now).as_millis() as i64;
        // Rounded up, so it changes as a whole minute is crossed.
        (left > 0).then(|| (left - 1) % 60_000 + 1)
    };
    if let Some(step) = own.chain(others).filter_map(step).min() {
        cx.wake_at_unix(crate::slow_mode::now_ms() + step);
    }
}

// ---------------------------------------------------------------------------------------------
// How long

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Minutes,
    Hours,
    Days,
}

impl Unit {
    pub const ALL: [Self; 3] = [Self::Minutes, Self::Hours, Self::Days];

    pub fn label(self) -> &'static str {
        match self {
            Self::Minutes => "Minutes",
            Self::Hours => "Hours",
            Self::Days => "Days",
        }
    }

    fn secs(self) -> u32 {
        match self {
            Self::Minutes => 60,
            Self::Hours => 3600,
            Self::Days => 86_400,
        }
    }
}

/// The length picked in the dialog.
pub struct Length {
    /// One of [`PRESETS`], or `None` for your own.
    pub preset: Option<u32>,
    pub amount: TextEdit,
    pub unit: Unit,
}

impl Default for Length {
    fn default() -> Self {
        Self { preset: Some(PRESETS[1].0), amount: TextEdit::new("2"), unit: Unit::Hours }
    }
}

impl Length {
    /// In seconds, or what's wrong with it.
    pub fn secs(&self) -> Result<u32, String> {
        if let Some(secs) = self.preset {
            return Ok(secs);
        }
        let amount: u32 = match self.amount.text.trim() {
            "" => return Err("Type how long.".to_owned()),
            // Too long for a number is too long for a timeout.
            digits if digits.bytes().all(|b| b.is_ascii_digit()) => digits.parse().unwrap_or(u32::MAX),
            _ => return Err("Type a whole number.".to_owned()),
        };
        let secs = amount.saturating_mul(self.unit.secs());
        if secs < MIN_SECS {
            Err(format!("The shortest is {}.", in_words(MIN_SECS)))
        } else if secs > MAX_SECS {
            Err(format!("The longest is {}.", in_words(MAX_SECS)))
        } else {
            Ok(secs)
        }
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::Event;
    use fireside_proto::timeouts::OwnTimeout;
    use fireside_proto::{AdminAction, PROTOCOL_VERSION};
    use rune::Runtime;

    use super::*;
    use crate::bans::tests::{JUNIPER, ROOK, pick, roles, sent, window};
    use crate::state::{Page, ServerTab};
    use crate::test_support::{click, right_click, says};

    /// What's sent about timeouts, and changes to anyone.
    fn ours(commands: Vec<Command>) -> Vec<ClientMsg> {
        let ours = |m: &ClientMsg| {
            matches!(m, ClientMsg::Admin(_) | ClientMsg::FetchTimeouts { .. } | ClientMsg::SetProfile { .. })
        };
        sent(commands).into_iter().filter(ours).collect()
    }

    fn timed_out(rt: &mut Runtime<State>, left_secs: u32, reason: &str) {
        says(rt, ServerMsg::TimedOut(Some(OwnTimeout { left_secs, reason: reason.into() })));
    }

    fn timeout(uid: &str, left_secs: u32) -> Timeout {
        Timeout {
            uid: uid.into(),
            nickname: uid.into(),
            avatar: None,
            roles: Vec::new(),
            secs: 3600,
            left_secs,
            reason: "spam".into(),
            by: None,
        }
    }

    fn all(rt: &mut Runtime<State>, timeouts: Vec<Timeout>, next: Option<&str>) {
        says(rt, ServerMsg::Timeouts { after: None, timeouts, next: next.map(Into::into) });
    }

    fn items(rt: &mut Runtime<State>) -> Vec<bool> {
        let menu = rt.popup_menu().expect("a menu opens");
        let has = ["time-out", "lift-timeout", "kick", "ban"].map(|id| menu.find(id).is_some()).to_vec();
        rt.resolve_popup(None).unwrap();
        has
    }

    #[test]
    fn every_menu_offers_it_and_asks_how_long() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        type Open = fn(&mut Runtime<State>);
        let ways: [Open; 4] = [
            |rt| {
                right_click(rt, "member-2");
                pick(rt, "time-out");
            },
            |rt| {
                click(rt, "member-2");
                click(rt, "profile-card/time-out");
            },
            |rt| {
                rt.update(|s, _| s.open_server_settings(ServerTab::Members));
                rt.frame(1.0);
                click(rt, &format!("members/{JUNIPER}/more"));
                pick(rt, "time-out");
            },
            // Connected or not.
            |rt| {
                right_click(rt, &format!("member-offline-{ROOK}"));
                pick(rt, "time-out");
            },
        ];
        for (open, uid) in ways.into_iter().zip([JUNIPER, JUNIPER, JUNIPER, ROOK]) {
            open(&mut rt);
            assert!(rt.find("moderation").is_some() && rt.find(AMOUNT).is_none());
            assert_eq!(rt.state.moderation_length.preset, Some(3600), "nothing left over");
            click(&mut rt, "moderation/for-86400");
            rt.state.moderation_reason = TextEdit::new(" calm\ndown ");
            ours(commands());
            click(&mut rt, "moderation/confirm");
            let action = AdminAction::TimeOut { uid: uid.into(), secs: 86_400, reason: "calm down".into() };
            assert_eq!(ours(commands()), [ClientMsg::Admin(action)]);
            assert!(rt.find("moderation").is_none());
            rt.update(|s, _| s.page = Page::Server);
            rt.frame(1.0);
        }
    }

    #[test]
    fn a_length_of_your_own_has_to_be_one() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        rt.update(|s, _| s.open_moderation(crate::bans::Action::TimeOut, JUNIPER));
        rt.frame(1.0);
        click(&mut rt, "moderation/for-other");
        click(&mut rt, "moderation/unit-Days");
        ours(commands());
        for wrong in ["", " ", "0", "29", "1.5", "-1", "many", "99999999"] {
            rt.update(|s, _| s.moderation_length.amount = TextEdit::new(wrong));
            rt.frame(1.0);
            assert!(rt.find("moderation/length").is_some(), "{wrong}");
            click(&mut rt, "moderation/confirm");
            assert!(ours(commands()).is_empty() && rt.state.moderation.is_some(), "{wrong}");
        }
        rt.update(|s, _| s.moderation_length.amount = TextEdit::new(" 28 "));
        rt.frame(1.0);
        click(&mut rt, "moderation/confirm");
        let action = AdminAction::TimeOut { uid: JUNIPER.into(), secs: MAX_SECS, reason: String::new() };
        assert_eq!(ours(commands()), [ClientMsg::Admin(action)]);
        for (unit, amount, secs) in [(Unit::Minutes, "1", 60), (Unit::Hours, "36", 36 * 3600)] {
            assert_eq!(Length { preset: None, amount: TextEdit::new(amount), unit }.secs(), Ok(secs));
        }
    }

    /// Not offered, not asked about, and the permission isn't shown on roles.
    #[test]
    fn older_servers_have_none_of_it() {
        let (mut rt, mut commands) = window(SINCE - 1);
        says(&mut rt, ServerMsg::ServerOwner { uid: None });
        right_click(&mut rt, "member-2");
        assert_eq!(items(&mut rt), [false, false, true, true]);
        click(&mut rt, "member-2");
        assert!(rt.find("profile-card/kick").is_some() && rt.find("profile-card/time-out").is_none());
        rt.update(|s, _| s.open_moderation(crate::bans::Action::TimeOut, JUNIPER));
        assert!(rt.state.moderation.is_none() && ours(commands()).is_empty());
        assert!(rt.state.servers[0].unsupported_permissions().has(Permissions::TIMEOUT_MEMBERS));
    }

    #[test]
    fn who_is_timed_out_is_known_while_you_may_know() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        // Asked for as soon as anything is heard, without opening settings, and once.
        rt.state.servers[0].timeouts = Timeouts::default();
        says(&mut rt, ServerMsg::ServerOwner { uid: None });
        says(&mut rt, ServerMsg::ServerOwner { uid: None });
        assert_eq!(ours(commands()), [ClientMsg::FetchTimeouts { after: None }]);
        all(&mut rt, vec![timeout("x", 60)], Some("x"));
        assert_eq!(ours(commands()), [ClientMsg::FetchTimeouts { after: Some("x".into()) }]);
        all(&mut rt, vec![timeout(ROOK, 90)], None);
        says(&mut rt, ServerMsg::TimeoutSet(timeout(JUNIPER, 600)));
        assert!(rt.find(&format!("timed-out-{JUNIPER}")).is_some());
        assert!(rt.find(&format!("timed-out-{ROOK}")).is_some());
        assert_eq!(rt.state.servers[0].timeout_of(JUNIPER).unwrap().left(), "10 minutes");

        right_click(&mut rt, "member-2");
        assert_eq!(items(&mut rt), [true, true, true, true]);
        click(&mut rt, "member-2");
        assert!(rt.find("profile-card/timed-out").is_some());
        click(&mut rt, "profile-card/lift-timeout");
        assert!(rt.find("moderation/already").is_some() && rt.find("moderation/reason").is_none());
        click(&mut rt, "moderation/confirm");
        assert_eq!(ours(commands()), [ClientMsg::Admin(AdminAction::LiftTimeout { uid: JUNIPER.into() })]);
        // It ends while the dialog is open.
        rt.update(|s, _| s.open_moderation(crate::bans::Action::LiftTimeout, JUNIPER));
        says(&mut rt, ServerMsg::TimeoutEnded { uid: JUNIPER.into() });
        click(&mut rt, "moderation/confirm");
        assert!(rt.find("moderation/refused").is_some() && ours(commands()).is_empty());
        click(&mut rt, "moderation/cancel");
        assert!(rt.find(&format!("timed-out-{JUNIPER}")).is_none());

        roles(&mut rt, |admin| admin.permissions = Permissions::KICK_MEMBERS);
        assert!(rt.find(&format!("timed-out-{ROOK}")).is_none() && rt.state.servers[0].timeouts.list.is_empty());
        right_click(&mut rt, "member-2");
        assert_eq!(items(&mut rt), [false, false, true, false]);
        roles(&mut rt, |admin| admin.permissions = Permissions::ADMINISTRATOR);
        assert_eq!(ours(commands()), [ClientMsg::FetchTimeouts { after: None }]);
        // Refused, it isn't asked for over and over.
        says(&mut rt, ServerMsg::Error { message: "slow down".into() });
        says(&mut rt, ServerMsg::ServerOwner { uid: None });
        assert!(ours(commands()).is_empty());
        rt.update(|s, _| s.open_server_settings(ServerTab::Members));
        assert_eq!(ours(commands()), [ClientMsg::FetchTimeouts { after: None }]);
    }

    /// Nothing the server would refuse is offered, and the message box says why and how long. It's
    /// over when the server says so, not when this device's clock does.
    #[test]
    fn your_own_takes_the_controls_away_until_the_server_says_its_over() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        let channel = rt.state.servers[0].text_channel.unwrap();
        let mine = {
            let me = rt.state.servers[0].me().unwrap().uid.clone();
            rt.state.servers[0].messages[&channel].iter().find(|m| m.author_uid == me).unwrap().clone()
        };
        let may = |s: &State| {
            let server = &s.servers[0];
            let all = [
                server.can_in(channel, Permissions::SEND_MESSAGES),
                server.can_react(channel),
                server.can_join_reactions(channel),
                server.can_delete(&mine),
                server.can_edit(&mine),
                server.can(Permissions::ADMINISTRATOR),
                server.can_open_tab(ServerTab::Roles),
                server.moderates(channel),
            ];
            (all.iter().any(|m| *m), all.iter().all(|m| *m))
        };
        assert_eq!(may(&rt.state), (true, true));
        // On its way when it starts: refused, so it's back in the message box.
        rt.state.draft = TextEdit::new("one more thing");
        rt.update(|s, _| s.send_draft());
        assert_eq!(rt.state.draft.text, "");
        rt.update(|s, _| s.open_server_settings(ServerTab::Roles));
        rt.state.page = Page::Server;
        timed_out(&mut rt, 5400, "calm\ndown");
        assert_eq!(rt.state.draft.text, "one more thing");
        assert_eq!(may(&rt.state), (false, false));
        assert!(rt.state.servers[0].can_in(channel, Permissions::VIEW_CHANNELS));
        assert!(rt.find("chat/timed-out").is_some() && rt.find("chat/timed-out/reason").is_some());
        assert_eq!(rt.state.servers[0].timeouts.own.as_ref().unwrap().left(), "1 hour 30 minutes");
        assert_eq!(rt.state.servers[0].timeouts.own.as_ref().unwrap().reason, "calm down");
        ours(commands());
        rt.update(|s, _| s.send_draft());
        let texts = |c: Vec<Command>| sent(c).iter().filter(|m| matches!(m, ClientMsg::SendText { .. })).count();
        assert_eq!((texts(commands()), rt.state.draft.text.as_str()), (0, "one more thing"));
        right_click(&mut rt, "member-2");
        assert_eq!(items(&mut rt), [false; 4]);

        timed_out(&mut rt, 0, "");
        assert_eq!(rt.state.servers[0].timeouts.own.as_ref().unwrap().left(), "less than a minute");
        assert!(rt.find("chat/timed-out").is_some() && rt.find("chat/timed-out/reason").is_none());
        commands();
        says(&mut rt, ServerMsg::TimedOut(None));
        assert!(rt.find("chat/timed-out").is_none());
        assert_eq!(may(&rt.state), (true, true));
        assert_eq!(rt.state.draft.text, "one more thing");
        // The name and picture picked meanwhile, and what only people who may time out hear.
        let news = ours(commands());
        assert!(
            matches!(news.as_slice(), [ClientMsg::SetProfile { .. }, ClientMsg::FetchTimeouts { after: None }]),
            "{news:?}"
        );
    }

    #[test]
    fn in_a_call_it_says_youre_only_listening() {
        let (mut rt, _commands) = window(PROTOCOL_VERSION);
        assert!(rt.find("me/share-screen").is_some() && rt.find("me/timed-out").is_none());
        rt.update(|s, _| s.open_share_picker());
        assert!(rt.state.video.picker.is_some());
        timed_out(&mut rt, 600, "");
        assert!(rt.find("me/timed-out").is_some() && rt.find("me/share-screen").is_none());
        assert!(rt.find("me/leave-voice").is_some(), "they can still leave");
        assert!(rt.state.video.picker.is_none());
        rt.update(|s, _| {
            s.open_share_picker();
            s.open_camera_picker();
        });
        assert!(rt.state.video.picker.is_none() && rt.state.video.camera_picker.is_none());
        says(&mut rt, ServerMsg::TimedOut(None));
        assert!(rt.find("me/timed-out").is_none() && rt.find("me/share-screen").is_some());
    }

    #[test]
    fn no_sounds_to_play_or_to_come_in_with() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        crate::demo_sounds(&mut rt.state);
        rt.update(|s, _| s.open_soundboard());
        rt.frame(1.0);
        let sounds = |c: Vec<Command>| {
            let sound = |m: &ClientMsg| matches!(m, ClientMsg::PlaySound { .. } | ClientMsg::SetEntrySound { .. });
            sent(c).into_iter().filter(sound).count()
        };
        for (timeout, sends) in [(Some(OwnTimeout { left_secs: 600, reason: String::new() }), 0), (None, 2)] {
            says(&mut rt, ServerMsg::TimedOut(timeout));
            commands();
            click(&mut rt, "soundboard/play-1");
            click(&mut rt, "soundboard/entry-1");
            assert_eq!(sounds(commands()), sends);
            assert_eq!(rt.find("soundboard/footer").is_some(), sends > 0, "how to pick one");
        }
    }

    #[test]
    fn another_identity_starts_afresh() {
        let (mut rt, _commands) = window(PROTOCOL_VERSION);
        all(&mut rt, vec![timeout(ROOK, 90)], None);
        rt.update(|s, _| s.open_moderation(crate::bans::Action::TimeOut, ROOK));
        rt.state.moderation_length.preset = None;
        timed_out(&mut rt, 600, "sekrit");
        rt.update(|s, _| s.apply(Event::IdentitySwitched));
        rt.frame(1.0);
        let t = &rt.state.servers[0].timeouts;
        assert!(t.own.is_none() && t.list.is_empty() && rt.state.moderation.is_none());
        assert!(rt.state.moderation_length.preset.is_some() && rt.find("chat/timed-out").is_none());
    }
}
