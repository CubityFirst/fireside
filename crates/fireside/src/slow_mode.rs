//! Slow mode on the client: a countdown in the composer so the app never sends a message the
//! server would refuse.
//!
//! The server is the authority (see `fireside_proto::slow_mode`). The client tracks when you last
//! posted in each channel and, when the server does refuse something, the wait it gave. The later
//! of the two wins.

use std::collections::{HashMap, VecDeque};
use web_time::{SystemTime, UNIX_EPOCH};

use fireside_core::ServerEvent;
use fireside_core::files::JobId;
use fireside_proto::automod::HeldMessage;
use fireside_proto::slow_mode::PRESETS;
use fireside_proto::{ChannelId, Permissions, ServerMsg, TextLimit};
use rune::{PopupItem, PopupMenu, Tx};

use crate::state::{State, Status};

/// Anchor for the dialog's slow mode menu.
pub const DIALOG_MENU: &str = "dialog/slow-mode";

/// A server bookmark id and one of its channels.
type Key = (u64, ChannelId);

/// How long until you can post, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wait {
    pub remaining_ms: u64,
    pub reason: TextLimit,
}

/// A message sent and not yet answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unanswered {
    Text(String),
    /// One with files, which `attach.rs` holds on to.
    Files(JobId),
}

#[derive(Default)]
pub struct Cooldowns {
    /// When the server last accepted a post of yours in each channel, Unix milliseconds on this
    /// machine's clock.
    posted: HashMap<Key, i64>,
    /// Messages sent and not yet answered, oldest first: when, and the text to put back in the
    /// composer if it's refused. The server answers each with an echo or a refusal, in order.
    pending: HashMap<Key, VecDeque<(i64, Unanswered)>>,
    /// Waits the server asked for: until when (Unix milliseconds), and why.
    server: HashMap<Key, (i64, TextLimit)>,
    /// Refused texts waiting to go back in the composer, oldest first, for when it's empty and
    /// showing their channel.
    refused_texts: HashMap<Key, VecDeque<String>>,
}

impl Cooldowns {
    /// The wait before posting in `key`, if any. `interval_secs` is the channel's slow mode, and
    /// `exempt` is true with Bypass slow mode (the server's flood limit still applies).
    pub fn wait(&self, key: Key, interval_secs: u32, exempt: bool, now: i64) -> Option<Wait> {
        let last_sent = self.posted.get(&key).copied().max(self.pending.get(&key).and_then(|q| q.back()).map(|p| p.0));
        let own = last_sent
            .filter(|_| !exempt && interval_secs > 0)
            .map(|at| (at.saturating_add(interval_secs as i64 * 1000), TextLimit::SlowMode));
        let server = self.server.get(&key).copied();
        // The later deadline wins, so a longer wait from the server overrides ours.
        let (until, reason) = [server, own].into_iter().flatten().max_by_key(|w| w.0)?;
        (until > now).then(|| Wait { remaining_ms: (until - now) as u64, reason })
    }

    /// You sent `body` in `key` just now. Counts from now until the server answers.
    pub fn sent(&mut self, key: Key, body: String, now: i64) {
        self.pending.entry(key).or_default().push_back((now, Unanswered::Text(body)));
    }

    /// As [`Self::sent`], for a message with files.
    pub fn sent_files(&mut self, key: Key, job: JobId, now: i64) {
        self.pending.entry(key).or_default().push_back((now, Unanswered::Files(job)));
    }

    /// `job` won't be answered.
    pub fn forget_job(&mut self, job: JobId) {
        self.pending.retain(|_, queue| {
            queue.retain(|(_, sent)| *sent != Unanswered::Files(job));
            !queue.is_empty()
        });
    }

    /// The server broadcast a message of yours in `key`. It recorded the post before sending
    /// this, so counting from here can't end before the server's wait does. `job` is the message
    /// with files it is, if it's one; those are sent off the UI's thread, so they and plain ones
    /// can be answered in another order than they're queued here.
    pub fn echoed(&mut self, key: Key, job: Option<JobId>, now: i64) {
        let at = self.posted.entry(key).or_insert(now);
        *at = (*at).max(now);
        match job {
            Some(job) => self.forget_job(job),
            None => {
                self.answered(key, |sent| matches!(sent, Unanswered::Text(_)));
            }
        }
    }

    /// History shows your latest message in `key` at `sent_at` (the server's Unix seconds).
    pub fn posted_at(&mut self, key: Key, sent_at: i64) {
        // Rounded up: the server only stores whole seconds.
        let at = sent_at.saturating_mul(1000).saturating_add(999);
        let last = self.posted.entry(key).or_insert(at);
        *last = (*last).max(at);
    }

