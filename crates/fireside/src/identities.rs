//! Managing identities from the Identity page: switching, importing, exporting, creating and
//! deleting. The core owns the identity files; exports read them straight from disk, since the
//! UI never holds a secret key otherwise.

#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

use fireside_core::store::{self, Paths};
use fireside_core::{Command, Event, Identity, IdentitySummary, Uid};
use rune::{FileDialogOptions, PopupItem, PopupMenu, TextEdit, Tx};

use crate::recovery::Dialog;
use crate::state::{Page, Server, State};

/// How long a copied export key or recovery code stays on the clipboard.
#[cfg(not(target_arch = "wasm32"))]
const CLEAR_COPIED_KEY: Duration = Duration::from_secs(120);
/// Identity files are a few hundred bytes; anything much bigger is the wrong file.
const MAX_IMPORT_BYTES: u64 = 64 * 1024;

#[derive(Default)]
pub struct Identities {
    /// The config directory. `None` in headless scenes, where nothing is on disk.
    pub paths: Option<Paths>,
    /// Identities you could switch to, from the core.
    pub saved: Vec<IdentitySummary>,
    /// The paste box, while it's open.
    pub import: Option<TextEdit>,
    /// Why the last import didn't work.
    pub import_error: Option<String>,
    /// Saved identity whose Delete was pressed: it asks before deleting.
    pub confirm_delete: Option<String>,
    /// What just happened, shown under the list.
    pub notice: Option<String>,
    /// The nickname of the identity whose export key was copied last, and how that went.
    pub copied: Option<(String, CopiedSecret)>,
}

/// A secret that was copied, and what came of it.
pub struct CopiedSecret {
    #[cfg(not(target_arch = "wasm32"))]
    copy: rune::SecretCopy,
    #[cfg(target_arch = "wasm32")]
    copy: std::rc::Rc<std::cell::OnceCell<Result<(), String>>>,
    /// `Ok` while it's on the clipboard, or what went wrong. `None` before either is known, and
    /// once it's gone from there. See [`State::settle_copies`].
    pub outcome: Option<Result<(), String>>,
}

impl CopiedSecret {
    /// Copies `secret`, which the clipboard forgets again after a couple of minutes.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(secret: String, tx: &mut Tx) -> Self {
        Self { copy: tx.copy_secret(secret, CLEAR_COPIED_KEY), outcome: None }
    }

    /// Copies `secret` like any other text: browsers have no other way, and it stays there.
    #[cfg(target_arch = "wasm32")]
    pub fn new(secret: String, tx: &mut Tx) -> Self {
        let copy = std::rc::Rc::new(std::cell::OnceCell::new());
        let result = copy.clone();
        tx.copy_then(secret, move |_: &mut State, copied, _| {
            let _ = result.set(copied.map_err(|e| e.to_string()));
        });
        Self { copy, outcome: None }
    }

    /// Looks at how it's going now, and says whether that's news.
    fn settle(&mut self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        let now = match self.copy.state() {
            rune::SecretState::Holding => Some(Ok(())),
            rune::SecretState::Failed(why) => Some(Err(why)),
            _ => None,
        };
        #[cfg(target_arch = "wasm32")]
        let now = self.copy.get().cloned();
        let now = now.map(|copied| {
            copied.map_err(|why| format!("Something went wrong with the clipboard: {}.", why.trim_end_matches('.')))
        });
        let news = now != self.outcome;
        self.outcome = now;
        news
    }
}

impl Identities {
    /// Forgets half-finished actions when you come back to the page.
    pub fn reset_page(&mut self) {
        self.import = None;
        self.import_error = None;
        self.confirm_delete = None;
        self.notice = None;
        self.copied = None;
    }

    pub fn saved(&self, uid: &str) -> Option<&IdentitySummary> {
        self.saved.iter().find(|i| i.uid == uid)
    }
}

