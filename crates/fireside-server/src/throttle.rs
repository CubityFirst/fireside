//! Pacing for the requests a client could otherwise repeat as fast as it can write them, each
//! one a database read and an answer up to half a megabyte.
//!
//! Every connection has an allowance for each kind of request, sized to what the app really
//! sends, so only a flood runs out. A request past its allowance isn't refused: it waits for its
//! turn, as the IRC gateway holds back a flooding client's lines, so nothing a client asked for
//! goes missing.

use std::time::{Duration, Instant};

use fireside_proto::emoji::MAX_EMOJI;
use fireside_proto::scheduled::MAX_SCHEDULED;
use fireside_proto::sound::MAX_SOUNDS;
use fireside_proto::{ClientMsg, MAX_MEMBERS_LISTED};

/// A kind of request that's paced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Costly {
    /// A page of a channel's messages, or its pins.
    History,
    /// An avatar, icon or emoji image, or a soundboard clip.
    Image,
    /// What the server remembers about one identity.
    User,
    /// The whole member list, a page of the bans or the timeouts, or AutoMod's words.
    Members,
    /// A change to your scheduled messages, answered with the whole list.
    Scheduled,
    /// A search through every message.
    Search,
    /// Starting to send a file, or a piece of one you're fetching.
    File,
    /// What you've read, marking more as read, a page of your mentions, or what's held for a
    /// moderator.
    Reads,
    /// Signing in or out, or a sealed copy of your identity.
    SignIn,
    /// A page of the audit log.
    AuditLog,
}

const KINDS: usize = 10;

impl Costly {
    const ALL: [Self; KINDS] = [
        Self::History,
        Self::Image,
        Self::User,
        Self::Members,
        Self::Scheduled,
        Self::Search,
        Self::File,
        Self::Reads,
        Self::SignIn,
        Self::AuditLog,
    ];

    /// The kind of `msg`, if it's paced.
    pub fn of(msg: &ClientMsg) -> Option<Self> {
        Some(match msg {
            ClientMsg::FetchHistory { .. }
            | ClientMsg::FetchHistoryBefore { .. }
            | ClientMsg::FetchHistoryAround { .. }
            | ClientMsg::FetchPins { .. } => Self::History,
            ClientMsg::FetchImage { .. } | ClientMsg::FetchSound { .. } => Self::Image,
            ClientMsg::FetchUser { .. } => Self::User,
            ClientMsg::FetchMembers
            | ClientMsg::FetchBans { .. }
            | ClientMsg::FetchTimeouts { .. }
            | ClientMsg::FetchAutomodWords => Self::Members,
            ClientMsg::ScheduleText { .. } | ClientMsg::CancelScheduled { .. } => Self::Scheduled,
            ClientMsg::SearchMessages { .. } => Self::Search,
            ClientMsg::StartUpload { .. } | ClientMsg::FetchAttachment { .. } => Self::File,
            ClientMsg::FetchReadState
            | ClientMsg::MarkRead { .. }
            | ClientMsg::FetchMentions { .. }
            | ClientMsg::FetchHeld
            | ClientMsg::ReviewHeld { .. } => Self::Reads,
            ClientMsg::StartSignIn
            | ClientMsg::FinishSignIn(_)
            | ClientMsg::SignOut
            | ClientMsg::StoreBackup { .. } => Self::SignIn,
            ClientMsg::FetchAuditLog { .. } => Self::AuditLog,
            _ => return None,
        })
    }

