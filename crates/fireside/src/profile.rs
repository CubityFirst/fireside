//! Profile cards and the profile details form: state and actions. Drawing lives in
//! `ui/profile_card.rs` and `ui/profile_edit.rs`.

use fireside_core::store::LocalUser;
use fireside_core::{Command, ServerEvent};
use fireside_proto::profile::{self, LinkError, MAX_LINKS};
use fireside_proto::{AdminAction, ClientMsg, KnownUser, ProfileLink, ServerMsg, SessionId, UserProfile};
use rune::{Side, TextEdit};

use crate::state::{Page, State, UserTab};

/// Banner colours offered in Settings → Profile. Any RGB value works on the wire.
pub const BANNER_SWATCHES: [[u8; 3]; 8] = [
    [0xE0, 0x7A, 0x3B], // ember
    [0xD9, 0x4F, 0x5C], // rose
    [0xC2, 0x5B, 0xC9], // orchid
    [0x6E, 0x6A, 0xE0], // iris
    [0x3B, 0x8E, 0xD9], // sky
    [0x2F, 0xA8, 0x8F], // teal
    [0x5E, 0xA8, 0x3B], // moss
    [0xC9, 0xA2, 0x27], // amber
];

/// A moderation action on the card that waits for a second press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    Kick,
    Ban,
}

/// Someone who isn't connected, known from a chat message they wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineAuthor {
    pub uid: String,
    /// The name on the message, shown until the server answers.
    pub nickname: String,
}

/// What a server said about an identity asked for with `FetchUser`.
#[derive(Debug, Clone, PartialEq)]
pub enum Lookup {
    Pending,
    Found(KnownUser),
    /// The server has never seen them.
    Unknown,
}

/// The open profile card: whose it is and what it's anchored to.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileCard {
    /// Bookmark id of the server the person is on.
    pub server: u64,
    /// The session that was clicked. `None` is you, shown from your identity when you're not
    /// connected.
    pub session: Option<SessionId>,
    /// Whose card it is, from `session`. The card shows that person's entry in the member list
    /// and stays open while any of their devices is connected.
    pub uid: Option<String>,
    /// Key of the element that was clicked.
    pub anchor: String,
    /// Which side of it the card opens on.
    pub side: Side,
    pub confirm: Option<Confirm>,
    /// The UID was just copied.
    pub copied: bool,
    /// Set for someone who isn't connected: the card shows what the server remembers about
    /// them, and `session` is unused.
    pub offline: Option<OfflineAuthor>,
}

/// Settings → Profile: bio, links and banner being edited.
pub struct ProfileForm {
    pub bio: TextEdit,
    /// (label, URL) pairs, at most [`MAX_LINKS`].
    pub links: Vec<(TextEdit, TextEdit)>,
    pub banner: Option<[u8; 3]>,
    /// What `on_edit` gets for a link row that no longer exists.
    scratch: TextEdit,
}

impl ProfileForm {
    pub fn new(profile: &UserProfile) -> Self {
        Self {
            bio: TextEdit::new(&profile.bio),
            links: profile.links.iter().map(|l| (TextEdit::new(&l.label), TextEdit::new(&l.url))).collect(),
            banner: profile.banner,
            scratch: TextEdit::new(""),
        }
    }

    pub fn label_mut(&mut self, i: usize) -> &mut TextEdit {
        match self.links.get_mut(i) {
            Some((label, _)) => label,
            None => &mut self.scratch,
        }
    }

    pub fn url_mut(&mut self, i: usize) -> &mut TextEdit {
        match self.links.get_mut(i) {
            Some((_, url)) => url,
            None => &mut self.scratch,
        }
    }

    /// Whether link row `i` is fine, blank (skipped on save), or wrong. `Ok(Some(host))` when
    /// it's fine.
    pub fn link_status(&self, i: usize) -> Result<Option<String>, LinkError> {
        let Some((label, url)) = self.links.get(i) else { return Ok(None) };
        if url.text.trim().is_empty() {
            return if label.text.trim().is_empty() { Ok(None) } else { Err(LinkError::Scheme) };
        }
        profile::clean_link(&label.text, &url.text).map(|l| l.host())
    }

    /// The profile as typed, with blank link rows dropped, or the first problem. Links are
    /// numbered as the rows on the page.
    pub fn draft(&self) -> Result<UserProfile, String> {
        let sentence = |e: &dyn std::fmt::Display| {
            let mut msg = e.to_string();
            if let Some(first) = msg.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            msg + "."
        };
        let mut links: Vec<ProfileLink> = Vec::new();
        for i in 0..self.links.len() {
            match self.link_status(i) {
                Ok(None) => {}
                Ok(Some(_)) => {
                    let (label, url) = &self.links[i];
                    links.push(ProfileLink { label: label.text.clone(), url: url.text.clone() });
                }
                Err(e) => return Err(format!("Link {}: {e}.", i + 1)),
            }
        }
        let raw = UserProfile { bio: self.bio.text.clone(), banner: self.banner, links };
        profile::clean_profile(&raw).map_err(|e| sentence(&e))
    }

