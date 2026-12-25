//! End-to-end check of signing in with the provider of a running server that has one (`[oidc]` in
//! its config.toml). You do the part in the browser.
//!
//! ```text
//! cargo run -p fireside-core --example sign_in -- "<invite link>" <scratch dir>       # signs in
//! cargo run -p fireside-core --example sign_in -- "<invite link>" <scratch dir> out   # signs out
//! cargo run -p fireside-core --example sign_in -- "<invite link>" <scratch dir> backup
//! cargo run -p fireside-core --example sign_in -- "<invite link>" <another dir> restore <code>
//! ```
//!
//! `backup` has the server keep the identity and prints its recovery code. `restore` then signs in
//! as somebody new, is told of that identity, and carries on as it with the same sign-in.
//!
//! Prints the link to open, and once you're back, who you are on the server and your roles there.
//! It works on servers that need it as well, which only let you in with what the browser brings.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use fireside_core::backup::{Backup, RecoveryCode};
use fireside_core::sign_in::Answer;
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::sign_in::{Code, Found};
use fireside_proto::{ClientMsg, RejectReason, Role, ServerMsg, UserInfo};

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    invite: invite::Invite,
}

impl Client {
    fn connect(&self) {
        self.core.send(Command::Connect {
            server: 1,
            address: self.invite.address.clone(),
            fingerprint: self.invite.fingerprint.clone(),
            privilege_key: None,
        });
    }

    fn send(&self, msg: ClientMsg) {
        self.core.send(Command::Send { server: 1, msg });
    }

    fn next(&self, end: Instant) -> anyhow::Result<ServerEvent> {
        loop {
            let event = self.rx.recv_timeout(end.saturating_duration_since(Instant::now())).context("timed out")?;
            if let Event::Server { event, .. } = event {
                return Ok(event);
            }
        }
    }
}

impl Client {
    /// Opens what the account has with the recovery code, and connects as that, handing in the same
    /// sign-in. Returns who that is.
    fn come_back(&self, found: &[Found], recovery: Option<&str>, code: &str) -> anyhow::Result<String> {
        let names: Vec<&str> = found.iter().map(|f| f.nickname.as_str()).collect();
        println!("the account has {names:?} here");
        let recovery = RecoveryCode::parse(recovery.context("no recovery code was given")?)?;
        let open = |f: &Found| Backup::from_bytes(&f.backup).and_then(|b| b.open(&recovery)).map(|i| (i, f.clone()));
        let (identity, from) = found.iter().find_map(|f| open(f).ok()).context("the code opens none of them")?;
        let uid = identity.uid().to_string();
        println!("opened {uid}");
        let (avatar, profile) = (from.avatar, from.profile);
        self.core.send(Command::RestoreIdentity { text: identity.to_file_string(), avatar, profile });
        self.core.send(Command::SwitchIdentity { uid: uid.clone() });
        let code = Code { code: code.to_owned(), as_new: false };
        self.core.send(Command::UseSignInCode { server: 1, code });
        self.connect();
        Ok(uid)
    }
}

