//! What you send in a long conversation, on disk and in the UI's copy: this is the only one there
//! is, so whatever happens to the app or the disk, none of it may be lost, doubled or moved.

use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::fs::faults;

/// The UI's side: what the app does with what it's told.
#[derive(Default)]
struct Ui {
    conversations: HashMap<String, Conversation>,
    /// It warns that these aren't saved.
    unsaved: HashSet<String>,
}

impl Ui {
    fn hear(&mut self, events: impl IntoIterator<Item = DmEvent>) {
        for event in events {
            match event {
                DmEvent::Conversation(c) => {
                    self.unsaved.remove(&c.contact.uid);
                    self.conversations.insert(c.contact.uid.clone(), *c);
                }
                DmEvent::Changed { peer, change } => {
                    assert!(!self.unsaved.contains(&peer), "the warning stays, and it's saved");
                    self.conversations.get_mut(&peer).unwrap().apply(change);
                }
                DmEvent::NotSaved { peer, .. } => _ = self.unsaved.insert(peer),
                _ => {}
            }
        }
    }
}

/// Bob's app, in a long conversation with Alice.
struct App {
    bob: Side,
    alice: Identity,
    rx: UnboundedReceiver<ClientMsg>,
    next: u32,
}

impl App {
    /// With this many messages from Alice.
    fn new(messages: u32) -> Self {
        let (bob, rx) = bob_online();
        let mut app = Self { bob, alice: Identity::generate("alice").unwrap(), rx, next: 0 };
        (0..messages).for_each(|_| app.arrive());
        app.lengthen();
        app
    }

    fn peer(&self) -> String {
        self.alice.uid().to_string()
    }

    /// Has the conversation count as a long one, without all it would take to be one.
    fn lengthen(&self) {
        self.bob.dms.inner.lock().unwrap().conversations.get_mut(&self.peer()).unwrap().size += SENT_FROM;
    }

    fn arrive(&mut self) {
        self.next += 1;
        let dm = dm_from(&self.alice, &self.bob.identity, self.next, &format!("message {}", self.next));
        self.bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &self.bob.identity);
    }

    fn send(&mut self) {
        self.next += 1;
        let body = format!("answer {}", self.next);
        self.bob.dms.command(DmCommand::Send { peer: self.peer(), body, reply: None }, &self.bob.identity);
    }

    /// The server stores everything it was sent by now.
    fn confirm(&mut self) {
        for nonce in deliver(&mut self.rx, &self.bob.identity, 1).1 {
            let stored = ServerMsg::DmStored { to: self.peer(), nonce };
            self.bob.dms.observe(1, stored, &self.bob.identity);
        }
    }

    fn read(&mut self) {
        self.bob.dms.command(DmCommand::MarkRead { peer: self.peer() }, &self.bob.identity);
    }

    /// Something that's kept in the conversation's file alone.
    fn rename(&mut self) {
        self.next += 1;
        let alice = UserInfo { nickname: format!("alice {}", self.next), ..info(&self.alice, 7) };
        self.bob.dms.observe(1, ServerMsg::UserUpdated(alice), &self.bob.identity);
    }

    /// Ends the app as it is, and starts it again.
    fn restart(&mut self) {
        let sink_events = self.bob.events.clone();
        let sink: Sink = Arc::new(move |e| {
            if let Event::Dm(e) = e {
                sink_events.lock().unwrap().push(e);
            }
        });
        self.bob.dms = Dms::load(self.bob.dir.clone(), sink);
        self.lengthen();
        let images = Images::new(crate::store::ImageStore::new(self.bob.dir.join("none")), Arc::new(|_| {}));
        self.bob.dms.startup(&images);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.rx = rx;
        self.bob.dms.connected(1, 1, &server_info(), &[info(&self.bob.identity, 2)], tx, &self.bob.identity);
    }

    /// Folds in what waits for it, as when quitting.
    fn fold(&mut self) {
        assert!(!self.bob.dms.fold(Duration::ZERO));
    }

    fn here(&self) -> Conversation {
        conversation(&self.bob, &self.alice)
    }

    /// What starting the app now would find, without changing what's there.
    fn on_disk(&self) -> Conversation {
        let copy = temp_dir();
        copy_dir(&self.bob.dir, &copy);
        // It would write what it found, which takes a while.
        let working = faults::WORKING.replace(0);
        let loaded = Dms::load(copy.clone(), Arc::new(|_| {}));
        faults::WORKING.set(working);
        let loaded = loaded.inner.into_inner().unwrap().conversations.remove(&self.peer()).unwrap().data;
        std::fs::remove_dir_all(copy).unwrap();
        loaded
    }

    fn files(&self) -> (PathBuf, PathBuf, PathBuf) {
        let (file, journal) = files(&self.bob, &self.alice);
        (file.clone(), journal, file.with_extension("sent"))
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for path in crate::fs::entries(from).into_iter().filter(|p| p.is_file()) {
        std::fs::copy(&path, to.join(path.file_name().unwrap())).unwrap();
    }
}

