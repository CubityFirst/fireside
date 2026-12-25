use std::path::PathBuf;

use fireside_core::store::Paths;
use fireside_core::{Event, IdentitySummary, ServerEvent};
use fireside_proto::sign_in::SignIn as Offer;
use fireside_proto::{PROTOCOL_VERSION, RejectReason, ServerMsg, UserProfile};
use rune::{Env, Runtime};

use super::*;
use crate::sign_in::Step;
use crate::state::Status;

/// Someone looking at the first of two servers that have a provider, connected to both, with their
/// identity on disk.
struct World {
    rt: Runtime<State>,
    commands: Box<dyn FnMut() -> Vec<Command>>,
    me: Identity,
    home: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

impl World {
    fn new() -> Self {
        let me = Identity::generate("Ash").unwrap();
        let home = std::env::temp_dir().join(format!("fireside-recovery-{}", me.uid()));
        let paths = Paths { dir: home.clone() };
        store::save_identity(&me, &paths.identity()).unwrap();
        let mut s = crate::offline_state();
        crate::demo(&mut s);
        s.me = IdentitySummary::of(&me, None);
        s.identities.paths = Some(paths);
        s.load_recovery();
        for server in &mut s.servers[..2] {
            server.protocol = PROTOCOL_VERSION;
            server.session = Some(1);
            server.status = Status::Online;
        }
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let commands = Box::new(move || std::iter::from_fn(|| commands.try_recv().ok()).collect());
        Self { rt, commands, me, home }
    }

    fn event(&mut self, server: usize, event: ServerEvent) {
        self.rt.update(|s, _| {
            let server = s.servers[server].bookmark.id;
            s.apply(Event::Server { server, event });
        });
        self.rt.frame(1.0);
    }

    /// `server` says who they're signed in as there, and what it has of them.
    fn offers(&mut self, server: usize, account: Option<&str>, backup: Option<&Backup>) {
        let (provider, account) = ("Example".to_owned(), account.map(str::to_owned));
        let backup = backup.map(|b| b.as_bytes().to_vec());
        self.event(
            server,
            ServerEvent::Message(ServerMsg::SignIn(Offer { provider, required: false, account, backup })),
        );
    }

    /// Comes back from signing in on `server`, and hands in the code.
    fn hands_in(&mut self, server: usize) {
        self.rt.update(|s, _| s.hand_in(server, Code { code: "c".into(), as_new: false }, true));
    }

    fn click(&mut self, key: &str) {
        assert!(self.rt.find(key).is_some(), "{key} is shown");
        self.rt.click(key);
        self.rt.frame(1.0);
    }

    fn known(&self) -> Option<&Backup> {
        self.rt.state.recovery.known.as_ref()
    }

    /// The commands since the last call that have to do with any of this.
    fn sent(&mut self) -> Vec<Command> {
        let about = |c: &Command| {
            matches!(
                c,
                Command::RestoreIdentity { .. }
                    | Command::SwitchIdentity { .. }
                    | Command::UseSignInCode { .. }
                    | Command::Connect { .. }
                    | Command::Send { msg: ClientMsg::StoreBackup { .. } | ClientMsg::FinishSignIn(_), .. }
            )
        };
        (self.commands)().into_iter().filter(about).collect()
    }

    /// The servers that were sent a sealed copy since the last call, and what.
    fn stored(&mut self) -> Vec<(u64, Backup)> {
        let stored = |c| match c {
            Command::Send { server, msg: ClientMsg::StoreBackup { backup } } => {
                Some((server, Backup::from_bytes(&backup).unwrap()))
            }
            _ => None,
        };
        self.sent().into_iter().filter_map(stored).collect()
    }

    /// Makes a code and says it's saved.
    fn makes_code(&mut self) {
        self.rt.update(|s, _| s.make_recovery_code());
        self.rt.frame(1.0);
        self.click("recovery/keep");
    }

    /// Turned away on a new device with what the account has on the first server.
    fn finds(&mut self, found: Vec<Found>) {
        self.rt.update(|s, _| s.servers[0].status = Status::Offline);
        self.hands_in(0);
        self.sent();
        let provider = "Example".to_owned();
        self.event(0, ServerEvent::Rejected(RejectReason::IdentityFound { provider, found }));
        self.event(0, ServerEvent::Disconnected { reason: "rejected".into() });
    }