impl State {
    pub fn apply_identities(&mut self, event: Event) {
        match event {
            Event::SavedIdentities(saved) => {
                self.starting = false;
                let ids = &mut self.identities;
                if ids.confirm_delete.as_ref().is_some_and(|uid| !saved.iter().any(|i| &i.uid == uid)) {
                    ids.confirm_delete = None;
                }
                ids.saved = saved;
            }
            Event::IdentityAdded(added) => {
                let ids = &mut self.identities;
                ids.import = None;
                ids.import_error = None;
                ids.notice = Some(format!(
                    "Saved {} (level {}). Press Use to switch to it.",
                    added.nickname, added.security_level
                ));
            }
            Event::IdentityRaised(level) => {
                let ids = &mut self.identities;
                ids.import = None;
                ids.import_error = None;
                ids.notice = Some(format!("Raised the identity you're using to level {level}."));
            }
            Event::IdentityDeleted(uid) => {
                let name = self.identities.saved(&uid).map(|i| i.nickname.clone());
                self.identities.notice = name.map(|n| format!("Deleted {n}."));
            }
            Event::IdentitySwitched => {
                // The core already sent the new identity; everything tied to the old one goes.
                self.improve = None;
                self.stop_mic_test();
                self.uid_copied = false;
                self.nick_input = TextEdit::new(&self.me.nickname);
                self.profile_form = crate::profile::ProfileForm::new(&self.me.profile);
                self.identities.reset_page();
                // The core sends the new identity's conversations next.
                self.dms = Default::default();
                self.search.close_dms();
                self.close_search();
                self.close_pins();
                self.who = None;
                self.reset_files();
                self.stop_editing();
                self.slow_mode.identity_switched();
                self.reset_voice_drafts();
                self.reset_voice_messages();
                self.close_mentions();
                self.reset_integrations();
                // What the old identity saw on each server, and how far it had read, isn't for the
                // new one, which may never get in. Only what's about this device stays, and which
                // channel was open, to come back to it if the new one can see it too.
                for server in &mut self.servers {
                    let fresh = Server::new(server.bookmark.clone());
                    let old = std::mem::replace(server, fresh);
                    // Its channels aren't known until the new one is in.
                    server.open_voice = old.text_channel.filter(|id| old.is_voice(*id));
                    server.pending_key = old.pending_key;
                    server.collapsed = old.collapsed;
                    server.offline_collapsed = old.offline_collapsed;
                    server.text_channel = old.text_channel;
                    server.last_text = old.last_text;
                }
                // Nor are the settings it was changing there, or who it was about to time out, kick or ban.
                self.server_form = None;
                self.close_channel_dialog();
                self.moderation = None;
                self.moderation_reason = TextEdit::new("");
                self.moderation_length = Default::default();
                if matches!(self.page, Page::ServerSettings(_)) {
                    self.close_settings();
                }
                self.sync_taskbar();
                self.identities.notice =
                    Some(format!("You're now {}. Reconnecting to your servers…", self.me.nickname));
                self.connect_all();
            }
            _ => {}
        }
    }

    pub fn switch_identity(&mut self, uid: &str) {
        self.identities.confirm_delete = None;
        // The core closes the old identity's connections, after what's sent on them by now.
        self.flush_reads();
        self.command(Command::SwitchIdentity { uid: uid.to_owned() });
    }

    pub fn create_identity(&mut self) {
        self.identities.notice = None;
        self.command(Command::CreateIdentity { nickname: self.me.nickname.clone() });
    }

    pub fn ask_delete_identity(&mut self, uid: &str) {
        self.identities.confirm_delete = Some(uid.to_owned());
    }

    pub fn cancel_delete_identity(&mut self) {
        self.identities.confirm_delete = None;
    }

    pub fn delete_identity(&mut self, uid: &str) {
        self.identities.confirm_delete = None;
        self.identities.notice = None;
        self.command(Command::DeleteIdentity { uid: uid.to_owned() });
    }

    // -----------------------------------------------------------------------------------------
    // Import

    pub fn open_identity_import(&mut self) {
        self.identities.import = Some(TextEdit::new(""));
        self.identities.import_error = None;
        self.identities.notice = None;
    }

    pub fn cancel_identity_import(&mut self) {
        self.identities.import = None;
        self.identities.import_error = None;
    }

    pub fn submit_identity_import(&mut self) {
        let Some(edit) = &self.identities.import else { return };
        let text = edit.text.clone();
        if let Err(why) = self.import_identity_text(&text) {
            self.identities.import_error = Some(why);
        }
    }

