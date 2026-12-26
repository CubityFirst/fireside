//! What tests all over the app start from.

use std::path::PathBuf;

use fireside_core::store::Settings;
use fireside_core::{Command, Event, IdentitySummary, ServerEvent};
use fireside_proto::{Channel, ChannelId, ChannelKind, Permissions, Role, RoleId, ServerMsg, SessionId, UserInfo};
use rune::{Env, Key, KeyEvent, Mods, Runtime};

use crate::state::{RoleEditor, State};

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

/// Gives `rt` an app to come back to, so that work leaves the UI thread as it does in a window.
pub fn with_app(rt: &mut Runtime<State>) -> rune::AppHandle<State> {
    let app = rune::App::new(rune::AppSpec::new("test", (100.0, 100.0), state, crate::ui::view)).handle();
    rt.state.app = Some(app.clone());
    app
}

/// Waits for work that left the UI thread, and applies what came back.
pub fn come_back(rt: &mut Runtime<State>, app: &rune::AppHandle<State>) {
    for _ in 0..2000 {
        let updates = app.shared.take_updates();
        if !updates.is_empty() {
            for update in updates {
                rt.update_if(update);
            }
            rt.frame(0.0);
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("nothing came back");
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

/// The app on `scene`, and what it has asked the core for since it was last called.
pub fn window(scene: impl FnOnce(&mut State), size: (f32, f32)) -> (Runtime<State>, impl FnMut() -> Vec<Command>) {
    let mut s = crate::offline_state();
    scene(&mut s);
    let (core, mut commands) = fireside_core::CoreHandle::detached();
    s.core = Some(core);
    let mut rt = Runtime::new(s, crate::ui::view, size, Env::new(true, 1.0));
    settle(&mut rt);
    (rt, move || std::iter::from_fn(|| commands.try_recv().ok()).collect())
}

pub fn settle(rt: &mut Runtime<State>) {
    for _ in 0..3 {
        rt.frame(1.0);
    }
}

/// The server on screen says `msg`.
pub fn says(rt: &mut Runtime<State>, msg: ServerMsg) {
    rt.update(|s, _| s.apply(Event::Server { server: 1, event: ServerEvent::Message(msg) }));
    settle(rt);
}

pub fn roles_change(rt: &mut Runtime<State>, change: impl FnOnce(&mut Vec<Role>)) {
    let mut roles = rt.state.servers[0].roles.clone();
    change(&mut roles);
    says(rt, ServerMsg::RolesUpdated(roles));
}

/// The role being edited in server settings.
pub fn draft(rt: &Runtime<State>) -> &RoleEditor {
    rt.state.server_form.as_ref().and_then(|f| f.role.as_ref()).unwrap()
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