/// What versions from before `<uid>.sent` do when they start: fold the journal in, and delete it.
/// Then `then` happens, which they write to the conversation's file.
fn older_app(dir: &Path, then: impl Fn(&mut Conv)) {
    for path in crate::fs::entries(dir).iter().filter(|p| p.extension().is_some_and(|e| e == "toml")) {
        let mut conv = Conv::new(read_conversation(path).unwrap());
        conv.replay(journal::read(path).unwrap().map(|j| j.entries).unwrap_or_default());
        conv.trim();
        then(&mut conv);
        std::fs::write(path, toml::to_string_pretty(&ConversationFile::of(&conv.data)).unwrap()).unwrap();
        let _ = std::fs::remove_file(journal::path(path));
    }
}

fn message(n: u8, outgoing: bool) -> DmMessage {
    DmMessage {
        id: [n; 16],
        outgoing,
        sent_at: now(),
        body: format!("from the older app {n}"),
        stored_on: vec![],
        reply: None,
        attachments: vec![],
        files_on: vec![],
    }
}

fn bodies(c: &Conversation) -> Vec<&str> {
    c.messages.iter().map(|m| m.body.as_str()).collect()
}

fn random(seed: u64) -> impl FnMut(usize) -> usize {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    move |n| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 32) as usize % n
    }
}

#[test]
fn what_you_send_in_a_long_conversation_is_added_not_rewritten() {
    let mut app = App::new(3);
    let (file, journal, sent) = app.files();
    app.bob.dms.fold(Duration::ZERO);
    let before = std::fs::read(&file).unwrap();
    app.bob.events.lock().unwrap().clear();
    for _ in 0..5 {
        app.send();
        app.confirm();
        app.arrive();
        app.read();
    }
    assert_eq!(std::fs::read(&file).unwrap(), before, "the file is left alone");
    assert_eq!(std::fs::read_to_string(&sent).unwrap().split_whitespace().filter(|l| l.starts_with('{')).count(), 10);
    let events = std::mem::take(&mut *app.bob.events.lock().unwrap());
    assert_eq!(events.len(), 20);
    assert!(events.iter().all(|e| matches!(e, DmEvent::Changed { .. })), "only what changed is told");
    assert_eq!(app.on_disk(), app.here());

    // Folding it in leaves one file that has it all.
    assert!(app.bob.dms.fold(FOLD_AFTER), "it hasn't been quiet for long enough");
    assert!(sent.exists());
    app.fold();
    assert!(!sent.exists() && !journal.exists() && !file.with_extension("fold").exists());
    assert_eq!(read_conversation(&file).unwrap(), app.here());
}

#[test]
fn a_short_conversation_is_written_whole() {
    let alice = Identity::generate("alice").unwrap();
    let (bob, _rx) = bob_online();
    let (file, _) = files(&bob, &alice);
    bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm_from(&alice, &bob.identity, 0, "hi")]), &bob.identity);
    let peer = alice.uid().to_string();
    bob.dms.command(DmCommand::Send { peer, body: "hello".into(), reply: None }, &bob.identity);
    // So a version that knows nothing of the other file finds everything.
    assert!(!file.with_extension("sent").exists());
    assert_eq!(read_conversation(&file).unwrap(), conversation(&bob, &alice));
}

