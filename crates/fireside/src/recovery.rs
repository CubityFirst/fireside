//! Having the same identity on another device: a sealed copy of it (see
//! [`fireside_core::backup`]) that the servers you're signed in to keep, and the recovery code that
//! opens it. Servers never see the code, and Fireside only shows it when it's made. Drawing lives
//! in `ui/recovery.rs`.

use fireside_core::backup::{Backup, BackupError, CodeError, RecoveryCode};
use fireside_core::{Command, Identity, Uid, store};
use fireside_proto::profile::clean_profile;
use fireside_proto::sign_in::{Code, Found};
use fireside_proto::{ClientMsg, clean_nickname};
use rune::{TextEdit, Tx};

use crate::identities::CLEAR_COPIED_KEY;
use crate::state::{Server, State, unix_now};
use crate::ui::date;

#[derive(Default)]
pub struct Recovery {
    /// The newest sealed copy of the identity in use that this device knows of, or the word that
    /// it was removed.
    known: Option<Backup>,
    pub dialog: Option<Dialog>,
}

pub enum Dialog {
    /// A new code, to write down. It only counts once you say you have.
    Save { code: RecoveryCode, copied: bool },
    /// You have the code, but no server has what it opens yet. Closes when one does.
    Sending { refused: Option<String> },
    /// The account you signed in with has these identities on `server`.
    Found {
        server: u64,
        /// The sign-in, which goes to whoever you choose to be.
        code: String,
        found: Vec<Found>,
        /// Whether the code may be typed. In the browser, only once you've said that you trust
        /// whoever runs the site: the page is theirs to change.
        trusted: bool,
        typed: Box<TextEdit>,
        error: Option<String>,
    },
    /// Opened: whether to take the profile `server` says you have, which others will show too.
    Profile { server: u64, code: String, identity: Box<Identity>, from: Box<Found> },
}

/// The sealed copy `server` has of the identity in use, if it's one that `uid` made.
fn kept_by(server: &Server, uid: &str) -> Option<Backup> {
    let bytes = server.sign_in.offer.as_ref()?.backup.as_ref()?;
    Backup::from_bytes(bytes).ok().filter(|b| b.uid().to_string() == uid)
}

impl Recovery {
    /// The sealed copy that goes with your recovery code, if you have one.
    pub fn backup(&self) -> Option<&Backup> {
        self.known.as_ref().filter(|b| !b.is_removal())
    }

    /// Whether `server` has the newest sealed copy.
    pub fn is_on(&self, server: &Server) -> bool {
        let theirs = server.sign_in.offer.as_ref().and_then(|o| o.backup.as_deref());
        self.known.as_ref().is_some_and(|ours| theirs == Some(ours.as_bytes()))
    }
}

