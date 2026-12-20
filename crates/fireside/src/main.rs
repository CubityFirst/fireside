//! Fireside desktop client.
//!
//! ```text
//! cargo run -p fireside                                        # open the app
//! cargo run -p fireside -- --snap snaps/demo.png --scene demo  # render headless (debug builds)
//! FIRESIDE_HOME=./alt cargo run -p fireside                    # second identity on one machine
//! ```

#![forbid(unsafe_code)]
// No console window behind the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod state;
mod theme;
mod ui;

use std::collections::HashMap;

use fireside_core::store::{self, Bookmark};
use fireside_core::{IdentitySummary, ServerEvent};
use fireside_proto::{Channel, ChannelKind, ServerInfo, TextMessage, UserInfo};
use rune::{App, AppSpec};

use crate::state::{State, Status};

/// Headless scenes (`--scene <name>`): fixed data, no network, no disk.
type Scene = (&'static str, fn(&mut State));
const SCENES: &[Scene] = &[("demo", demo), ("add", add_page), ("failed", failed), ("update", update_available)];

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,wgpu=warn,naga=warn".into()),
        )
        .init();

    let paths = store::Paths::locate().expect("no config directory");
    let identity = store::load_or_create_identity(&paths.identity()).expect("couldn't load or create the identity");
    let me = IdentitySummary::of(&identity, None);
    let bookmarks = store::load_bookmarks(&paths.servers()).unwrap_or_else(|e| {
        tracing::error!("couldn't read the server list: {e:#}");
        Vec::new()
    });

    let app = App::new(AppSpec {
        scenes: SCENES,
        ..AppSpec::new("Fireside", (1200.0, 760.0), || unreachable!("state comes from App::init"), ui::view)
    });
    // Core events land on the UI thread through the app handle.
    let handle = app.handle();
    let config = fireside_core::CoreConfig {
        identity,
        paths: paths.clone(),
        auto_update_check: fireside_core::update::auto_check_enabled(),
        self_mute: false,
        self_deaf: false,
    };
    let core = fireside_core::start(config, move |event| {
        handle.update(move |s: &mut State, _| s.apply(event));
    });
    let servers_path = paths.servers();
    app.init(move || {
        let mut state = State::new(me, bookmarks, Some(core), Some(servers_path));
        state.connect_all();
        if fireside_core::update::auto_check_enabled() {
            state.check_for_update();
        }
        state
    })
    .run();
}

// ---------------------------------------------------------------------------------------------
// Headless scenes

fn offline_state() -> State {
    let me = IdentitySummary {
        uid: "q3Xv9LmT2kPa7RfZ0bNc4eYwHs1".into(),
        nickname: "ember".into(),
        security_level: 12,
        avatar: None,
    };
    State::new(me, Vec::new(), None, None)
}

fn add_page(s: &mut State) {
    *s = offline_state();
}

fn failed(s: &mut State) {
    *s = offline_state();
    s.servers.push(state::Server::new(Bookmark {
        id: 1,
        name: "The Workshop".into(),
        address: "workshop.example:7710".into(),
        fingerprint: None,
    }));
    s.servers[0].status = Status::Failed("couldn't reach workshop.example:7710: timed out".into());
    s.select(0);
}

fn demo(s: &mut State) {
    *s = offline_state();
    let names = ["Night Owls", "The Workshop", "Raid Group"];
    for (i, name) in names.iter().enumerate() {
        s.servers.push(state::Server::new(Bookmark {
            id: i as u64 + 1,
            name: (*name).into(),
            address: format!("host{i}.example:7710"),
            fingerprint: None,
        }));
    }
    s.servers[1].status = Status::Connecting;
    s.servers[2].status = Status::Failed("timed out".into());

    let channels = vec![
        Channel { id: 1, name: "general".into(), kind: ChannelKind::Text, position: 0, voice: Default::default() },
        Channel { id: 2, name: "screenshots".into(), kind: ChannelKind::Text, position: 1, voice: Default::default() },
        Channel { id: 3, name: "Lounge".into(), kind: ChannelKind::Voice, position: 2, voice: Default::default() },
        Channel { id: 4, name: "Gaming".into(), kind: ChannelKind::Voice, position: 3, voice: Default::default() },
        Channel { id: 5, name: "AFK".into(), kind: ChannelKind::Voice, position: 4, voice: Default::default() },
    ];
    let user = |session, nick: &str, voice, admin: bool| UserInfo {
        session,
        uid: format!("{nick}-uid-0000000000000000000"),
        nickname: nick.into(),
        avatar: None,
        voice: Default::default(),
        groups: if admin { vec!["admin".into()] } else { vec![] },
        voice_channel: voice,
    };
    let users = vec![
        user(1, "ember", Some(3), true),
        user(2, "Juniper", Some(3), false),
        user(3, "kestrel", Some(3), false),
        user(4, "Moss", Some(4), false),
        user(5, "Wren", None, false),
    ];
    let message = |id, nick: &str, body: &str| TextMessage {
        id,
        channel: 1,
        author_uid: format!("{nick}-uid"),
        author_nickname: nick.into(),
        body: body.into(),
        sent_at: 0,
    };
    let event = ServerEvent::Connected {
        session: 1,
        info: ServerInfo {
            name: "Night Owls".into(),
            motd: "Pull up a chair.".into(),
            min_security_level: 8,
            icon: None,
        },
        groups: vec!["admin".into()],
        channels,
        users,
    };
    s.apply(fireside_core::Event::Server { server: 1, event });
    let mut history = HashMap::new();
    history.insert(
        1,
        vec![
            message(1, "Juniper", "anyone up for a round later?"),
            message(2, "kestrel", "Yes. Give me 20 minutes, patching the server first."),
            message(3, "Moss", "the new invite links are nice, it just knew it was the right box"),
            message(
                4,
                "ember",
                "That's the certificate fingerprint in the link. No more \"is this the real server\" in chat.",
            ),
            message(5, "Wren", "brb, raising my security level so I can get into the raid server"),
        ],
    );
    s.servers[0].messages = history;
    s.select(0);
}

fn update_available(s: &mut State) {
    demo(s);
    s.update = Some(fireside_core::UpdateEvent::Available {
        version: "0.2.0".into(),
        page_url: "https://github.com/CubityFirst/fireside/releases".into(),
    });
}