/// Everything that can happen, in any order. After each step the UI's copy, and what's on disk,
/// are what the core has, which it works out the way it always did.
#[test]
fn the_ui_and_the_disk_always_have_what_the_core_has() {
    for seed in 1..=12 {
        let mut pick = random(seed);
        let mut app = App::new(2);
        let mut ui = Ui::default();
        for step in 0..80 {
            match pick(16) {
                0..=2 => app.arrive(),
                3..=6 => app.send(),
                7..=9 => app.confirm(),
                10 | 11 => app.read(),
                12 => app.rename(),
                13 => app.fold(),
                14 => app.restart(),
                // Another identity, and back.
                _ => {
                    app.bob.dms.switch(app.bob.dir.join("another"));
                    assert!(app.bob.dms.inner.lock().unwrap().conversations.is_empty());
                    let (_, _, sent) = app.files();
                    assert!(!sent.exists(), "folded in on the way out");
                    app.restart();
                }
            }
            ui.hear(std::mem::take(&mut *app.bob.events.lock().unwrap()));
            let here = app.here();
            assert_eq!(ui.conversations[&app.peer()], here, "seed {seed}, step {step}");
            assert_eq!(app.on_disk(), here, "seed {seed}, step {step}");
        }
    }
}

/// The disk stops taking changes at each point there is, halfway through one: as if the power went,
/// or the disk was full. Whatever was there before the step it happened in is there afterwards, also
/// if an older version ran before this one does again.
#[test]
fn stopping_at_any_point_loses_nothing() {
    type Step = fn(&mut App);
    let steps: [Step; 14] = [
        App::arrive,
        App::send,
        App::confirm,
        App::read,
        |app| _ = app.bob.dms.fold(Duration::ZERO),
        App::send,
        App::arrive,
        App::send,
        // Here the whole file is written for another reason.
        App::rename,
        App::confirm,
        App::send,
        App::arrive,
        App::send,
        |app| _ = app.bob.dms.fold(Duration::ZERO),
    ];
    let mut stops = 0;
    for working in 1.. {
        let mut app = App::new(2);
        faults::WORKING.set(working);
        // Before the step it stopped in, and after.
        let mut before = app.here();
        for step in steps {
            step(&mut app);
            if faults::WORKING.get() == 0 {
                break;
            }
            before = app.here();
        }
        let after = app.here();
        let stopped = faults::WORKING.replace(usize::MAX) == 0;
        let back = app.on_disk();
        let there = bodies(&back);
        assert!(there == bodies(&before) || there == bodies(&after), "stopped at {working}: {there:?}");
        // Several confirmations can come in one step, and some of them be saved.
        for ((m, before), after) in back.messages.iter().zip(&before.messages).zip(&after.messages) {
            let known = m.stored_on == before.stored_on || m.stored_on == after.stored_on;
            assert!(known, "stopped at {working}: {m:?}");
        }

        // An older version finds the conversation, perhaps without what was in the other file, and
        // more happens there. This version then has all of it, in order.
        let then = |conv: &mut Conv| {
            conv.receive(message(201, false));
            conv.insert(message(202, true));
        };
        older_app(&app.bob.dir, then);
        let both = app.on_disk();
        assert_eq!(both.messages[..back.messages.len()], back.messages, "stopped at {working}");
        assert_eq!(bodies(&both)[back.messages.len()..], ["from the older app 201", "from the older app 202"]);

        // If it was only full, and there's room again, what's in memory goes to disk after all.
        app.bob.dms = Dms::load(temp_dir(), Arc::new(|_| {}));
        if !stopped {
            break;
        }
        stops += 1;
    }
    assert!(stops > 20, "only {stops} places to stop");
}

#[test]
fn a_full_disk_says_so_and_what_was_sent_is_saved_once_theres_room() {
    for working in 0..6 {
        let mut app = App::new(2);
        app.send();
        faults::WORKING.set(working);
        app.send();
        app.arrive();
        app.confirm();
        app.send();
        let failed = faults::WORKING.replace(usize::MAX) == 0;
        assert!(failed);
        let mut ui = Ui::default();
        ui.hear(std::mem::take(&mut *app.bob.events.lock().unwrap()));
        assert!(ui.unsaved.contains(&app.peer()));
        let all = bodies(&app.here()).len();
        assert_eq!(all, 6, "it's all in memory, and with the server");
        app.send();
        assert_eq!(app.here().messages.len(), 7);
        assert_eq!(app.on_disk(), app.here(), "room again after {working}");
        ui.hear(std::mem::take(&mut *app.bob.events.lock().unwrap()));
        assert!(ui.unsaved.is_empty());
        assert_eq!(ui.conversations[&app.peer()], app.here());
    }
}

