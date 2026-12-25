//! Signing in with an account at a server's provider (see [`fireside_proto::sign_in`]). The person
//! does it in their browser: this asks the server for a link, has the core wait for the browser to
//! come back, and hands in what it brought. Links are only ever opened because someone asked, not
//! because a server sent one. Drawing lives in `ui/sign_in.rs`.

use fireside_core::sign_in::{Answer, safe};
use fireside_core::{Command, ServerEvent};
use fireside_proto::sign_in::{Code, SignIn as Offer};
use fireside_proto::{ClientMsg, RejectReason, ServerMsg};
use rune::Tx;

use crate::state::{Page, ServerTab, State, Status};

/// How signing in stands on one server.
#[derive(Debug, Default)]
pub struct SignIn {
    /// What the server offers, and who you're signed in as. Known while connected.
    pub offer: Option<Offer>,
    /// It didn't let you in for want of signing in with this provider.
    pub needed: Option<String>,
    pub step: Step,
    /// Why the last try didn't work.
    pub error: Option<String>,
    /// What the browser came back with, until the server has answered it.
    code: Option<Code>,
    /// Why the server wouldn't keep a sealed copy of your identity (see [`crate::recovery`]).
    pub backup_refused: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    #[default]
    Idle,
    /// Waiting for a link from the server.
    Asking,
    /// Waiting for you to come back.
    InBrowser,
    /// The server has the code.
    Finishing,
    SigningOut,
}

impl SignIn {
    /// Who you'd sign in with.
    pub fn provider(&self) -> Option<&str> {
        self.offer.as_ref().map(|o| o.provider.as_str()).or(self.needed.as_deref())
    }

    /// The name on the account you're signed in with. May be empty.
    pub fn account(&self) -> Option<&str> {
        self.offer.as_ref()?.account.as_deref()
    }
}

/// What went wrong, for `provider`'s name.
fn problem(answer: &Answer, provider: &str) -> Option<String> {
    Some(match answer {
        Answer::Code(_) => return None,
        Answer::Denied => format!("{provider} didn't let you in. You may have cancelled, or have no access."),
        Answer::Failed => format!("Signing in with {provider} didn't work. Try again."),
        Answer::TimedOut => "Your browser didn't come back in time. Try again.".to_owned(),
        Answer::Elsewhere(site) => format!("In a browser, you can only sign in to this server at {site}"),
    })
}

impl State {
    /// Asks the server for a link to sign in with. It's opened once it's here.
    pub fn start_sign_in(&mut self, server: u64) {
        let Some(index) = self.servers.iter().position(|s| s.bookmark.id == server) else { return };
        let s = &mut self.servers[index];
        if s.sign_in.step != Step::Idle {
            return;
        }
        s.sign_in.error = None;
        s.sign_in.step = Step::Asking;
        if s.status == Status::Online {
            self.command(Command::Send { server, msg: ClientMsg::StartSignIn });
        } else {
            // A server that needs it sends a link along when it turns you away.
            self.connect(index);
        }
    }

    /// Stops waiting for the browser.
    pub fn cancel_sign_in(&mut self, server: u64) {
        let Some(s) = self.servers.iter_mut().find(|s| s.bookmark.id == server) else { return };
        if s.sign_in.step == Step::InBrowser {
            s.sign_in.step = Step::Idle;
            self.command(Command::CancelSignIn { server });
        }
    }

    pub fn sign_out(&mut self, server: u64) {
        let Some(s) = self.servers.iter_mut().find(|s| s.bookmark.id == server) else { return };
        if s.sign_in.step == Step::Idle && s.sign_in.account().is_some() {
            s.sign_in.error = None;
            s.sign_in.step = Step::SigningOut;
            self.command(Command::Send { server, msg: ClientMsg::SignOut });
        }
    }

    /// The page was loaded with this in its address: the browser is back at the server's site.
    /// Call before [`State::connect_all`].
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn returned_from_sign_in(&mut self, host: &str, answer: Answer) {
        if let Some(i) = self.servers.iter().position(|s| s.bookmark.address.eq_ignore_ascii_case(host)) {
            self.sign_in_answered(i, answer, false);
        }
    }

    /// Takes back the invite keys kept while signing in was on another page, whether or not that
    /// worked. Call before [`State::connect_all`].
    #[cfg(target_arch = "wasm32")]
    pub fn take_kept_keys(&mut self) {
        for s in &mut self.servers {
            if let Some(key) = kept_key::take(s.bookmark.id) {
                s.pending_key = Some(key);
            }
        }
    }