    pub fn import_identity_file(&mut self, tx: &mut Tx) {
        let mut options = FileDialogOptions::new().filter("Fireside identity", &["toml", "txt"]);
        options.title = "Import an identity".to_owned();
        options.add_to_recent = false;
        self.pick_file(tx, options, |s, picked| {
            // The import may leave one of its own.
            s.identities.notice = None;
            let outcome = match picked {
                Ok(picked) if picked.bytes.len() as u64 > MAX_IMPORT_BYTES => {
                    Err("That file is too big to be a Fireside identity.".to_owned())
                }
                Ok(picked) => match String::from_utf8(picked.bytes) {
                    Ok(text) => s.import_identity_text(&text),
                    Err(_) => Err("That file isn't a Fireside identity.".to_owned()),
                },
                Err(why) => Err(why),
            };
            s.identities.import_error = outcome.err();
        });
    }

    /// Checks an identity file or export string and hands it to the core to save.
    fn import_identity_text(&mut self, text: &str) -> Result<(), String> {
        let identity = Identity::parse(text, &self.me.nickname).map_err(|_| {
            "That isn't a Fireside identity. Paste the whole export key (it starts with \
             fireside-identity:v1:), or import the file you saved."
                .to_owned()
        })?;
        let uid = identity.uid().to_string();
        let level = identity.security_level();
        if uid == self.me.uid && level <= self.me.security_level {
            return Err("That's the identity you're using right now.".into());
        }
        if self.identities.saved(&uid).is_some_and(|i| level <= i.security_level) {
            return Err("That identity is already saved on this device.".into());
        }
        // A copy at a higher level just raises the one you have.
        self.command(Command::ImportIdentity { text: text.to_owned(), nickname: self.me.nickname.clone() });
        self.identities.import_error = None;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Export

    /// The Export menu on a saved identity.
    pub fn identity_export_menu(&mut self, uid: String, anchor: String, tx: &mut Tx) {
        let menu = PopupMenu::new()
            .item(PopupItem::new("copy", "Copy export key"))
            .item(PopupItem::new("file", "Save to file…"));
        tx.popup_menu(menu, anchor, move |s: &mut State, pick, tx| match pick {
            Some("copy") => s.copy_identity_export(&uid, tx),
            Some("file") => s.save_identity_file(&uid, tx),
            _ => {}
        });
    }

    /// Every frame: whether copying a secret went another way than was last shown.
    pub fn settle_copies(&mut self) -> bool {
        let key = self.identities.copied.as_mut().is_some_and(|(_, copied)| copied.settle());
        let code = match &mut self.recovery.dialog {
            Some(Dialog::Save { copied: Some(copied), .. }) => copied.settle(),
            _ => false,
        };
        key || code
    }

    /// Copies the export string.
    pub fn copy_identity_export(&mut self, uid: &str, tx: &mut Tx) {
        match self.read_identity(uid) {
            Ok(identity) => {
                let copied = CopiedSecret::new(identity.export_string(), tx);
                self.identities.copied = Some((identity.nickname.clone(), copied));
                self.identities.notice = None;
            }
            Err(why) => self.error = Some(why),
        }
    }

    pub fn save_identity_file(&mut self, uid: &str, tx: &mut Tx) {
        let nickname = match self.read_identity(uid) {
            Ok(identity) => identity.nickname,
            Err(why) => {
                self.error = Some(why);
                return;
            }
        };
        let mut options = FileDialogOptions::new().filter("Fireside identity", &["toml"]);
        options.title = format!("Save {nickname}'s identity");
        options.file_name = Some(format!("{}.fireside-identity.toml", file_stem(&nickname)));
        options.add_to_recent = false;
        let uid = uid.to_owned();
        // Read again when saving: the level may have gone up while the dialog was open.
        let contents = move |s: &mut State| s.read_identity(&uid).map(|id| id.to_file_string().into_bytes());
        self.save_file(tx, options, contents, move |s, saved| match saved {
            Ok(place) => s.identities.notice = Some(format!("Saved {nickname} to {place}.")),
            Err(why) => s.error = Some(format!("Couldn't save the identity: {why}")),
        });
    }

    pub fn read_identity(&self, uid: &str) -> Result<Identity, String> {
        let Some(paths) = &self.identities.paths else {
            return Err("Exporting isn't available here.".into());
        };
        let uid = Uid::parse(uid).ok_or("That isn't a UID.")?;
        store::find_identity(paths, uid).map_err(|e| format!("Couldn't read the identity: {e:#}"))
    }
}

/// A nickname made safe for a file name.
fn file_stem(nickname: &str) -> String {
    let stem: String =
        nickname.chars().map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | ' ') { c } else { '_' }).collect();
    let stem = stem.trim();
    if stem.is_empty() { "identity".to_owned() } else { stem.to_owned() }
}