/// The names of `uid`'s roles, of all of them.
fn named(roles: &[Role], held: &[i64]) -> Vec<String> {
    roles.iter().filter(|r| held.contains(&r.id)).map(|r| r.name.clone()).collect()
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let link = args.next().context("usage: sign_in <invite> <scratch dir> [out]")?;
    let paths = store::Paths { dir: PathBuf::from(args.next().context("a scratch directory is needed")?) };
    let (what, recovery) = (args.next().unwrap_or_default(), args.next());
    let out = what == "out";
    let mut identity = store::load_or_create_identity(&paths.identity())?;
    identity.nickname = "sign-in check".into();
    let me_now = identity.clone();
    let mut uid = identity.uid().to_string();
    println!("I'm {uid}");
    let (tx, rx) = mpsc::channel();
    let config = fireside_core::CoreConfig {
        identity,
        paths,
        auto_update_check: false,
        self_mute: true,
        self_deaf: false,
        audio: Default::default(),
    };
    let core = fireside_core::start(config, move |e| drop(tx.send(e)));
    let c = Client { core, rx, invite: invite::parse(&link).map_err(anyhow::Error::msg)? };
    c.connect();

    let end = Instant::now() + Duration::from_secs(10 * 60);
    let (mut online, mut asked) = (false, false);
    let (mut code, mut stored) = (String::new(), None);
    let mut roles: Vec<Role> = Vec::new();
    let mut me: Option<UserInfo> = None;
    loop {
        match c.next(end)? {
            ServerEvent::Connected { roles: all, users, version, .. } => {
                println!("connected (protocol {version})");
                (online, roles) = (true, all);
                me = users.into_iter().find(|u| u.uid == uid);
            }
            ServerEvent::Rejected(RejectReason::SignInRequired { provider, url }) => {
                println!("the server wants a sign-in with {provider} first");
                anyhow::ensure!(!asked, "the code wasn't accepted");
                asked = true;
                c.core.send(Command::BeginSignIn { server: 1, url });
            }
            ServerEvent::Rejected(RejectReason::IdentityFound { found, .. }) => {
                uid = c.come_back(&found, recovery.as_deref(), &code)?;
                online = false;
            }
            ServerEvent::Message(ServerMsg::IdentityFound { found }) => {
                uid = c.come_back(&found, recovery.as_deref(), &code)?;
                online = false;
            }
            ServerEvent::Message(ServerMsg::Error { message }) => bail!("the server says: {message}"),
            ServerEvent::Rejected(why) => bail!("rejected: {why}"),
            ServerEvent::Disconnected { reason } if online => bail!("disconnected: {reason}"),
            ServerEvent::SignInReady { url } => println!("open this in your browser:\n{url}"),
            ServerEvent::SignInBack(Answer::Code(back)) => {
                println!("the browser is back with a code");
                code.clone_from(&back);
                let code = Code { code: back, as_new: false };
                if online {
                    c.send(ClientMsg::FinishSignIn(code));
                } else {
                    c.core.send(Command::UseSignInCode { server: 1, code });
                    c.connect();
                }
            }
            ServerEvent::SignInBack(answer) => bail!("the browser is back without one: {answer:?}"),
            ServerEvent::Message(ServerMsg::MemberUpdated(member)) if member.uid == uid => {
                if let Some(me) = &mut me {
                    me.roles = member.roles;
                }
            }
            ServerEvent::Message(ServerMsg::SignInStarted { url }) => {
                c.core.send(Command::BeginSignIn { server: 1, url });
            }
            ServerEvent::Message(ServerMsg::SignInFailed { message }) => bail!("failed: {message}"),
            ServerEvent::Message(ServerMsg::BackupRefused { message }) => bail!("backup refused: {message}"),
            ServerEvent::Message(ServerMsg::SignedOut { url }) => {
                println!("signed out here. Open this to sign out there:\n{url}");
                return Ok(());
            }
            ServerEvent::Message(ServerMsg::SignIn(state)) => match &state.account {
                Some(name) => {
                    let held = me.as_ref().map(|m| named(&roles, &m.roles)).unwrap_or_default();
                    println!("signed in with {} as {name:?}; roles here: {held:?}", state.provider);
                    if what == "backup" {
                        match (&stored, &state.backup) {
                            (Some(ours), Some(theirs)) if ours == theirs => {
                                println!("the server keeps the sealed copy: {} bytes", theirs.len());
                                return Ok(());
                            }
                            (Some(_), _) => bail!("the server didn't keep the sealed copy"),
                            (None, _) => {}
                        }
                        let recovery = RecoveryCode::generate()?;
                        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
                        let backup = Backup::seal(&me_now, &recovery, now as i64)?.as_bytes().to_vec();
                        println!("recovery code: {}", *recovery.text());
                        stored = Some(backup.clone());
                        c.send(ClientMsg::StoreBackup { backup });
                        continue;
                    }
                    if !out {
                        return Ok(());
                    }
                    asked = true;
                    c.send(ClientMsg::SignOut);
                }
                None if out && !asked => bail!("not signed in"),
                None if !asked => {
                    println!("{} is offered (required: {})", state.provider, state.required);
                    asked = true;
                    c.send(ClientMsg::StartSignIn);
                }
                None => {
                    let held = me.as_ref().map(|m| named(&roles, &m.roles)).unwrap_or_default();
                    println!("not signed in; roles here: {held:?}");
                }
            },
            _ => {}
        }
    }
}