    fn sign_in_answered(&mut self, index: usize, answer: Answer, connect: bool) {
        let s = &self.servers[index];
        if let Some(why) = problem(&answer, s.sign_in.provider().unwrap_or("the server's provider")) {
            return self.sign_in_failed(index, why);
        }
        let Answer::Code(code) = answer else { return };
        self.hand_in(index, Code { code, as_new: false }, connect);
    }

    /// Gives the server what the browser came back with.
    pub fn hand_in(&mut self, index: usize, code: Code, connect: bool) {
        let s = &mut self.servers[index];
        let server = s.bookmark.id;
        s.sign_in.step = Step::Finishing;
        s.sign_in.code = Some(code.clone());
        if s.status == Status::Online {
            self.command(Command::Send { server, msg: ClientMsg::FinishSignIn(code) });
        } else {
            self.command(Command::UseSignInCode { server, code });
            if connect {
                self.connect(index);
            }
        }
    }

    /// Says `why` where you're looking.
    fn sign_in_failed(&mut self, index: usize, why: String) {
        let s = &mut self.servers[index];
        s.sign_in.step = Step::Idle;
        let shown = self.selected == Some(index)
            && match self.page {
                Page::Server => s.sign_in.needed.is_some() && s.removed.is_none(),
                Page::ServerSettings(ServerTab::Local) => s.sign_in.offer.is_some(),
                _ => false,
            };
        if !shown {
            self.error = Some(format!("{}: {why}", s.bookmark.name));
        }
        s.sign_in.error = Some(why);
    }

    /// Before a server event is applied.
    pub fn sign_in_event(&mut self, index: usize, event: &ServerEvent) {
        let server = self.servers[index].bookmark.id;
        let sign_in = &mut self.servers[index].sign_in;
        let step = sign_in.step;
        match event {
            ServerEvent::Connected { .. } => {
                (sign_in.offer, sign_in.needed, sign_in.backup_refused) = (None, None, None);
                // It let you in without. A code that was handed in is answered next.
                if step == Step::Asking {
                    sign_in.step = Step::Idle;
                }
            }
            ServerEvent::Rejected(RejectReason::SignInRequired { provider, url }) => {
                sign_in.offer = None;
                sign_in.needed = Some(provider.clone());
                match step {
                    Step::Asking => self.open_sign_in(index, url),
                    Step::Finishing => {
                        self.sign_in_failed(index, "That sign-in ran out or was already used. Try again.".to_owned())
                    }
                    _ => {}
                }
            }
            ServerEvent::Rejected(RejectReason::IdentityFound { provider, found }) => {
                sign_in.offer = None;
                sign_in.needed = Some(provider.clone());
                self.identity_found(index, found);
            }
            ServerEvent::Rejected(_) => {
                sign_in.needed = None;
                if step != Step::InBrowser {
                    sign_in.step = Step::Idle;
                }
            }
            ServerEvent::Disconnected { reason } => {
                sign_in.offer = None;
                let retries = self.servers[index].retry.tries_again(reason);
                let sign_in = &mut self.servers[index].sign_in;
                match step {
                    // It may not have got there. If it did, the server says so.
                    Step::Finishing if retries && sign_in.code.is_some() => {
                        let code = sign_in.code.clone().expect("just checked");
                        self.command(Command::UseSignInCode { server, code });
                    }
                    Step::Asking | Step::Finishing => {
                        self.sign_in_failed(index, format!("Couldn't reach the server to sign you in ({reason})."))
                    }
                    Step::SigningOut => sign_in.step = Step::Idle,
                    Step::Idle | Step::InBrowser => {}
                }
            }
            ServerEvent::Message(ServerMsg::SignIn(offer)) => {
                sign_in.offer = Some(offer.clone());
                let finished = step == Step::Finishing && offer.account.is_some();
                if finished {
                    sign_in.step = Step::Idle;
                    sign_in.error = None;
                }
                self.sync_backup(index);
                if finished {
                    self.suggest_recovery_code();
                }
            }
            ServerEvent::Message(ServerMsg::IdentityFound { found }) => self.identity_found(index, found),
            ServerEvent::Message(ServerMsg::BackupRefused { message }) => self.backup_refused(index, message),
            ServerEvent::Message(ServerMsg::SignInStarted { url }) if step == Step::Asking => {
                self.open_sign_in(index, url)
            }
            ServerEvent::Message(ServerMsg::SignInFailed { message }) => self.sign_in_failed(index, message.clone()),
            ServerEvent::Message(ServerMsg::SignedOut { url }) if step == Step::SigningOut => {
                sign_in.step = Step::Idle;
                if safe(url).is_some() {
                    self.sign_in_links.push((server, url.clone()));
                }
            }
            ServerEvent::SignInReady { url } if step == Step::InBrowser => {
                self.sign_in_links.push((server, url.clone()))
            }
            ServerEvent::SignInBack(answer) if step == Step::InBrowser => {
                self.sign_in_answered(index, answer.clone(), true)
            }
            _ => {}
        }
    }