    /// How many may come at once, and how many more each second after that.
    pub(crate) const fn allowance(self) -> (f64, f64) {
        match self {
            // The app asks for a channel's newest page when it's first opened, and for older
            // ones one at a time as each arrives: scrolling up, or following a reply to a
            // message far back, which is the longest run it makes (50 pages is 2,500 messages).
            // It asks for a channel's pins each time their panel is opened.
            Self::History => (50.0, 5.0),
            // The app asks for every picture and sound clip it lacks at once: the icon, the
            // emoji, the soundboard and everyone online when it connects, and every listed
            // member when the member list opens. After that it has them cached, so only new
            // ones trickle in.
            Self::Image => ((MAX_MEMBERS_LISTED + MAX_EMOJI + MAX_SOUNDS + 1) as f64, 20.0),
            // One for each profile card opened on someone who's offline.
            Self::User => (20.0, 2.0),
            // One each time the member list or the ban list is opened (only a very long ban list
            // has more pages).
            Self::Members => (5.0, 0.5),
            // Cancelling every scheduled message one after another fits.
            Self::Scheduled => ((MAX_SCHEDULED + 5) as f64, 1.0),
            // One each time someone presses Enter, changes a filter or asks for more results.
            Self::Search => (10.0, 1.0),
            // Pieces are asked for a few at a time as they arrive, so this is only a cap on the
            // speed of a download: the first 16 MB as fast as they go, then 16 MB a second.
            Self::File => (256.0, 256.0),
            // The app asks once when it connects and when its channels or roles change, marks
            // what's read as channels are opened and every couple of seconds while messages come
            // in, and pages through mentions one press at a time. Likewise for held messages, which
            // are decided about one press at a time.
            Self::Reads => (60.0, 5.0),
            // A press at a time, each but the last with a trip through the browser in between.
            Self::SignIn => (10.0, 0.5),
            // One each time the log is opened or its filter changes, and one for each page as
            // someone scrolls back through it: 1,500 entries, then 100 a second.
            Self::AuditLog => (30.0, 2.0),
        }
    }
}

/// A token bucket for what's refused once it runs out, unlike a [`Costly`] request, which waits.
pub struct Bucket {
    tokens: f64,
    last: Instant,
    burst: f64,
    per_sec: f64,
}

impl Bucket {
    pub fn full(burst: f64, per_sec: f64, now: Instant) -> Self {
        Self { tokens: burst, last: now, burst, per_sec }
    }

    fn level(&self, now: Instant) -> f64 {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        (self.tokens + elapsed * self.per_sec).min(self.burst)
    }

    pub fn is_full(&self, now: Instant) -> bool {
        self.level(now) >= self.burst
    }

    /// Takes a token, or says how many seconds until one is there.
    pub fn take(&mut self, now: Instant) -> Result<(), f64> {
        self.tokens = self.level(now);
        self.last = now;
        if self.tokens < 1.0 {
            return Err((1.0 - self.tokens) / self.per_sec);
        }
        self.tokens -= 1.0;
        Ok(())
    }
}

/// One connection's allowances, a token bucket for each [`Costly`] kind.
pub struct Throttle {
    /// What's left of each kind's allowance. Below zero is requests still waiting their turn.
    tokens: [f64; KINDS],
    last: [Instant; KINDS],
}

impl Throttle {
    pub fn new(now: Instant) -> Self {
        Self { tokens: Costly::ALL.map(|kind| kind.allowance().0), last: [now; KINDS] }
    }

    /// Counts a request of `kind` at `now` and returns how long it has to wait for its turn:
    /// not at all within the allowance.
    pub fn take(&mut self, kind: Costly, now: Instant) -> Duration {
        let (burst, per_sec) = kind.allowance();
        let (tokens, last) = (&mut self.tokens[kind as usize], &mut self.last[kind as usize]);
        let elapsed = now.saturating_duration_since(*last).as_secs_f64();
        *last = now;
        *tokens = (*tokens + elapsed * per_sec).min(burst) - 1.0;
        if *tokens >= 0.0 { Duration::ZERO } else { Duration::from_secs_f64(-*tokens / per_sec) }
    }
}

#[cfg(test)]
mod tests {
    use fireside_proto::AttachmentId;

    use super::*;

    #[test]
    fn every_kind_has_its_own_slot() {
        for (i, kind) in Costly::ALL.into_iter().enumerate() {
            assert_eq!(kind as usize, i);
        }
    }