    /// The server refused a message in `key`. It doesn't count as a post. Returns the one that was.
    pub fn refused(&mut self, key: Key, retry_after_ms: u32, reason: TextLimit, now: i64) -> Option<Unanswered> {
        let until = now.saturating_add(retry_after_ms as i64);
        let wait = self.server.entry(key).or_insert((until, reason));
        if until >= wait.0 {
            *wait = (until, reason);
        }
        self.answered(key, |_| true)
    }

    /// Takes the oldest message still waiting that `is` picks.
    fn answered(&mut self, key: Key, is: impl Fn(&Unanswered) -> bool) -> Option<Unanswered> {
        let queue = self.pending.get_mut(&key)?;
        let at = queue.iter().position(|(_, sent)| is(sent))?;
        let (_, sent) = queue.remove(at)?;
        if queue.is_empty() {
            self.pending.remove(&key);
        }
        Some(sent)
    }

    /// The connection to `server` ended or restarted: nothing in flight will be answered.
    pub fn reconnected(&mut self, server: u64) {
        self.pending.retain(|(s, _), _| *s != server);
    }

    /// You're someone else now, who hasn't posted anywhere yet. Refused texts stay, as the draft does.
    pub fn identity_switched(&mut self) {
        *self = Self { refused_texts: std::mem::take(&mut self.refused_texts), ..Default::default() };
    }

    /// The server takes no more messages from you: what it hasn't answered goes back in the
    /// composer. (Messages with files stay in the tray, with why.)
    pub fn refuse_texts(&mut self, server: u64) {
        let keys: Vec<Key> = self.pending.keys().filter(|(s, _)| *s == server).copied().collect();
        for key in keys {
            while let Some(Unanswered::Text(body)) = self.answered(key, |sent| matches!(sent, Unanswered::Text(_))) {
                self.refused_texts.entry(key).or_default().push_back(body);
            }
        }
    }