    /// The account has other identities on this server: asks who to be.
    fn identity_found(&mut self, index: usize, found: &[fireside_proto::sign_in::Found]) {
        let s = &mut self.servers[index];
        // Only the answer to a code that was handed in.
        if s.sign_in.step != Step::Finishing {
            return;
        }
        s.sign_in.step = Step::Idle;
        if let Some(code) = s.sign_in.code.take() {
            let server = s.bookmark.id;
            self.ask_who_to_be(server, code.code, found.to_vec());
        }
    }

    /// Has the core get ready for the browser to come back.
    fn open_sign_in(&mut self, index: usize, url: &str) {
        let s = &mut self.servers[index];
        s.sign_in.step = Step::InBrowser;
        let server = s.bookmark.id;
        self.command(Command::BeginSignIn { server, url: url.to_owned() });
    }

    /// Opens what's ready to be. On the web that leaves this page, which the browser comes back to.
    pub fn open_sign_in_links(&mut self, tx: &mut Tx) {
        for (server, url) in std::mem::take(&mut self.sign_in_links) {
            #[cfg(target_arch = "wasm32")]
            if let Some(s) = self.servers.iter().find(|s| s.bookmark.id == server)
                && let Some(key) = &s.pending_key
            {
                kept_key::put(server, key);
            }
            let failed = move |s: &mut State| {
                s.cancel_sign_in(server);
                if let Some(i) = s.servers.iter().position(|s| s.bookmark.id == server) {
                    s.sign_in_failed(i, "Your browser couldn't be opened.".to_owned());
                }
            };
            let opened = tx.open_url_same_tab_redacted_then(&url, move |s: &mut State, result, _| {
                if result.is_err() {
                    failed(s);
                }
            });
            if opened.is_err() {
                failed(self);
            }
        }
    }
}

/// Signing in leaves the page, which starts afresh afterwards. An invite's key that hasn't got you in
/// yet waits in the tab's own storage meanwhile, which goes when the tab is closed.
#[cfg(target_arch = "wasm32")]
mod kept_key {
    fn storage() -> Option<web_sys::Storage> {
        web_sys::window()?.session_storage().ok()?
    }

    fn name(server: u64) -> String {
        format!("fireside:invite-key:{server}")
    }

    pub fn put(server: u64, key: &str) {
        if storage().and_then(|s| s.set_item(&name(server), key).ok()).is_none() {
            tracing::warn!("couldn't keep the invite's key while signing in");
        }
    }

    pub fn take(server: u64) -> Option<String> {
        let (storage, name) = (storage()?, name(server));
        let key = storage.get_item(&name).ok()??;
        let _ = storage.remove_item(&name);
        Some(key)
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::Event;
    use fireside_proto::PROTOCOL_VERSION;
    use rune::{Env, Runtime};

    use super::*;

    const URL: &str = "https://chat.example.com/auth/start?ticket=abc";

    struct World {
        rt: Runtime<State>,
        commands: Box<dyn FnMut() -> Vec<Command>>,
    }

    impl World {
        /// Looking at the demo server, connected to it.
        fn new() -> Self {
            let mut s = crate::offline_state();
            crate::demo(&mut s);
            s.servers[0].protocol = PROTOCOL_VERSION;
            let (core, mut commands) = fireside_core::CoreHandle::detached();
            s.core = Some(core);
            let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 900.0), Env::new(true, 1.0));
            rt.frame(0.0);
            Self { rt, commands: Box::new(move || std::iter::from_fn(|| commands.try_recv().ok()).collect()) }
        }

        fn event(&mut self, event: ServerEvent) {
            self.rt.update(|s, tx| {
                s.apply(Event::Server { server: 1, event });
                s.open_sign_in_links(tx);
            });
            self.rt.frame(1.0);
        }