/// The files beside the conversation's, cut short at every byte there is, or with zeros from there.
#[test]
fn a_file_cut_short_anywhere_loses_only_what_was_cut() {
    let mut app = App::new(1);
    for _ in 0..3 {
        app.send();
        app.arrive();
        app.confirm();
    }
    let here = app.here();
    let (file, journal, sent) = app.files();
    for (path, outgoing) in [(&journal, false), (&sent, true)] {
        let whole = std::fs::read(path).unwrap();
        assert!(whole.len() > 300);
        for at in 0..whole.len() {
            // Zeros, where a file system had noted the new length and not what was written.
            let zeros = if at % 2 == 0 { 0 } else { 40 };
            std::fs::write(path, [&whole[..at], &vec![0; zeros]].concat()).unwrap();
            let back = app.on_disk();
            // Those whose line was finished, by where the text of it is.
            let kept = |m: &&DmMessage| {
                let id = hex::encode(m.id);
                let line = whole.windows(id.len()).position(|w| w == id.as_bytes());
                m.outgoing != outgoing
                    || line.is_none_or(|from| {
                        let end = from + whole[from..].iter().position(|b| *b == b'\n').unwrap();
                        end <= at
                    })
            };
            let expected: Vec<MessageId> = here.messages.iter().filter(kept).map(|m| m.id).collect();
            assert_eq!(back.messages.iter().map(|m| m.id).collect::<Vec<_>>(), expected, "cut at {at}");
        }
        std::fs::write(path, whole).unwrap();
    }
    assert_eq!(app.on_disk(), here);
    // The one being written when the app stopped is never what's read.
    let new = std::fs::read(&file).unwrap();
    for at in (0..new.len()).step_by(97) {
        std::fs::write(file.with_extension("tmp"), &new[..at]).unwrap();
        std::fs::write(file.with_extension("fold"), &new[..at]).unwrap();
        assert_eq!(app.on_disk(), here);
    }
}

#[test]
fn a_damaged_line_costs_only_itself_and_is_kept() {
    let mut app = App::new(1);
    (0..3).for_each(|_| app.send());
    let (file, _, sent) = app.files();
    let text = std::fs::read_to_string(&sent).unwrap();
    let damaged = text.replacen("answer 3", "answer 3\"", 1);
    assert_ne!(text, damaged);
    // And the last one was cut short, by a disk that was full for a moment.
    std::fs::write(&sent, &damaged[..damaged.len() - 9]).unwrap();
    app.bob.events.lock().unwrap().clear();
    journal::append_sent(&file, &journal::Sent::message(None, &message(9, true))).unwrap();
    let damaged = std::fs::read(&sent).unwrap();
    app.restart();
    assert_eq!(bodies(&app.here()), ["from the older app 9", "message 1", "answer 2"]);
    assert_eq!(std::fs::read(file.with_extension("damaged-1")).unwrap(), damaged);
    assert_eq!(notices(&app.bob).len(), 1);
    assert!(!sent.exists());
}

/// An older version ran for a while and wrote to the conversation, all without what was sent.
#[test]
fn back_from_an_older_version_everything_is_in_its_place() {
    let mut app = App::new(1);
    app.send();
    app.arrive();
    app.send();
    app.confirm();
    let here = app.here();
    older_app(&app.bob.dir, |conv| {
        assert_eq!(bodies(&conv.data), ["message 1", "message 3"], "they aren't seen meanwhile");
        conv.insert(message(1, true));
        conv.receive(message(2, false));
    });
    older_app(&app.bob.dir, |conv| _ = conv.insert(message(3, true)));
    app.restart();
    let back = app.here();
    assert_eq!(back.messages[..4], here.messages);
    assert_eq!(back.messages[4..].iter().map(|m| m.id[0]).collect::<Vec<_>>(), [1, 2, 3]);

    // The message one came after may be gone by then. The time says where it goes.
    app.send();
    older_app(&app.bob.dir, |conv| {
        conv.data.messages.retain(|m| m.id != [3; 16]);
        conv.insert(DmMessage { sent_at: now() + 60, ..message(4, true) });
    });
    app.restart();
    let end = bodies(&app.here())[5..].join(", ");
    assert_eq!(end, "from the older app 2, answer 5, from the older app 4");

    // Also in a conversation that began with it.
    let mut app = App::new(1);
    app.bob.dms.inner.lock().unwrap().conversations.get_mut(&app.peer()).unwrap().data.messages.clear();
    app.rename();
    app.send();
    older_app(&app.bob.dir, |conv| _ = conv.receive(message(1, false)));
    app.restart();
    assert_eq!(bodies(&app.here()), ["answer 3", "from the older app 1"]);
}