    /// The server's channel settings changed: drop the slow mode waits it gave, which may no
    /// longer apply. Any new one comes with the next refusal. Flood waits stay.
    pub fn channels_changed(&mut self, server: u64) {
        self.server.retain(|(s, _), (_, reason)| *s != server || *reason == TextLimit::Flood);
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

impl State {
    /// The wait before you can post in the selected text channel, if any.
    pub fn slow_mode_wait(&self, now: i64) -> Option<Wait> {
        let server = self.current()?;
        let channel = server.channel(server.text_channel?)?;
        let key = (server.bookmark.id, channel.id);
        self.slow_mode.wait(key, channel.slow_mode_secs, server.can_in(channel.id, Permissions::BYPASS_SLOW_MODE), now)
    }

    /// Notes a message you just sent in the selected channel.
    pub fn slow_mode_sent(&mut self, body: &str) {
        let Some((server, Some(channel))) = self.current().map(|s| (s.bookmark.id, s.text_channel)) else { return };
        self.slow_mode.sent((server, channel), body.to_owned(), now_ms());
    }

    /// Keeps the countdowns in step with what the server says. Runs before the event is applied.
    pub fn slow_mode_event(&mut self, index: usize, event: &ServerEvent) {
        let server = self.servers[index].bookmark.id;
        let now = now_ms();
        let msg = match event {
            ServerEvent::Message(msg) => msg,
            ServerEvent::Connected { .. } | ServerEvent::Disconnected { .. } => {
                return self.slow_mode.reconnected(server);
            }
            _ => return,
        };
        match msg {
            // One a moderator just approved was answered when it was held.
            ServerMsg::Text(m) if self.servers[index].automod.was_held(m.id) => {}
            // Held or not, it's the answer to what was sent.
            ServerMsg::Text(m) | ServerMsg::MessageHeld(HeldMessage { message: m, .. })
                if m.author_uid == self.me.uid =>
            {
                let job = self.attach.job_of(server, m);
                self.slow_mode.echoed((server, m.channel), job, now);
            }
            ServerMsg::History { channel, messages } => {
                if let Some(mine) = messages.iter().rev().find(|m| m.author_uid == self.me.uid) {
                    self.slow_mode.posted_at((server, *channel), mine.sent_at);
                }
            }
            ServerMsg::TextTooSoon { channel, retry_after_ms, reason } => {
                let key = (server, *channel);
                match self.slow_mode.refused(key, *retry_after_ms, *reason, now) {
                    Some(Unanswered::Text(body)) => {
                        self.slow_mode.refused_texts.entry(key).or_default().push_back(body);
                    }
                    Some(Unanswered::Files(job)) => {
                        let secs = retry_after_ms.div_ceil(1000);
                        self.fail_job(job, format!("It's too soon to post here again. Try in {secs} s."));
                    }
                    None => {}
                }
                self.restore_refused();
            }
            ServerMsg::ChannelsUpdated(_) => self.slow_mode.channels_changed(server),
            _ => {}
        }
    }

    /// Puts a refused message back in the composer, never over something you're typing. Runs
    /// when a refusal arrives, when you switch channels, and after you send.
    pub fn restore_refused(&mut self) {
        if !self.draft.text.trim().is_empty() {
            return;
        }
        let Some(s) = self.current().filter(|s| s.status == Status::Online) else { return };
        let Some(key) = s.text_channel.map(|c| (s.bookmark.id, c)) else { return };
        let Some(queue) = self.slow_mode.refused_texts.get_mut(&key) else { return };
        let body = queue.pop_front();
        if queue.is_empty() {
            self.slow_mode.refused_texts.remove(&key);
        }
        if let (Some(body), Some(s)) = (body, self.current()) {
            self.draft = s.links().field(&body);
        }
    }

    /// Forgets the refused messages waiting to go back in the message boxes of `channels`.
    pub(crate) fn forget_refused(&mut self, channels: &[Key]) {
        self.slow_mode.refused_texts.retain(|key, _| !channels.contains(key));
    }

    /// The channel dialog's slow mode menu.
    pub fn slow_mode_menu(&mut self, tx: &mut Tx) {
        let current = self.channel_dialog.slow_mode_secs;
        let mut menu = PopupMenu::new();
        for secs in PRESETS {
            let label = fireside_proto::slow_mode::label(secs);
            menu = menu.item(PopupItem::new(format!("{secs}"), label).checked(secs == current));
        }
        // A value between presets (set by another client) stays listed, so it's clear what's set.
        if !PRESETS.contains(&current) {
            let label = fireside_proto::slow_mode::label(current);
            menu = menu.separator().item(PopupItem::new(format!("{current}"), label).checked(true));
        }
        tx.popup_menu(menu, DIALOG_MENU.to_owned(), |s: &mut State, pick, _| {
            if let Some(secs) = pick.and_then(|p| p.parse::<u32>().ok()) {
                s.channel_dialog.slow_mode_secs = fireside_proto::slow_mode::clamp(secs);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use rune::TextEdit;

    use super::*;

    const K: Key = (1, 7);
    const T: i64 = 1_700_000_000_000;

    #[test]
    fn files_and_texts_are_told_apart_however_they_are_answered() {
        let mut c = Cooldowns::default();
        // Queued in this order here, but the text reached the server first.
        c.sent_files(K, 7, T);
        c.sent(K, "hi".into(), T);
        c.echoed(K, None, T + 10);
        assert_eq!(c.refused(K, 900, TextLimit::Flood, T + 11), Some(Unanswered::Files(7)));
        c.sent(K, "two".into(), T + 20);
        c.sent_files(K, 8, T + 20);
        c.echoed(K, Some(8), T + 21);
        assert_eq!(c.refused(K, 900, TextLimit::Flood, T + 22), Some(Unanswered::Text("two".into())));
        c.sent_files(K, 9, T + 30);
        c.forget_job(9);
        assert_eq!(c.refused(K, 900, TextLimit::Flood, T + 31), None);
    }

    #[test]
    fn counts_down_from_the_last_post() {
        let mut c = Cooldowns::default();
        assert_eq!(c.wait(K, 10, false, T), None);
        c.sent(K, "hi".into(), T);
        assert_eq!(c.wait(K, 10, false, T + 2_000), Some(Wait { remaining_ms: 8_000, reason: TextLimit::SlowMode }));
        assert_eq!(c.wait(K, 10, false, T + 10_000), None);
        // Other channels and servers are separate.
        assert_eq!(c.wait((1, 8), 10, false, T + 1), None);
        assert_eq!(c.wait((2, 7), 10, false, T + 1), None);
    }

    #[test]
    fn follows_the_channel_setting_and_exempts_admins() {
        let mut c = Cooldowns::default();
        c.sent(K, "hi".into(), T);
        // An admin changing the interval changes the countdown at once.
        assert_eq!(c.wait(K, 30, false, T + 1_000).unwrap().remaining_ms, 29_000);
        assert_eq!(c.wait(K, 0, false, T + 1_000), None);
        assert_eq!(c.wait(K, 30, true, T + 1_000), None);
    }

    #[test]
    fn the_echo_restarts_the_countdown() {
        // Sent at T, the server recorded it a bit later, and its echo arrives at T + 80.
        let mut c = Cooldowns::default();
        c.sent(K, "hi".into(), T);
        c.echoed(K, None, T + 80);
        assert_eq!(c.wait(K, 10, false, T + 10_000).unwrap().remaining_ms, 80);
        // Nothing left to put back once it's echoed.
        assert_eq!(c.refused(K, 1, TextLimit::SlowMode, T), None);
    }

    #[test]
    fn a_refused_send_does_not_count_as_a_post() {
        // A one second flood refusal in a slow channel mustn't start the whole slow mode wait.
        let mut c = Cooldowns::default();
        c.sent(K, "hi".into(), T);
        assert_eq!(c.refused(K, 1_000, TextLimit::Flood, T + 50), Some(Unanswered::Text("hi".into())));
        assert_eq!(c.wait(K, 21_600, false, T + 1_100), None);
    }

    #[test]
    fn answers_match_sends_in_order() {
        // Admins (or a channel without slow mode) can have several in flight.
        let mut c = Cooldowns::default();
        c.sent(K, "one".into(), T);
        c.sent(K, "two".into(), T + 1);
        c.echoed(K, None, T + 50);
        assert_eq!(c.refused(K, 900, TextLimit::Flood, T + 51), Some(Unanswered::Text("two".into())));
        // Sends that a dropped connection never answered are forgotten.
        c.sent(K, "three".into(), T + 100);
        c.reconnected(1);
        assert_eq!(c.refused(K, 900, TextLimit::Flood, T + 200), None);
    }

    #[test]
    fn a_longer_server_wait_wins() {
        let mut c = Cooldowns::default();
        c.sent(K, "hi".into(), T);
        // We thought 10s; the server says 25s (e.g. we posted from somewhere else).
        assert_eq!(c.refused(K, 25_000, TextLimit::SlowMode, T), Some(Unanswered::Text("hi".into())));
        assert_eq!(c.wait(K, 10, false, T + 12_000).unwrap().remaining_ms, 13_000);
        // A shorter one doesn't cut short the wait from a post the server accepted.
        let mut c = Cooldowns::default();
        c.sent(K, "hi".into(), T);
        c.echoed(K, None, T);
        c.sent(K, "again".into(), T + 1);
        c.refused(K, 1_000, TextLimit::SlowMode, T + 1);
        assert_eq!(c.wait(K, 10, false, T + 2_000).unwrap().remaining_ms, 8_000);
    }

    use crate::state::Server;
    use fireside_core::store::Bookmark;
    use fireside_proto::Channel;

    /// Online on server 1 in text channel 7 (slow mode 6h), as someone who isn't an admin.
    fn online_state() -> State {
        let bookmark = Bookmark { id: 1, name: "test".into(), address: String::new(), fingerprint: None };
        let mut s = crate::test_support::state();
        s.servers.push(crate::state::Server::new(bookmark));
        s.select(0);
        let server = &mut s.servers[0];
        server.status = Status::Online;
        server.text_channel = Some(7);
        server.channels.push(Channel { slow_mode_secs: 21_600, ..crate::test_support::channel(7, "general") });
        s
    }

    #[test]
    fn a_message_the_server_would_refuse_is_kept_and_not_counted() {
        let mut s = online_state();
        let long = "x".repeat(fireside_proto::MAX_TEXT_LEN + 1);
        s.draft = TextEdit::new(&long);
        s.send_draft();
        assert_eq!(s.draft.text, long);
        assert!(s.servers[0].notice.is_some());
        assert_eq!(s.slow_mode_wait(now_ms()), None);
        // One that fits is sent and starts the countdown.
        s.draft = TextEdit::new("hi");
        s.send_draft();
        assert_eq!(s.draft.text, "");
        assert!(s.slow_mode_wait(now_ms()).is_some());
    }

    #[test]
    fn a_countdown_isnt_for_the_next_identity() {
        let mut s = online_state();
        s.slow_mode.echoed(K, None, now_ms());
        s.slow_mode.refused(K, 60_000, TextLimit::Flood, now_ms());
        assert!(s.slow_mode_wait(now_ms()).is_some());
        let channels = s.servers[0].channels.clone();
        s.apply(fireside_core::Event::IdentitySwitched);
        // Back in, as someone else.
        s.servers[0].channels = channels;
        assert_eq!(s.servers[0].text_channel, Some(7));
        assert_eq!(s.slow_mode_wait(now_ms()), None);
    }

    #[test]
    fn a_schedule_the_server_would_refuse_keeps_the_draft() {
        use fireside_proto::ScheduledText;
        use fireside_proto::scheduled::MAX_SCHEDULED;
        let mut s = online_state();
        let soon = now_ms() / 1000 + 3600;
        // A time that has passed (say, while the "who did you mean?" picker was open).
        s.draft = TextEdit::new("hi");
        s.submit_draft(Some(soon - 7200));
        assert_eq!(s.draft.text, "hi");
        assert!(s.servers[0].notice.take().is_some());
        // Already at the limit.
        s.servers[0].scheduled = (0..MAX_SCHEDULED as i64)
            .map(|id| ScheduledText {
                id,
                channel: 7,
                body: "later".into(),
                pings: Vec::new(),
                role_pings: Vec::new(),
                send_at: soon,
                failed: None,
            })
            .collect();
        s.submit_draft(Some(soon));
        assert_eq!(s.draft.text, "hi");
        assert!(s.servers[0].notice.take().is_some());
        // With room, it goes.
        s.servers[0].scheduled.pop();
        s.submit_draft(Some(soon));
        assert_eq!(s.draft.text, "");
    }

    #[test]
    fn refused_texts_come_back_without_overwriting_anything() {
        let mut s = online_state();
        let refuse = |s: &mut State| {
            let msg = ServerMsg::TextTooSoon { channel: 7, retry_after_ms: 900, reason: TextLimit::Flood };
            s.slow_mode_event(0, &ServerEvent::Message(msg));
        };
        // Two sends in flight; you start typing before the refusals arrive.
        s.draft = TextEdit::new("one");
        s.send_draft();
        s.slow_mode.sent((1, 7), "two".into(), now_ms());
        s.draft = TextEdit::new("three");
        refuse(&mut s);
        refuse(&mut s);
        assert_eq!(s.draft.text, "three");
        // Each comes back, in order, once the composer is free.
        s.draft = TextEdit::new("");
        s.restore_refused();
        assert_eq!(s.draft.text, "one");
        s.draft = TextEdit::new("");
        s.restore_refused();
        assert_eq!(s.draft.text, "two");
        // Only in their own channel.
        s.slow_mode.sent((1, 7), "four".into(), now_ms());
        refuse(&mut s);
        s.draft = TextEdit::new("");
        s.servers[0].text_channel = Some(8);
        s.restore_refused();
        assert_eq!(s.draft.text, "");
        s.select_text_channel(7);
        assert_eq!(s.draft.text, "four");
        // Or on another server: it waits until you come back.
        s.servers.push(Server::new(Bookmark {
            id: 2,
            name: "other".into(),
            address: String::new(),
            fingerprint: None,
        }));
        s.slow_mode.sent((1, 7), "five".into(), now_ms());
        s.draft = TextEdit::new("");
        s.select(1);
        refuse(&mut s);
        assert_eq!(s.draft.text, "");
        s.select(0);
        assert_eq!(s.draft.text, "five");
    }

    #[test]
    fn flood_waits_apply_to_admins_too() {
        let mut c = Cooldowns::default();
        c.refused(K, 1_000, TextLimit::Flood, T);
        assert_eq!(c.wait(K, 0, true, T + 400), Some(Wait { remaining_ms: 600, reason: TextLimit::Flood }));
        // Channel changes only drop slow mode waits.
        c.refused((1, 8), 30_000, TextLimit::SlowMode, T);
        c.channels_changed(1);
        assert_eq!(c.wait(K, 0, true, T + 400).unwrap().remaining_ms, 600);
        assert_eq!(c.wait((1, 8), 0, false, T + 400), None);
    }

    #[test]
    fn history_restores_the_countdown_after_reconnecting() {
        let mut c = Cooldowns::default();
        // Posted at the server's second T/1000: count from the end of that second.
        c.posted_at(K, T / 1000);
        assert_eq!(c.wait(K, 10, false, T + 5_000).unwrap().remaining_ms, 5_999);
        // Older history never rolls back a newer post.
        c.sent(K, "hi".into(), T + 9_000);
        c.posted_at(K, T / 1000);
        assert_eq!(c.wait(K, 10, false, T + 9_000).unwrap().remaining_ms, 10_000);
    }
}