        fn says(&mut self, msg: ServerMsg) {
            self.event(ServerEvent::Message(msg));
        }

        fn offers(&mut self, account: Option<&str>) {
            let account = account.map(str::to_owned);
            self.says(ServerMsg::SignIn(Offer { provider: "Example".into(), required: false, account, backup: None }));
        }

        /// Turned away for not having signed in.
        fn turned_away(&mut self) {
            let (provider, url) = ("Example".to_owned(), URL.to_owned());
            self.event(ServerEvent::Rejected(RejectReason::SignInRequired { provider, url }));
            self.event(ServerEvent::Disconnected { reason: "rejected: you need to sign in".into() });
        }

        fn click(&mut self, key: &str) {
            assert!(self.rt.find(key).is_some(), "{key} is shown");
            self.rt.click(key);
            self.rt.frame(1.0);
        }

        fn sign_in(&self) -> &SignIn {
            &self.rt.state.servers[0].sign_in
        }

        /// The commands about signing in, and connecting, since the last call.
        fn sent(&mut self) -> Vec<String> {
            let about = |c| match c {
                Command::Connect { .. } => Some("connect".to_owned()),
                Command::BeginSignIn { server: 1, url } => Some(format!("begin {url}")),
                Command::CancelSignIn { server: 1 } => Some("cancel".to_owned()),
                Command::UseSignInCode { server: 1, code } => Some(format!("use {}", code.code)),
                Command::Send { msg: ClientMsg::StartSignIn, .. } => Some("start".to_owned()),
                Command::Send { msg: ClientMsg::FinishSignIn(code), .. } => Some(format!("finish {}", code.code)),
                Command::Send { msg: ClientMsg::SignOut, .. } => Some("sign out".to_owned()),
                _ => None,
            };
            (self.commands)().into_iter().filter_map(about).collect()
        }
    }

    #[test]
    fn signing_in_while_connected() {
        let mut w = World::new();
        w.rt.update(|s, _| s.open_server_settings(ServerTab::Local));
        w.rt.frame(1.0);
        assert!(w.rt.find("sign-in/start").is_none(), "this server has no provider");
        w.offers(None);
        w.click("sign-in/start");
        assert_eq!(w.sent(), ["start"]);
        w.says(ServerMsg::SignInStarted { url: URL.into() });
        assert_eq!(w.sent(), [format!("begin {URL}")]);
        assert!(w.rt.take_url_requests().is_empty(), "not before someone listens");
        let ready = format!("{URL}&port=5");
        w.event(ServerEvent::SignInReady { url: ready.clone() });
        assert_eq!(w.rt.take_url_requests(), [ready]);
        assert!(w.rt.find("sign-in/cancel").is_some());
        w.event(ServerEvent::SignInBack(Answer::Code("c".into())));
        assert_eq!(w.sent(), ["finish c"]);
        w.offers(Some("Ash"));
        assert_eq!((w.sign_in().step, w.sign_in().account()), (Step::Idle, Some("Ash")));

        w.click("sign-in/out");
        assert_eq!(w.sent(), ["sign out"]);
        w.offers(None);
        w.says(ServerMsg::SignedOut { url: "https://chat.example.com/auth/sign-out?ticket=x".into() });
        assert_eq!(w.rt.take_url_requests().len(), 1, "the provider hears of it too");
        assert!(w.rt.find("sign-in/start").is_some());
    }

    #[test]
    fn a_server_that_needs_it_shows_that_instead_of_its_chat() {
        let mut w = World::new();
        // The last sign-in ran out: the server hangs up, and doesn't let you back in.
        w.event(ServerEvent::Disconnected { reason: "sign in again".into() });
        w.event(ServerEvent::Connecting);
        w.turned_away();
        assert!(w.rt.find("sidebar/reconnect").is_none(), "the page has the button");
        assert!(w.rt.find("sign-in").is_some() && w.sent().is_empty() && w.rt.take_url_requests().is_empty());
        assert_eq!(w.rt.state.servers[0].retry.seconds_left(0), None, "it's up to you");
        w.click("sign-in/start");
        assert_eq!(w.sent(), ["connect"], "for a link that hasn't run out");
        w.event(ServerEvent::Connecting);
        assert!(w.rt.find("sign-in").is_some());
        w.turned_away();
        assert_eq!(w.sent(), [format!("begin {URL}")]);
        w.event(ServerEvent::SignInReady { url: URL.into() });
        assert_eq!(w.rt.take_url_requests(), [URL]);
        w.event(ServerEvent::SignInBack(Answer::Code("c".into())));
        assert_eq!(w.sent(), ["use c", "connect"]);
        // The code was no good.
        w.turned_away();
        assert_eq!(w.sign_in().step, Step::Idle);
        assert!(w.rt.find("sign-in/error").is_some() && w.rt.state.error.is_none(), "said once");
    }

    #[test]
    fn links_nobody_asked_for_arent_opened() {
        let mut w = World::new();
        w.offers(None);
        w.says(ServerMsg::SignInStarted { url: URL.into() });
        w.says(ServerMsg::SignedOut { url: URL.into() });
        w.event(ServerEvent::SignInReady { url: URL.into() });
        w.event(ServerEvent::SignInBack(Answer::Code("c".into())));
        w.turned_away();
        assert!(w.sent().is_empty() && w.rt.take_url_requests().is_empty());
    }

    #[test]
    fn cancelling_stops_waiting() {
        let mut w = World::new();
        w.turned_away();
        w.click("sign-in/start");
        w.turned_away();
        w.sent();
        w.click("sign-in/cancel");
        assert_eq!(w.sent(), ["cancel"]);
        assert!(w.rt.find("sign-in/start").is_some());
        w.event(ServerEvent::SignInBack(Answer::Code("late".into())));
        assert!(w.sent().is_empty());
    }

    #[test]
    fn trouble_is_said_where_you_are() {
        let mut w = World::new();
        w.offers(None);
        w.rt.update(|s, _| s.start_sign_in(1));
        w.says(ServerMsg::SignInStarted { url: URL.into() });
        w.event(ServerEvent::SignInBack(Answer::Denied));
        let said = w.rt.state.error.take().expect("the chat has nowhere else for it");
        assert!(said.contains("Example didn't let you in"), "{said}");
        // The connection went before a link came.
        w.rt.update(|s, _| s.start_sign_in(1));
        w.event(ServerEvent::Disconnected { reason: "lost".into() });
        assert_eq!(w.sign_in().step, Step::Idle);
        assert!(w.rt.state.error.is_some());
    }

    #[test]
    fn a_code_outlasts_a_lost_connection() {
        let mut w = World::new();
        w.offers(None);
        w.rt.update(|s, _| s.hand_in(0, Code { code: "c".into(), as_new: true }, true));
        assert_eq!(w.sent(), ["finish c"]);
        for _ in 0..2 {
            w.event(ServerEvent::Disconnected { reason: "lost".into() });
            assert_eq!(w.sent(), ["use c"], "for the next try, which comes by itself");
            assert!(w.sign_in().code.as_ref().unwrap().as_new, "as was chosen");
            assert_eq!(w.sign_in().step, Step::Finishing);
            w.event(ServerEvent::Connecting);
        }
        assert!(w.rt.state.error.is_none());
        // Nothing is tried again after this.
        w.event(ServerEvent::Disconnected { reason: "disconnected".into() });
        assert_eq!(w.sign_in().step, Step::Idle);
        assert!(w.sent().is_empty() && w.rt.state.error.is_some());
    }

    #[test]
    fn signing_out_ends_even_if_there_was_nothing_to_end() {
        let mut w = World::new();
        w.offers(Some("Ash"));
        w.rt.update(|s, _| s.sign_out(1));
        assert_eq!(w.sign_in().step, Step::SigningOut);
        w.says(ServerMsg::SignedOut { url: String::new() });
        assert_eq!(w.sign_in().step, Step::Idle);
        assert!(w.rt.take_url_requests().is_empty());
    }

    #[test]
    fn a_page_loaded_with_a_code_connects_with_it() {
        let mut w = World::new();
        w.rt.update(|s, _| {
            s.servers[0].status = Status::Offline;
            let host = s.servers[0].bookmark.address.to_uppercase();
            s.returned_from_sign_in("elsewhere.example", Answer::Code("x".into()));
            s.returned_from_sign_in(&host, Answer::Code("c".into()));
            s.connect(0);
        });
        assert_eq!(w.sent(), ["use c", "connect"]);
        w.rt.update(|s, _| {
            let host = s.servers[0].bookmark.address.clone();
            s.servers[0].sign_in = Default::default();
            s.returned_from_sign_in(&host, Answer::Denied);
        });
        assert!(w.rt.state.error.is_some() && w.sent().is_empty());
    }
}
