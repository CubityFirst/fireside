//! First run in a browser. The app names a new identity after the system's account, but a browser
//! has none to lend, so everyone would start as "Wanderer". Instead the page asks what to call you,
//! and only connects once you've answered, so servers never see the placeholder.

use fireside_core::Command;
use fireside_core::store::DEFAULT_NICKNAME;
use rune::TextEdit;

use crate::state::{State, UserTab};

/// The name field, focused when the page opens.
pub const INPUT: &str = "welcome/name";

pub struct Welcome {
    pub name: TextEdit,
    pub error: Option<String>,
}

impl State {
    /// Whether to ask at startup: in a browser, while you still have the placeholder name and
    /// haven't been asked before (so someone who picks "Wanderer" isn't asked every visit).
    pub fn wants_welcome(&self) -> bool {
        cfg!(target_arch = "wasm32") && !self.settings.asked_nickname && self.me.nickname == DEFAULT_NICKNAME
    }

    pub fn open_welcome(&mut self) {
        self.welcome = Some(Welcome { name: TextEdit::new(""), error: None });
    }

    pub fn submit_welcome(&mut self) {
        let Some(welcome) = &mut self.welcome else { return };
        let Some(nick) = fireside_proto::clean_nickname(welcome.name.text.trim()) else {
            welcome.error = Some("Pick a name of 1 to 32 characters.".into());
            return;
        };
        if nick != self.me.nickname {
            // Sent before the connections below, so the first hello already carries it.
            self.command(Command::SetNickname(nick.clone()));
            self.nick_input = TextEdit::new(&nick);
            self.me.nickname = nick;
        }
        self.finish_welcome();
    }

    /// "I already have an identity": goes on to the Identity settings to import it.
    pub fn welcome_import(&mut self) {
        self.finish_welcome();
        self.open_user_settings(UserTab::Identity);
    }

    fn finish_welcome(&mut self) {
        self.welcome = None;
        self.settings.asked_nickname = true;
        self.save_settings();
        self.connect_all();
    }
}