#[cfg(test)]
mod tests {
    use rune::{Env, FileHandle, Runtime};

    use super::*;

    #[test]
    fn importing_a_higher_level_of_your_identity_from_a_file_says_so() {
        let identity = loop {
            let identity = Identity::generate("ember").unwrap();
            if identity.security_level() > 0 {
                break identity;
            }
        };
        let mut s = crate::offline_state();
        s.me = IdentitySummary { security_level: 0, ..IdentitySummary::of(&identity, None) };
        s.identities.notice = Some("Something from before".into());
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.update(|s, tx| s.import_identity_file(tx));
        rt.frame(0.0);
        let file = FileHandle::from_bytes("ember.toml", identity.to_file_string().into_bytes());
        rt.resolve_file_dialog_handles(Some(vec![file])).unwrap();
        rt.frame(0.0);
        assert_eq!(rt.state.identities.import_error, None);
        assert_eq!(rt.state.identities.notice, None, "the core hasn't saved it yet");
        let level = identity.security_level();
        rt.state.apply(Event::IdentityRaised(level));
        assert_eq!(rt.state.identities.notice, Some(format!("Raised the identity you're using to level {level}.")));
    }

    #[test]
    fn a_copied_export_key_is_only_said_to_be_when_it_is() {
        let identity = Identity::generate("ember").unwrap();
        let paths = Paths { dir: std::env::temp_dir().join(format!("fireside-copy-{}", identity.uid())) };
        store::save_identity(&identity, &paths.identity()).unwrap();
        let mut s = crate::offline_state();
        crate::identity_settings(&mut s);
        s.identities.paths = Some(paths.clone());
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 2000.0), Env::new(true, 1.0));
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        let uid = identity.uid().to_string();
        let mut copy = |fails: Option<&str>| {
            clipboard.fail_writes(fails);
            rt.update(|s, tx| s.copy_identity_export(&uid, tx));
            rt.update(|s, _| assert!(s.settle_copies()));
            rt.frame(0.0);
            let shown = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("identities/copied"));
            shown.and_then(|e| e.text).unwrap_or_default()
        };
        assert_eq!(copy(Some("it's busy")), "Something went wrong with the clipboard: it's busy.");
        assert!(copy(None).starts_with("Copied the export key for ember."));
        assert_eq!(clipboard.text().unwrap().as_str(), identity.export_string());
        let _ = std::fs::remove_dir_all(&paths.dir);
    }

    #[test]
    fn deleting_an_identity_is_only_said_once_its_gone() {
        let mut s = crate::offline_state();
        let other = IdentitySummary::of(&Identity::generate("ember").unwrap(), None);
        s.apply(Event::SavedIdentities(vec![other.clone()]));
        s.delete_identity(&other.uid);
        assert_eq!(s.identities.notice, None);
        s.apply(Event::IdentityDeleted(other.uid));
        assert_eq!(s.identities.notice.as_deref(), Some("Deleted ember."));
    }

    #[test]
    fn an_edit_doesnt_outlast_the_identity_that_wrote_the_message() {
        let mut s = crate::offline_state();
        crate::members(&mut s);
        s.edit.target = Some((1, 1, 1));
        s.edit.field = TextEdit::new("unsaved");
        s.apply(Event::IdentitySwitched);
        assert_eq!(s.edit.target, None);
        assert_eq!(s.edit.field.text, "");
    }
}