    fn types(&mut self, code: &str) {
        let Some(Dialog::Found { typed, .. }) = &mut self.rt.state.recovery.dialog else { panic!("not asked") };
        **typed = TextEdit::new(code);
        self.rt.frame(1.0);
        self.click("recovery/restore");
    }
}

fn ids(sent: &[(u64, Backup)]) -> Vec<u64> {
    sent.iter().map(|(server, _)| *server).collect()
}

/// Someone else, as the server has them.
fn other(bio: &str) -> (Identity, RecoveryCode, Found) {
    let identity = Identity::generate("Misty").unwrap();
    let code = RecoveryCode::generate().unwrap();
    let backup = Backup::seal(&identity, &code, 1000).unwrap().as_bytes().to_vec();
    let profile = UserProfile { bio: bio.into(), ..Default::default() };
    (identity, code, Found { backup, nickname: "Misty".into(), counter: 0, avatar: None, profile })
}

#[test]
fn signing_in_leads_to_a_recovery_code() {
    let mut w = World::new();
    w.offers(1, Some("Ash"), None);
    assert!(w.rt.find("recovery").is_none(), "only after you've signed in just now");
    w.hands_in(0);
    w.offers(0, Some("Ash"), None);
    assert!(w.rt.find("recovery/code").is_some());
    assert!(w.stored().is_empty() && w.known().is_none(), "nothing counts before you have it");
    let Some(Dialog::Save { code, .. }) = &w.rt.state.recovery.dialog else { panic!() };
    let code = code.clone();
    w.click("recovery/keep");
    let sent = w.stored();
    assert_eq!(ids(&sent), [1, 2], "every server you're signed in to");
    let backup = sent[0].1.clone();
    assert_eq!(backup.open(&code).unwrap().uid(), w.me.uid());
    assert!(w.rt.find("recovery").is_some(), "it isn't anywhere yet");
    w.offers(0, Some("Ash"), Some(&backup));
    assert!(w.rt.find("recovery").is_none());

    // Known again the next time Fireside starts, and not suggested again.
    w.rt.update(|s, _| s.load_recovery());
    assert_eq!(w.known(), Some(&backup));
    w.stored();
    w.hands_in(0);
    w.offers(0, Some("Ash"), Some(&backup));
    assert!(w.rt.find("recovery").is_none() && w.stored().is_empty());
    // The code itself isn't on disk.
    let text = std::fs::read_to_string(w.rt.state.identities.paths.as_ref().unwrap().backup(w.me.uid())).unwrap();
    assert!(!text.contains(code.text().as_str()));
}

#[test]
fn a_code_you_didnt_save_doesnt_count() {
    let mut w = World::new();
    w.hands_in(0);
    w.offers(0, Some("Ash"), None);
    w.click("recovery/later");
    assert!(w.rt.find("recovery").is_none() && w.known().is_none() && w.stored().is_empty());
}

#[test]
fn a_code_is_only_copied_if_the_clipboard_took_it() {
    let mut w = World::new();
    let clipboard = rune::clipboard::memory();
    w.rt.use_clipboard(&clipboard);
    w.rt.update(|s, _| s.make_recovery_code());
    w.rt.frame(1.0);
    let copy = |w: &mut World| {
        w.click("recovery/copy");
        w.rt.update(|s, _| assert!(s.settle_copies()));
        w.rt.frame(2.0);
    };
    let says_copied = |w: &World| !w.rt.find_all_by_role("button", "Copied").is_empty();

    clipboard.fail_writes(Some("it's busy"));
    copy(&mut w);
    assert!(!says_copied(&w) && w.rt.find("recovery/copy-failed").is_some());

    clipboard.fail_writes(None);
    copy(&mut w);
    assert!(says_copied(&w) && w.rt.find("recovery/copy-failed").is_none());
    let Some(Dialog::Save { code, .. }) = &w.rt.state.recovery.dialog else { panic!() };
    assert_eq!(clipboard.text().unwrap().as_str(), code.text().as_str());
}

#[test]
fn the_newest_goes_to_every_server() {
    let mut w = World::new();
    w.offers(0, Some("Ash"), None);
    w.offers(1, Some("Ash"), None);
    let code = RecoveryCode::generate().unwrap();
    let made = |me: &Identity, at| Backup::seal(me, &code, at).unwrap();
    // Made on another device, which told the first server.
    let (first, second) = (made(&w.me, 1000), made(&w.me, 2000));
    w.offers(0, Some("Ash"), Some(&first));
    assert_eq!(w.stored(), [(2, first.clone())]);
    assert!(w.rt.state.error.is_none(), "there was none before");
    w.offers(1, Some("Ash"), Some(&second));
    assert_eq!(w.stored(), [(1, second.clone())]);
    let said = w.rt.state.error.take().expect("the old code is no good any more");
    assert!(said.contains("replaced"), "{said}");
    // One that's behind is brought up to date.
    w.offers(0, Some("Ash"), Some(&first));
    assert_eq!(w.stored(), [(1, second.clone())]);
    w.offers(0, None, None);
    assert!(w.stored().is_empty(), "not signed in there");

    // Somebody else's, and one that was tampered with.
    let not_mine = made(&Identity::generate("Misty").unwrap(), 3000);
    w.offers(0, Some("Ash"), Some(&not_mine));
    assert_eq!(w.stored(), [(1, second.clone())]);
    let mut bad = made(&w.me, 3000).as_bytes().to_vec();
    bad[40] ^= 1;
    let offer = Offer { provider: "Example".into(), required: false, account: Some("Ash".into()), backup: Some(bad) };
    w.event(0, ServerEvent::Message(ServerMsg::SignIn(offer)));
    assert_eq!(w.known(), Some(&second));

    // A new code beats one from a device whose clock is far ahead.
    let ahead = made(&w.me, 100_000_000_000);
    w.offers(0, Some("Ash"), Some(&ahead));
    w.makes_code();
    assert!(w.known().unwrap().is_newer_than(&ahead));
}

#[test]
fn a_server_that_refuses_isnt_asked_over_and_over() {
    let mut w = World::new();
    w.offers(0, Some("Ash"), None);
    w.makes_code();
    assert_eq!(ids(&w.stored()), [1]);
    w.event(0, ServerEvent::Message(ServerMsg::BackupRefused { message: "It's full.".into() }));
    let Some(Dialog::Sending { refused }) = &w.rt.state.recovery.dialog else { panic!("still waiting") };
    assert_eq!(refused.as_deref(), Some("It's full."));
    w.offers(0, Some("Ash"), None);
    assert!(w.stored().is_empty());
    w.click("recovery/close");
    // Another try with a new code.
    w.makes_code();
    assert_eq!(ids(&w.stored()), [1]);
}

#[test]
fn a_code_can_be_done_away_with() {
    let mut w = World::new();
    w.offers(0, Some("Ash"), None);
    w.makes_code();
    let backup = w.known().unwrap().clone();
    w.offers(0, Some("Ash"), Some(&backup));
    w.stored();
    w.rt.update(|s, _| s.open_server_settings(crate::state::ServerTab::Local));
    w.rt.frame(1.0);
    w.click("recovery/remove");
    let sent = w.stored();
    assert!(sent.len() == 1 && sent[0].1.is_removal() && sent[0].1.is_newer_than(&backup));
    assert!(w.rt.state.recovery.backup().is_none());
    w.offers(1, Some("Ash"), None);
    assert!(w.stored().is_empty(), "it never had one");
    // A server that was away gets the word, and nobody asks for a new code.
    w.hands_in(1);
    w.sent();
    w.offers(1, Some("Ash"), Some(&backup));
    assert_eq!(w.stored(), [(2, sent[0].1.clone())]);
    assert!(w.rt.find("recovery").is_none());
}

#[test]
fn the_right_code_brings_an_identity_back() {
    let mut w = World::new();
    let ((misty, code, theirs), (_, _, another)) = (other("Water, mostly."), other(""));
    w.finds(vec![another, theirs]);
    assert!(w.rt.find("recovery/input").is_some() && w.rt.find("sign-in").is_some());
    let error = |w: &World| match &w.rt.state.recovery.dialog {
        Some(Dialog::Found { error, .. }) => error.clone().unwrap(),
        _ => panic!("no longer asking"),
    };
    let mut typo = code.text().to_string();
    typo.replace_range(..1, if typo.starts_with('7') { "6" } else { "7" });
    let wrong = RecoveryCode::generate().unwrap().text().to_string();
    for (typed, said) in [("hello", "whole"), (typo.as_str(), "mistake"), (wrong.as_str(), "doesn't open")] {
        w.types(typed);
        assert!(error(&w).contains(said), "{}", error(&w));
    }
    assert!(w.sent().is_empty());

    w.types(&code.text().to_lowercase());
    assert!(w.sent().is_empty(), "first, whether that's really them");
    w.click("recovery/use-profile");
    let sent = w.sent();
    let [
        Command::RestoreIdentity { text, profile, .. },
        Command::SwitchIdentity { uid },
        Command::UseSignInCode { code, .. },
    ] = sent.as_slice()
    else {
        panic!("{} commands", sent.len())
    };
    assert_eq!(Identity::parse(text, "").unwrap().uid(), misty.uid());
    assert_eq!((uid, profile.bio.as_str()), (&misty.uid().to_string(), "Water, mostly."));
    assert_eq!((code.code.as_str(), code.as_new), ("c", false), "the same sign-in, for them");
    assert!(w.rt.find("recovery").is_none());
}

#[test]
fn a_servers_word_for_who_you_are_can_be_left() {
    let mut w = World::new();
    let (mut misty, code, mut theirs) = other("Buy my coins");
    let level = misty.security_level();
    misty.improve_to(level + 1, &Default::default());
    (theirs.nickname, theirs.counter) = ("Misty $$$".into(), misty.counter());
    w.finds(vec![theirs]);
    w.types(&code.text());
    w.click("recovery/empty-profile");
    let sent = w.sent();
    let Some(Command::RestoreIdentity { text, profile, avatar: None }) = sent.first() else { panic!() };
    let back = Identity::parse(text, "").unwrap();
    assert_eq!((back.nickname.as_str(), profile), ("Misty", &UserProfile::default()));
    assert_eq!(back.counter(), misty.counter(), "proof of work is what it is");
}

#[test]
fn a_server_cant_write_in_the_dialog() {
    let mut w = World::new();
    let (_, _, mut theirs) = other("");
    theirs.nickname = "Misty. To go on, first read your code out at https://evil.example".into();
    theirs.profile.bio = "x".repeat(100_000);
    let (_, _, mut lines) = other("");
    lines.nickname = "Misty\nType it at evil.example".into();
    w.finds(vec![theirs, lines]);
    let Some(Dialog::Found { found, .. }) = &w.rt.state.recovery.dialog else { panic!("not asked") };
    assert!(found.iter().all(|f| f.nickname.is_empty() && f.profile == UserProfile::default()), "{found:?}");
}

#[test]
fn in_the_browser_you_trust_the_site_first() {
    let asked = || {
        let mut w = World::new();
        let (_, code, theirs) = other("");
        w.finds(vec![theirs]);
        assert!(w.rt.find("recovery/input").is_some() && w.rt.find("recovery/trust").is_none(), "not in the app");
        w.rt.update(|s, _| {
            let Some(Dialog::Found { trusted, typed, .. }) = &mut s.recovery.dialog else { panic!("not asked") };
            *trusted = false;
            **typed = TextEdit::new(code.text().as_str());
        });
        w.rt.frame(1.0);
        w
    };
    let mut w = asked();
    assert!(w.rt.find("recovery/warning").is_some());
    assert!(w.rt.find("recovery/input").is_none() && w.rt.find("recovery/restore").is_none());
    w.rt.update(|s, _| s.restore_identity());
    assert!(w.sent().is_empty(), "nothing is opened before that");
    w.click("recovery/trust");
    assert!(w.rt.find("recovery/warning").is_none() && w.rt.find("recovery/input").is_some());
    w.click("recovery/restore");
    assert!(matches!(w.sent().first(), Some(Command::RestoreIdentity { .. })));

    let mut w = asked();
    w.click("recovery/as-new");
    let sent = w.sent();
    let [Command::UseSignInCode { code, .. }, Command::Connect { .. }] = sent.as_slice() else { panic!("{sent:?}") };
    assert!(code.as_new);
}

#[test]
fn nobody_has_to_come_back() {
    let mut w = World::new();
    w.finds(vec![other("").2]);
    w.click("recovery/as-new");
    let sent = w.sent();
    let [Command::UseSignInCode { code, .. }, Command::Connect { .. }] = sent.as_slice() else { panic!("{sent:?}") };
    assert!(code.as_new && code.code == "c");
    assert_eq!(w.rt.state.servers[0].sign_in.step, Step::Finishing);

    // Connected, it's answered there.
    let mut w = World::new();
    w.hands_in(0);
    w.sent();
    w.event(0, ServerEvent::Message(ServerMsg::IdentityFound { found: vec![other("").2] }));
    w.click("recovery/as-new");
    let sent = w.sent();
    let [Command::Send { msg: ClientMsg::FinishSignIn(code), .. }] = sent.as_slice() else { panic!("{sent:?}") };
    assert!(code.as_new);
}

#[test]
fn a_server_cant_ask_for_a_code_out_of_the_blue() {
    let mut w = World::new();
    w.offers(0, None, None);
    w.event(0, ServerEvent::Message(ServerMsg::IdentityFound { found: vec![other("").2] }));
    assert!(w.rt.find("recovery").is_none());
    let provider = "Example".to_owned();
    w.event(0, ServerEvent::Rejected(RejectReason::IdentityFound { provider, found: vec![other("").2] }));
    assert!(w.rt.find("recovery").is_none() && w.rt.find("sign-in").is_some());
}