    #[test]
    fn the_requests_with_big_answers_are_paced() {
        let paced = [
            (ClientMsg::FetchHistory { channel: 1 }, Costly::History),
            (ClientMsg::FetchHistoryBefore { channel: 1, before: 9 }, Costly::History),
            (ClientMsg::FetchPins { channel: 1 }, Costly::History),
            (ClientMsg::FetchHistoryAround { channel: 1, message: 9 }, Costly::History),
            (ClientMsg::SearchMessages { id: 1, query: Default::default(), before: None }, Costly::Search),
            (ClientMsg::FetchImage { hash: [0; 32] }, Costly::Image),
            (ClientMsg::FetchSound { hash: [0; 32] }, Costly::Image),
            (ClientMsg::FetchUser { uid: "ash".into() }, Costly::User),
            (ClientMsg::FetchMembers, Costly::Members),
            (ClientMsg::CancelScheduled { id: 1 }, Costly::Scheduled),
            (ClientMsg::FetchAttachment { id: AttachmentId([0; 16]), offset: 0 }, Costly::File),
            (ClientMsg::StartSignIn, Costly::SignIn),
            (ClientMsg::StoreBackup { backup: Vec::new() }, Costly::SignIn),
            (ClientMsg::FetchAuditLog { before: None, filter: Default::default() }, Costly::AuditLog),
        ];
        for (msg, kind) in paced {
            assert_eq!(Costly::of(&msg), Some(kind), "{msg:?}");
        }
        // Everything else has its own limits, or answers with next to nothing.
        assert_eq!(Costly::of(&ClientMsg::LeaveVoice), None);
        assert_eq!(Costly::of(&ClientMsg::Typing { channel: 1 }), None);
    }

    #[test]
    fn a_flood_waits_its_turn() {
        for kind in Costly::ALL {
            let (burst, per_sec) = kind.allowance();
            let start = Instant::now();
            let mut throttle = Throttle::new(start);
            // What the app sends at once goes straight through.
            for n in 0..burst as usize {
                assert_eq!(throttle.take(kind, start), Duration::ZERO, "{kind:?} #{n}");
            }
            // Past that, each request waits one turn longer than the one before it.
            for n in 1..=10 {
                let wait = throttle.take(kind, start).as_secs_f64();
                assert!((wait - n as f64 / per_sec).abs() < 1e-6, "{kind:?}: #{n} waits {wait}s");
            }
        }
    }

    #[test]
    fn the_allowance_comes_back_at_its_rate() {
        let (burst, per_sec) = Costly::User.allowance();
        let start = Instant::now();
        let mut throttle = Throttle::new(start);
        for _ in 0..burst as usize {
            throttle.take(Costly::User, start);
        }
        // Served as each one's turn comes, a flood gets exactly the sustained rate.
        let mut now = start;
        for _ in 0..10 {
            let wait = throttle.take(Costly::User, now);
            assert!((wait.as_secs_f64() - 1.0 / per_sec).abs() < 1e-6, "{wait:?}");
            now += wait;
        }
        assert!((now.duration_since(start).as_secs_f64() - 10.0 / per_sec).abs() < 1e-6);

        // Left alone for long enough it's all back, and no more than that.
        let later = now + Duration::from_secs(3600);
        for _ in 0..burst as usize {
            assert_eq!(throttle.take(Costly::User, later), Duration::ZERO);
        }
        assert!(throttle.take(Costly::User, later) > Duration::ZERO);
    }

    #[test]
    fn one_kind_running_out_doesnt_hold_up_another() {
        let start = Instant::now();
        let mut throttle = Throttle::new(start);
        for _ in 0..100 {
            throttle.take(Costly::Members, start);
        }
        assert!(throttle.take(Costly::Members, start) > Duration::from_secs(60));
        assert_eq!(throttle.take(Costly::History, start), Duration::ZERO);
        assert_eq!(throttle.take(Costly::Image, start), Duration::ZERO);
    }
}