impl State {
    /// Reads what there is for the identity in use, in place of whoever's was there.
    pub fn load_recovery(&mut self) {
        self.recovery = Recovery::default();
        let Some((paths, uid)) = self.identities.paths.as_ref().zip(Uid::parse(&self.me.uid)) else { return };
        match store::load_backup(paths, uid) {
            Ok(backup) => self.recovery.known = backup,
            // Any server it's on has it too.
            Err(e) => tracing::warn!("couldn't read the sealed copy of this identity: {e:#}"),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Making a code

    /// Shows a new recovery code, for the identity in use.
    pub fn make_recovery_code(&mut self) {
        match RecoveryCode::generate() {
            Ok(code) => self.recovery.dialog = Some(Dialog::Save { code, copied: false }),
            Err(e) => self.error = Some(format!("Couldn't make a recovery code: {e}")),
        }
    }

    /// After signing in: the identity may only be on this device. Not if you did away with your
    /// code.
    pub fn suggest_recovery_code(&mut self) {
        // Without it on disk (as in scenes) there's nothing to seal.
        if self.recovery.known.is_none() && self.recovery.dialog.is_none() && self.identities.paths.is_some() {
            self.make_recovery_code();
        }
    }

    pub fn copy_recovery_code(&mut self, tx: &mut Tx) {
        if let Some(Dialog::Save { code, copied }) = &mut self.recovery.dialog {
            let _ = tx.copy_secret(code.text().to_string(), CLEAR_COPIED_KEY);
            *copied = true;
        }
    }

    /// You have the code: from here on it's the one that counts.
    pub fn keep_recovery_code(&mut self) {
        let Some(Dialog::Save { code, .. }) = self.recovery.dialog.take() else { return };
        // Only now, so that it's newer than any other device's that came in meanwhile.
        let when = Backup::time_after(self.recovery.known.as_ref(), unix_now());
        let made = self.read_identity(&self.me.uid).and_then(|identity| {
            Backup::seal(&identity, &code, when).map_err(|e| format!("Couldn't make a recovery code: {e}"))
        });
        match made {
            Ok(backup) => {
                self.recovery.dialog = Some(Dialog::Sending { refused: None });
                self.adopt_backup(backup);
            }
            Err(why) => self.error = Some(why),
        }
    }

    /// Has every server you're signed in to drop its sealed copy, and your other devices theirs.
    pub fn remove_recovery_code(&mut self) {
        let when = Backup::time_after(self.recovery.known.as_ref(), unix_now());
        match self.read_identity(&self.me.uid) {
            Ok(identity) => self.adopt_backup(Backup::removed(&identity, when)),
            Err(why) => self.error = Some(why),
        }
    }

    /// Takes `backup` as the newest, here and on every server you're signed in to.
    fn adopt_backup(&mut self, backup: Backup) {
        if let Some(paths) = &self.identities.paths
            && let Err(e) = store::save_backup(paths, &backup)
        {
            // The servers have it, and this device hears of it again from them.
            tracing::error!("couldn't save the sealed copy of this identity: {e:#}");
        }
        self.recovery.known = Some(backup);
        for i in 0..self.servers.len() {
            self.servers[i].sign_in.backup_refused = None;
            self.send_backup(i);
        }
    }

    /// `server` said what it has: the newer of that and what's here goes everywhere.
    pub fn sync_backup(&mut self, index: usize) {
        match kept_by(&self.servers[index], &self.me.uid) {
            Some(theirs) if self.recovery.known.as_ref().is_none_or(|ours| theirs.is_newer_than(ours)) => {
                // Whoever wrote the last code down has to know that it's no good any more.
                if let Some(ours) = self.recovery.backup() {
                    let (had, when) = (date(ours.made_at()), date(theirs.made_at()));
                    let what = if theirs.is_removal() { "removed" } else { "replaced" };
                    self.error = Some(format!(
                        "Your recovery code from {had} was {what} on another of your devices on {when}, and no longer \
                         works. If that wasn't you, someone else has your identity."
                    ));
                }
                self.adopt_backup(theirs);
            }
            _ => self.send_backup(index),
        }
        if matches!(self.recovery.dialog, Some(Dialog::Sending { .. })) && self.recovery.is_on(&self.servers[index]) {
            self.recovery.dialog = None;
        }
    }

    /// Gives a server you're signed in to the sealed copy, if it has none or an older one.
    fn send_backup(&mut self, index: usize) {
        let s = &self.servers[index];
        let Some(ours) = &self.recovery.known else { return };
        if s.sign_in.account().is_none() || s.sign_in.backup_refused.is_some() {
            return;
        }
        let theirs = kept_by(s, &self.me.uid);
        // One that never had it doesn't need to hear that it's gone.
        if theirs.as_ref().map_or(ours.is_removal(), |theirs| !ours.is_newer_than(theirs)) {
            return;
        }
        let msg = ClientMsg::StoreBackup { backup: ours.as_bytes().to_vec() };
        self.command(Command::Send { server: s.bookmark.id, msg });
    }

    /// `server` won't take the sealed copy. It isn't asked again until you reconnect.
    pub fn backup_refused(&mut self, index: usize, why: &str) {
        self.servers[index].sign_in.backup_refused = Some(why.to_owned());
        if let Some(Dialog::Sending { refused }) = &mut self.recovery.dialog {
            *refused = Some(why.to_owned());
        }
    }

    // -----------------------------------------------------------------------------------------
    // Coming back

    /// Your account has been on `server` as somebody else. `code` is good for either of you.
    pub fn ask_who_to_be(&mut self, server: u64, code: String, mut found: Vec<Found>) {
        // It's shown where the recovery code is typed: only what could be somebody's.
        for f in &mut found {
            f.nickname = clean_nickname(&f.nickname).unwrap_or_default();
            f.profile = clean_profile(&f.profile).unwrap_or_default();
        }
        let typed = Box::new(TextEdit::new(""));
        let trusted = cfg!(not(target_arch = "wasm32"));
        self.recovery.dialog = Some(Dialog::Found { server, code, found, trusted, typed, error: None });
    }

    /// You trust whoever runs the site with your identity.
    pub fn trust_site(&mut self) {
        if let Some(Dialog::Found { trusted, .. }) = &mut self.recovery.dialog {
            *trusted = true;
        }
    }

    /// Signs the identity in use in after all.
    pub fn stay_as_new(&mut self) {
        let Some(Dialog::Found { server, code, .. }) = self.recovery.dialog.take() else { return };
        if let Some(index) = self.servers.iter().position(|s| s.bookmark.id == server) {
            self.hand_in(index, Code { code, as_new: true }, true);
        }
    }

    /// Opens what was found with the recovery code that was typed.
    pub fn restore_identity(&mut self) {
        let Some(Dialog::Found { server, code, found, trusted: true, typed, error }) = &mut self.recovery.dialog else {
            return;
        };
        let (identity, from) = match open(found, &typed.text) {
            Ok(opened) => opened,
            Err(why) => {
                *error = Some(why);
                return;
            }
        };
        let plain = from.avatar.is_none() && from.profile == Default::default();
        let renamed = clean_nickname(&from.nickname).is_some_and(|n| n != identity.nickname);
        let (server, code) = (*server, code.clone());
        let (identity, from) = (Box::new(identity), Box::new(from.clone()));
        self.recovery.dialog = Some(Dialog::Profile { server, code, identity, from });
        if plain && !renamed {
            self.finish_restoring(false);
        }
    }

    /// Carries on as who was found, with the profile `server` has for them or an empty one.
    pub fn finish_restoring(&mut self, with_profile: bool) {
        let Some(Dialog::Profile { server, code, mut identity, from }) = self.recovery.dialog.take() else { return };
        let from = if with_profile { *from } else { plain(from.counter) };
        if let Some(nickname) = clean_nickname(&from.nickname) {
            identity.nickname = nickname;
        }
        // Only if it's better than the sealed one.
        identity.adopt_counter(from.counter);
        let (avatar, profile) = (from.avatar, from.profile);
        self.command(Command::RestoreIdentity { text: identity.to_file_string(), avatar, profile });
        // Closes every connection, and drops sign-ins that were for the old identity: this one
        // comes after, and goes with the connection the new one makes.
        self.switch_identity(&identity.uid().to_string());
        self.command(Command::UseSignInCode { server, code: Code { code, as_new: false } });
    }

    pub fn close_recovery(&mut self) {
        self.recovery.dialog = None;
    }
}

/// Nothing but the proof of work, which can't be a lie.
fn plain(counter: u64) -> Found {
    Found { backup: Vec::new(), nickname: String::new(), counter, avatar: None, profile: Default::default() }
}

/// The identity that a typed recovery code is for, or what's wrong with it.
fn open<'a>(found: &'a [Found], typed: &str) -> Result<(Identity, &'a Found), String> {
    let code = RecoveryCode::parse(typed).map_err(|e| match e {
        CodeError::NotACode => "That isn't a whole recovery code. It's 28 letters and numbers.".to_owned(),
        CodeError::Typo => "There's a mistake in that code. Check it against the one you saved.".to_owned(),
    })?;
    let mut newer = false;
    for f in found {
        match Backup::from_bytes(&f.backup).and_then(|b| b.open(&code)) {
            Ok(identity) => return Ok((identity, f)),
            Err(e) => newer |= e == BackupError::Newer,
        }
    }
    Err(if newer {
        "This needs a newer Fireside. Update this one first.".to_owned()
    } else {
        "That code doesn't open it. This server may have an older or a newer copy, so try any other code you've \
         saved for this identity."
            .to_owned()
    })
}

// -------------------------------------------------------------------------------------------------
// Headless scenes

fn demo_backup() -> Backup {
    let identity = Identity::generate("Ember Hollis").expect("randomness");
    let code = RecoveryCode::generate().expect("randomness");
    Backup::seal(&identity, &code, 1_796_000_000).expect("randomness")
}

/// The demo server has the newest sealed copy.
pub fn demo_made(s: &mut State) {
    let backup = demo_backup();
    if let Some(offer) = &mut s.servers[0].sign_in.offer {
        offer.backup = Some(backup.as_bytes().to_vec());
    }
    s.recovery.known = Some(backup);
}

pub fn demo_save(s: &mut State) {
    let code = RecoveryCode::parse("60RK-4CSM-6MV3-EE1S-C5H6-6S35-CR75").expect("a code");
    s.recovery.dialog = Some(Dialog::Save { code, copied: false });
}

fn demo_theirs() -> Found {
    let link = fireside_proto::ProfileLink { label: "My garden".into(), url: "https://ember.example".into() };
    let bio = "Birds, bread and very old computers.".to_owned();
    let profile = fireside_proto::UserProfile { bio, banner: None, links: vec![link] };
    let backup = demo_backup().as_bytes().to_vec();
    Found { backup, nickname: "Ember Hollis".into(), counter: 0, avatar: None, profile }
}

pub fn demo_found(s: &mut State, typed: &str) {
    s.ask_who_to_be(1, "code".into(), vec![demo_theirs()]);
    if let Some(Dialog::Found { typed: edit, .. }) = &mut s.recovery.dialog {
        **edit = TextEdit::new(typed);
    }
}

/// As in the browser, before the code can be typed.
pub fn demo_trust(s: &mut State) {
    demo_found(s, "");
    if let Some(Dialog::Found { trusted, .. }) = &mut s.recovery.dialog {
        *trusted = false;
    }
}

pub fn demo_profile(s: &mut State) {
    let identity = Box::new(Identity::generate("Ember").expect("randomness"));
    let from = Box::new(demo_theirs());
    s.recovery.dialog = Some(Dialog::Profile { server: 1, code: "code".into(), identity, from });
}

#[cfg(test)]
mod tests;
