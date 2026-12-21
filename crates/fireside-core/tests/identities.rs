//! Creating, importing, switching and deleting identities through the core, against a scratch
//! config directory.

use std::sync::mpsc;
use std::time::Duration;

use fireside_core::store::{self, Paths};
use fireside_core::{Command, CoreConfig, CoreHandle, Event, Identity, IdentitySummary};

struct Harness {
    core: CoreHandle,
    events: mpsc::Receiver<Event>,
    paths: Paths,
}

impl Harness {
    fn start(name: &str, identity: Identity) -> Self {
        let dir = std::env::temp_dir().join(format!("fireside-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths { dir };
        identity.save(&paths.identity()).unwrap();
        let (tx, events) = mpsc::channel();
        let config = CoreConfig {
            identity,
            paths: paths.clone(),
            auto_update_check: false,
            self_mute: true,
            self_deaf: true,
            audio: Default::default(),
        };
        let core = fireside_core::start(config, move |event| {
            let _ = tx.send(event);
        });
        Self { core, events, paths }
    }

    /// The first event `pick` accepts, skipping the rest.
    fn wait<T>(&self, mut pick: impl FnMut(Event) -> Option<T>) -> T {
        loop {
            let event = self.events.recv_timeout(Duration::from_secs(10)).expect("timed out waiting for the core");
            if let Some(found) = pick(event) {
                return found;
            }
        }
    }

    fn saved(&self) -> Vec<String> {
        self.wait(|e| match e {
            Event::SavedIdentities(list) => Some(list.into_iter().map(|i| i.nickname).collect()),
            _ => None,
        })
    }

    fn added(&self) -> IdentitySummary {
        self.wait(|e| match e {
            Event::IdentityAdded(added) => Some(added),
            Event::Error(e) => panic!("unexpected error: {e}"),
            _ => None,
        })
    }

    fn error(&self) -> String {
        self.wait(|e| match e {
            Event::Error(e) => Some(e),
            _ => None,
        })
    }

    fn active_on_disk(&self) -> Identity {
        Identity::load(&self.paths.identity()).unwrap()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.paths.dir);
    }
}

#[test]
fn create_import_switch_and_delete() {
    let alpha = Identity::generate("alpha").unwrap();
    let h = Harness::start("identities", alpha.clone());
    assert!(h.saved().is_empty());

    h.core.send(Command::CreateIdentity { nickname: "beta".into() });
    let beta = h.added();
    assert_eq!(h.saved(), ["beta"]);

    // A bare export string has no nickname, so it takes the one given.
    let gamma = Identity::generate("ignored").unwrap();
    h.core.send(Command::ImportIdentity { text: gamma.export_string(), nickname: "gamma".into() });
    assert_eq!(h.added().uid, gamma.uid().to_string());
    assert_eq!(h.saved(), ["beta", "gamma"]);

    h.core.send(Command::ImportIdentity { text: alpha.to_file_string(), nickname: "x".into() });
    assert!(h.error().contains("already using"));
    h.core.send(Command::ImportIdentity { text: gamma.export_string(), nickname: "x".into() });
    assert!(h.error().contains("already saved"));

    // Switching makes beta the file other tools read, and keeps alpha saved.
    h.core.send(Command::SwitchIdentity { uid: beta.uid.clone() });
    let now = h.wait(|e| match e {
        Event::Identity(me) => Some(me),
        _ => None,
    });
    assert_eq!(now.uid, beta.uid);
    assert_eq!(h.saved(), ["alpha", "gamma"]);
    h.wait(|e| matches!(e, Event::IdentitySwitched).then_some(()));
    assert_eq!(h.active_on_disk().uid().to_string(), beta.uid);
    let kept = store::list_saved_identities(&h.paths, h.active_on_disk().uid());
    assert!(kept.iter().any(|s| s.identity.uid() == alpha.uid() && s.identity.counter() == alpha.counter()));

    h.core.send(Command::DeleteIdentity { uid: beta.uid.clone() });
    assert!(h.error().contains("the one you're using"));
    h.core.send(Command::DeleteIdentity { uid: gamma.uid().to_string() });
    assert_eq!(h.saved(), ["alpha"]);

    h.core.send(Command::SwitchIdentity { uid: alpha.uid().to_string() });
    h.wait(|e| matches!(e, Event::IdentitySwitched).then_some(()));
    assert_eq!(h.active_on_disk().uid(), alpha.uid());
    let saved = store::list_saved_identities(&h.paths, alpha.uid());
    assert_eq!(saved.iter().map(|s| s.identity.nickname.as_str()).collect::<Vec<_>>(), ["beta"]);
}
