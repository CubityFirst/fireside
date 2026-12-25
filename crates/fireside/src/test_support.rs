//! What tests all over the app start from.

use std::path::PathBuf;

use fireside_core::IdentitySummary;
use fireside_core::store::Settings;
use fireside_proto::{Channel, ChannelId, ChannelKind, Permissions, Role, RoleId, SessionId, UserInfo};
use rune::{Key, KeyEvent, Mods, Runtime};

use crate::state::State;

pub fn summary(uid: &str) -> IdentitySummary {
    IdentitySummary {
        uid: uid.into(),
        nickname: uid.into(),
        security_level: 8,
        avatar: None,
        profile: Default::default(),
    }
}

/// You, with the UID `me`, on no servers.
pub fn state() -> State {
    State::new(summary("me"), Vec::new(), Settings::default(), None, None, None)
}

pub fn user(session: SessionId, uid: &str) -> UserInfo {
    UserInfo {
        session,
        uid: uid.into(),
        nickname: uid.into(),
        avatar: None,
        roles: Vec::new(),
        first_seen: 0,
        voice_channel: None,
        voice: Default::default(),
        security_level: 8,
        profile: Default::default(),
        public_key: [0; 32],
        presence: Default::default(),
        idle: false,
        entry_sound: None,
    }
}

/// A text channel, placed by its id.
pub fn channel(id: ChannelId, name: &str) -> Channel {
    Channel {
        id,
        name: name.into(),
        kind: ChannelKind::Text,
        position: id as i32,
        voice: Default::default(),
        topic: String::new(),
        category: None,
        slow_mode_secs: 0,
        overwrites: Vec::new(),
    }
}

pub fn role(id: RoleId, permissions: Permissions) -> Role {
    Role {
        id,
        name: format!("r{id}"),
        color: None,
        permissions,
        position: 0,
        hoist: false,
        mentionable: false,
        icon: None,
        color_end: None,
    }
}

pub fn click(rt: &mut Runtime<State>, key: &str) {
    assert!(rt.find(key).is_some(), "{key} is shown");
    rt.click(key);
    rt.frame(1.0);
}

pub fn right_click(rt: &mut Runtime<State>, key: &str) {
    let (x, y) = rt.find(key).expect(key);
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    rt.frame(1.0);
}

pub fn press(rt: &mut Runtime<State>, key: Key) {
    rt.key(KeyEvent { key, mods: Mods::default() });
    rt.frame(0.0);
}

/// An empty folder, removed at the end.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("fireside-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn file(&self, name: &str, contents: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