    /// True when the form differs from `saved`.
    pub fn changed(&self, saved: &UserProfile) -> bool {
        self.draft().map_or(true, |d| d != *saved)
    }
}

impl Default for ProfileForm {
    fn default() -> Self {
        Self::new(&UserProfile::default())
    }
}

impl State {
    // -----------------------------------------------------------------------------------------
    // Profile card

    /// Opens the card for `session` on the selected server (`None` for yourself), anchored to
    /// the element keyed `anchor`. Clicking the same thing again closes it (if it's still showing;
    /// a card whose user has left is replaced).
    pub fn open_profile_card(&mut self, session: Option<SessionId>, anchor: String, side: Side) {
        let Some(current) = self.current() else { return };
        let server = current.bookmark.id;
        let uid = session.and_then(|session| current.user(session)).map(|u| u.uid.clone());
        if self.card_is_live() && self.profile_card.as_ref().is_some_and(|c| c.anchor == anchor && c.server == server) {
            self.profile_card = None;
            return;
        }
        self.profile_card =
            Some(ProfileCard { server, session, uid, anchor, side, confirm: None, copied: false, offline: None });
    }

    /// Opens the card for someone who isn't connected (the author of an old message), and asks
    /// the server what it remembers about them.
    pub fn open_offline_card(&mut self, uid: String, nickname: String, anchor: String, side: Side) {
        self.open_profile_card(None, anchor, side);
        let Some(card) = &mut self.profile_card else { return };
        let server = card.server;
        card.offline = Some(OfflineAuthor { uid: uid.clone(), nickname });
        // Keep an earlier answer on screen while the fresh one is on its way.
        self.known_users.entry((server, uid.clone())).or_insert(Lookup::Pending);
        self.command(Command::Send { server, msg: ClientMsg::FetchUser { uid } });
    }

    /// Records answers to `FetchUser`. Called for every server event.
    pub fn note_known_user(&mut self, server: u64, event: &ServerEvent) {
        match event {
            ServerEvent::Message(ServerMsg::KnownUser(user)) => {
                self.known_users.insert((server, user.uid.clone()), Lookup::Found(user.clone()));
            }
            ServerEvent::Message(ServerMsg::UserUnknown { uid }) => {
                // Not the ones that only mark the end of a role save (see `RoleSave`).
                if let Some(lookup) = self.known_users.get_mut(&(server, uid.clone())) {
                    *lookup = Lookup::Unknown;
                }
            }
            _ => {}
        }
    }

    /// Your own card, from the panel at the bottom left.
    pub fn open_my_card(&mut self, anchor: String) {
        let session = self.current().and_then(|s| s.session);
        self.open_profile_card(session, anchor, Side::Top);
    }

    pub fn close_profile_card(&mut self) {
        self.profile_card = None;
    }

    /// Edit profile, from your own card.
    pub fn edit_profile_from_card(&mut self) {
        self.profile_card = None;
        self.open_user_settings(UserTab::Profile);
    }

    pub fn card_copied_uid(&mut self) {
        if let Some(card) = &mut self.profile_card {
            card.copied = true;
        }
    }

    /// Kick and ban ask once more before acting.
    pub fn card_moderate(&mut self, session: SessionId, action: Confirm) {
        let Some(card) = &mut self.profile_card else { return };
        if card.confirm != Some(action) {
            card.confirm = Some(action);
            return;
        }
        self.profile_card = None;
        let reason = String::new();
        self.admin(match action {
            Confirm::Kick => AdminAction::Kick { session, reason },
            Confirm::Ban => AdminAction::Ban { session, reason },
        });
    }

    pub fn toggle_local_mute(&mut self, uid: &str) {
        let mut local = self.local_user(uid);
        local.muted = !local.muted;
        self.set_local_user(uid, local);
    }

    /// Playback volume for one person while dragging; saved when the drag ends.
    pub fn drag_local_volume(&mut self, uid: &str, volume: f32, done: bool) {
        let volume = ((volume * 20.0).round() / 20.0).clamp(0.0, 2.0);
        let mut local = self.local_user(uid);
        if local.volume != volume {
            local.volume = volume;
            if local == LocalUser::default() {
                self.settings.local_users.remove(uid);
            } else {
                self.settings.local_users.insert(uid.to_owned(), local);
            }
            self.command(Command::SetLocalUser { uid: uid.to_owned(), muted: local.muted, volume });
        }
        if done {
            self.save_settings();
        }
    }

    /// Whether the card can show: you're on its server's page and its person is still there.
    pub fn card_is_live(&self) -> bool {
        let Some(card) = &self.profile_card else { return false };
        let Some(server) = self.current().filter(|s| s.bookmark.id == card.server) else { return false };
        let present = card.offline.is_some() || card.uid.as_ref().is_none_or(|uid| server.person(uid).is_some());
        self.page == Page::Server && present
    }