/// Nothing keeps someone from starting the app twice. Neither writes over what the other did.
#[test]
fn two_apps_on_the_same_files_keep_each_others_messages() {
    for seed in 1..=20 {
        let mut pick = random(seed);
        let mut one = App::new(2);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let dms = Dms::load(one.bob.dir.clone(), Arc::new(|_| {}));
        dms.connected(1, 1, &server_info(), &[info(&one.bob.identity, 3)], tx, &one.bob.identity);
        let identity = Identity::parse(&one.bob.identity.to_file_string(), "bob").unwrap();
        let bob = Side { identity, dms, events: Arc::default(), dir: one.bob.dir.clone() };
        let alice = Identity::parse(&one.alice.to_file_string(), "alice").unwrap();
        let mut two = App { bob, alice, rx, next: 1000 };
        two.lengthen();
        for _ in 0..40 {
            let app = if pick(2) == 0 { &mut one } else { &mut two };
            match pick(8) {
                0..=2 => app.send(),
                3 => app.confirm(),
                4 => app.arrive(),
                5 => app.read(),
                6 => app.rename(),
                _ => app.fold(),
            }
        }
        for _ in 0..2 {
            let together = one.on_disk();
            let ids: HashSet<MessageId> = together.messages.iter().map(|m| m.id).collect();
            assert_eq!(ids.len(), together.messages.len(), "seed {seed}: one is there twice");
            for app in [&one, &two] {
                let here = app.here().messages;
                let mut there = together.messages.iter();
                assert!(here.iter().all(|m| there.any(|t| t.id == m.id)), "seed {seed}: missing, or in another order");
            }
            // And again once both have folded in what they had, as when quitting.
            one.bob.dms.fold(Duration::ZERO);
            two.bob.dms.fold(Duration::ZERO);
        }
    }
}

#[test]
fn what_was_sent_is_set_aside_with_a_damaged_conversation() {
    let mut app = App::new(1);
    app.send();
    app.arrive();
    let (file, _, sent) = app.files();
    let before = std::fs::read(&sent).unwrap();
    std::fs::write(&file, "not a conversation").unwrap();
    app.bob.dms = restarted(&app.bob);
    app.rx = connect(&app.bob.dms, &app.bob.identity);
    assert_eq!(std::fs::read(&sent).unwrap(), before, "left alone until something has to be written");
    app.arrive();
    app.arrive();
    assert_eq!(bodies(&app.here()), ["message 4", "message 5"]);
    assert_eq!(app.on_disk(), app.here());
    assert_eq!(std::fs::read(file.with_extension("damaged-3")).unwrap(), before);
    assert_eq!(notices(&app.bob).len(), 1);
}

