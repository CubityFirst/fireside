//! Managing identities from the Identity page: switching, importing, exporting, creating and
//! deleting. The core owns the identity files; exports read them straight from disk, since the
//! UI never holds a secret key otherwise.

use std::time::Duration;

use fireside_core::store::{self, Paths};
use fireside_core::{Command, Event, Identity, IdentitySummary, Uid};
use rune::{FileDialogOptions, PopupItem, PopupMenu, TextEdit, Tx};

use crate::state::State;

/// How long a copied export key stays on the clipboard.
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
}

impl Identities {
    /// Forgets half-finished actions when you come back to the page.
    pub fn reset_page(&mut self) {
        self.import = None;
        self.import_error = None;
        self.confirm_delete = None;
        self.notice = None;
    }

    pub fn saved(&self, uid: &str) -> Option<&IdentitySummary> {
        self.saved.iter().find(|i| i.uid == uid)
    }
}

impl State {
    pub fn apply_identities(&mut self, event: Event) {
        match event {
            Event::SavedIdentities(saved) => {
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
            Event::IdentitySwitched => {
                // The core already sent the new identity; everything tied to the old one goes.
                self.improve = None;
                self.uid_copied = false;
                self.nick_input = TextEdit::new(&self.me.nickname);
                self.profile_form = crate::profile::ProfileForm::new(&self.me.profile);
                self.identities.reset_page();
                // The core sends the new identity's conversations next.
                self.dms = Default::default();
                self.identities.notice =
                    Some(format!("You're now {}. Reconnecting to your servers…", self.me.nickname));
                self.connect_all();
            }
            _ => {}
        }
    }

    pub fn switch_identity(&mut self, uid: &str) {
        self.identities.confirm_delete = None;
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
        let name = self.identities.saved(uid).map(|i| i.nickname.clone());
        self.identities.confirm_delete = None;
        self.identities.notice = name.map(|n| format!("Deleted {n}."));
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
        tx.open_file(options, |s: &mut State, result, _| {
            let path = match result {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(e) => {
                    tracing::error!("file dialog failed: {e}");
                    s.error = Some("Couldn't open the file picker. Try again, or restart Fireside.".into());
                    return;
                }
            };
            let read = std::fs::metadata(&path).and_then(|m| {
                if m.len() > MAX_IMPORT_BYTES { Ok(None) } else { std::fs::read_to_string(&path).map(Some) }
            });
            let outcome = match read {
                Ok(Some(text)) => s.import_identity_text(&text),
                Ok(None) => Err("That file is too big to be a Fireside identity.".to_owned()),
                Err(e) => Err(format!("Couldn't read {}: {e}", path.display())),
            };
            s.identities.notice = None;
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
        if uid == self.me.uid {
            self.identities.import = None;
            self.identities.notice = Some(format!("Raised the identity you're using to level {level}."));
        }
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

    /// Copies the export string, which the clipboard forgets again after a couple of minutes.
    pub fn copy_identity_export(&mut self, uid: &str, tx: &mut Tx) {
        match self.read_identity(uid) {
            Ok(identity) => {
                let _ = tx.copy_secret(identity.export_string(), CLEAR_COPIED_KEY);
                self.identities.notice = Some(format!(
                    "Copied the export key for {}. Fireside clears it from the clipboard in two minutes.",
                    identity.nickname
                ));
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
        tx.save_file(options, move |s: &mut State, result, _| {
            let path = match result {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(e) => {
                    tracing::error!("file dialog failed: {e}");
                    s.error = Some("Couldn't open the file picker. Try again, or restart Fireside.".into());
                    return;
                }
            };
            // Read again: the level may have gone up while the dialog was open.
            let written = s
                .read_identity(&uid)
                .and_then(|id| std::fs::write(&path, id.to_file_string()).map_err(|e| e.to_string()).map(|()| id));
            match written {
                Ok(id) => {
                    s.identities.notice = Some(format!("Saved {} to {}.", id.nickname, path.display()));
                }
                Err(why) => s.error = Some(format!("Couldn't save the identity: {why}")),
            }
        });
    }

    fn read_identity(&self, uid: &str) -> Result<Identity, String> {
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