    // -----------------------------------------------------------------------------------------
    // Profile details form

    pub fn add_profile_link(&mut self) {
        if self.profile_form.links.len() < MAX_LINKS {
            self.profile_form.links.push((TextEdit::new(""), TextEdit::new("")));
        }
    }

    pub fn remove_profile_link(&mut self, i: usize) {
        if i < self.profile_form.links.len() {
            self.profile_form.links.remove(i);
        }
    }

    pub fn set_profile_banner(&mut self, banner: Option<[u8; 3]>) {
        self.profile_form.banner = banner;
    }

    pub fn save_profile_details(&mut self) {
        match self.profile_form.draft() {
            Ok(details) => {
                self.command(Command::SetProfileDetails(details.clone()));
                // Show it right away; the core confirms with an Identity event.
                self.profile_form = ProfileForm::new(&details);
                self.me.profile = details;
            }
            Err(why) => self.error = Some(why),
        }
    }

    pub fn reset_profile_details(&mut self) {
        self.profile_form = ProfileForm::new(&self.me.profile);
    }
}

/// `q3Xv9LmT…wHs1`: enough of a UID to tell people apart at a glance.
pub fn short_uid(uid: &str) -> String {
    let chars: Vec<char> = uid.chars().collect();
    if chars.len() <= 14 {
        return uid.to_owned();
    }
    let head: String = chars[..8].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// "3 days ago" for something `secs` seconds in the past.
pub fn ago(secs: i64) -> String {
    let (n, unit) = match secs.max(0) {
        s if s < 60 => return "just now".into(),
        s if s < 3600 => (s / 60, "minute"),
        s if s < 86_400 => (s / 3600, "hour"),
        s if s < 365 * 86_400 => (s / 86_400, "day"),
        s => (s / (365 * 86_400), "year"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fireside_core::IdentitySummary;
    use fireside_core::store::{Bookmark, Settings};
    use fireside_proto::{UserInfo, VoiceState};

    #[test]
    fn author_who_left_opens_their_offline_card() {
        let me = IdentitySummary {
            uid: "me".into(),
            nickname: "me".into(),
            security_level: 8,
            avatar: None,
            profile: Default::default(),
        };
        let bookmark = Bookmark { id: 1, name: "test".into(), address: String::new(), fingerprint: None };
        let mut s = State::new(me, vec![bookmark], Settings::default(), None, None, None);
        s.select(0);
        s.servers[0].users.push(UserInfo {
            session: 7,
            uid: "rook".into(),
            nickname: "Rook".into(),
            avatar: None,
            roles: Vec::new(),
            first_seen: 0,
            voice_channel: None,
            voice: VoiceState::default(),
            security_level: 9,
            profile: UserProfile::default(),
            public_key: [0; 32],
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        });
        s.open_profile_card(Some(7), "msg-1/author".into(), Side::Right);
        assert!(s.card_is_live());
        // They disconnect; the card disappears. Clicking their name again opens the offline card
        // rather than toggling the invisible one off.
        s.servers[0].users.clear();
        assert!(!s.card_is_live());
        s.open_offline_card("rook".into(), "Rook".into(), "msg-1/author".into(), Side::Right);
        assert!(s.card_is_live());
        assert_eq!(s.profile_card.as_ref().and_then(|c| c.offline.as_ref()).map(|a| a.uid.as_str()), Some("rook"));
    }

    #[test]
    fn ago_reads_naturally() {
        assert_eq!(ago(-5), "just now");
        assert_eq!(ago(59), "just now");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(7200), "2 hours ago");
        assert_eq!(ago(3 * 86_400 + 100), "3 days ago");
        assert_eq!(ago(800 * 86_400), "2 years ago");
    }

    #[test]
    fn short_uids_keep_both_ends() {
        assert_eq!(short_uid("q3Xv9LmT2kPa7RfZ0bNc4eYwHs1"), "q3Xv9LmT…wHs1");
        assert_eq!(short_uid("short"), "short");
    }

    #[test]
    fn form_drops_blank_rows_and_reports_bad_ones() {
        let mut form = ProfileForm::new(&UserProfile { bio: "  hi  ".into(), ..Default::default() });
        form.links.push((TextEdit::new(""), TextEdit::new("")));
        form.links.push((TextEdit::new("Site"), TextEdit::new("https://Example.com/me")));
        let draft = form.draft().unwrap();
        assert_eq!(draft.bio, "hi");
        assert_eq!(draft.links.len(), 1);
        assert_eq!(form.link_status(0), Ok(None));
        assert_eq!(form.link_status(1), Ok(Some("example.com".into())));

        form.links.push((TextEdit::new("Bad"), TextEdit::new("javascript:alert(1)")));
        assert_eq!(form.link_status(2), Err(LinkError::Scheme));
        assert!(form.draft().unwrap_err().starts_with("Link 3:"));
        form.links.push((TextEdit::new("No URL"), TextEdit::new("")));
        assert_eq!(form.link_status(3), Err(LinkError::Scheme));
    }
}