/// Not being able to read the file isn't the same as there being nothing in it.
#[test]
fn what_was_sent_is_kept_while_it_cant_be_read() {
    let long = || {
        let mut app = App::new(1);
        app.send();
        app.arrive();
        app.send();
        let (file, _, sent) = app.files();
        let before = std::fs::read(&sent).unwrap();
        (app, file, sent, before)
    };
    let ids = |c: &Conversation| c.messages.iter().map(|m| m.id).collect::<Vec<_>>();
    let fold = |app: &mut App| _ = app.bob.dms.fold(Duration::ZERO);

    // As long as nothing has to be written, it's left where it is, and is back once it can be read.
    let ways: [fn(&mut App); 4] = [
        |_| {},
        fold,
        |app| app.bob.dms.retry(&app.bob.identity),
        |app| app.bob.dms.switch(app.bob.dir.join("another")),
    ];
    for (n, way) in ways.iter().enumerate() {
        let (mut app, _, sent, before) = long();
        let first = app.here();
        block(&sent);
        app.restart();
        assert_eq!(bodies(&app.here()), ["message 1", "message 3"]);
        way(&mut app);
        assert_eq!(std::fs::read(sent.join("held")).unwrap(), before, "{n}");
        unblock(&sent);
        app.restart();
        assert_eq!(app.here(), first, "{n}");
        assert!(!sent.exists(), "{n}: folded in at last");
    }

    let ways: [fn(&mut App); 6] = [App::arrive, App::send, App::confirm, App::read, App::rename, fold];
    for (n, way) in ways.iter().enumerate() {
        // Only for a moment: it's read before anything is written.
        let (mut app, _, sent, _) = long();
        let first = app.here();
        block(&sent);
        app.restart();
        unblock(&sent);
        app.bob.events.lock().unwrap().clear();
        way(&mut app);
        app.restart();
        assert!(ids(&app.here()).starts_with(&ids(&first)), "{n}");
        assert!(notices(&app.bob).is_empty(), "{n}");

        // For good: it's set aside, after the journal and with a notice, before anything is written.
        let (mut app, file, sent, before) = long();
        block(&sent);
        app.restart();
        app.bob.events.lock().unwrap().clear();
        way(&mut app);
        app.send();
        assert_eq!(std::fs::read(file.with_extension("damaged-2").join("held")).unwrap(), before, "{n}");
        assert_eq!(notices(&app.bob).len(), 1, "{n}");
        assert_eq!(app.on_disk(), app.here(), "{n}");

        // While the app runs, which has it all in memory.
        let (mut app, file, sent, before) = long();
        block(&sent);
        way(&mut app);
        fold(&mut app);
        app.send();
        app.send();
        assert_eq!(std::fs::read(file.with_extension("damaged-2").join("held")).unwrap(), before, "{n}");
        assert_eq!(app.on_disk(), app.here(), "{n}");
    }
}

/// Sending, a server that confirms at once, someone writing back and the folding, all on threads of
/// their own.
#[test]
fn threads_dont_get_in_each_others_way() {
    let App { bob, alice, mut rx, .. } = App::new(2);
    let peer = alice.uid().to_string();
    let done = std::sync::atomic::AtomicBool::new(false);
    let ordering = std::sync::atomic::Ordering::SeqCst;
    const EACH: u32 = 150;
    std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(ordering) {
                bob.dms.fold(Duration::ZERO);
            }
        });
        s.spawn(|| {
            for n in 0..EACH {
                let dm = dm_from(&alice, &bob.identity, 5000 + n, &format!("message {n}"));
                bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
            }
        });
        s.spawn(|| {
            for n in 0..EACH {
                let body = format!("answer {n}");
                bob.dms.command(DmCommand::Send { peer: peer.clone(), body, reply: None }, &bob.identity);
            }
        });
        let mut confirmed = 0;
        while confirmed < EACH {
            if let Ok(ClientMsg::SendDm { sealed, .. }) = rx.try_recv() {
                bob.dms.observe(1, ServerMsg::DmStored { to: peer.clone(), nonce: sealed.nonce }, &bob.identity);
                confirmed += 1;
            }
        }
        done.store(true, ordering);
    });
    let here = conversation(&bob, &alice);
    assert_eq!(here.messages.len(), 2 + 2 * EACH as usize);
    let mut ui = Ui::default();
    ui.hear(std::mem::take(&mut *bob.events.lock().unwrap()));
    assert_eq!(ui.conversations[&peer], here);
    assert_eq!(reloaded(&bob, &alice), here);
}

/// Older messages of a flood are dropped, which the lines beside the file can't say. None come back.
#[test]
fn what_a_flood_pushed_out_stays_out() {
    let mut app = App::new(1);
    app.send();
    let body = "x".repeat(MAX_TEXT_LEN);
    let sent = UNANSWERED_BUDGET / (MESSAGE_OVERHEAD + MAX_TEXT_LEN) + 20;
    for n in 0..sent as u32 {
        let dm = dm_from(&app.alice, &app.bob.identity, 100 + n, &body);
        app.bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &app.bob.identity);
    }
    assert!(app.here().messages.len() < sent);
    app.send();
    app.arrive();
    app.send();
    let mut ui = Ui::default();
    ui.hear(std::mem::take(&mut *app.bob.events.lock().unwrap()));
    assert_eq!(ui.conversations[&app.peer()], app.here());
    assert_eq!(app.on_disk(), app.here());
}
