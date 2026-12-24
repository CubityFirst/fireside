//! Signing in with an account at an OpenID Connect provider (`[oidc]` in config.toml; see
//! [`fireside_proto::sign_in`] for how it goes from the client's side).
//!
//! - [`oidc`]: the provider's side of it, up to a checked [`Account`].
//! - [`pages`]: the site's `/auth/` pages, which the person's browser goes through.
//! - [`store`]: who's signed in, in the database.
//! - [`backups`]: sealed copies of people's identities, to bring back on another device.
//!
//! What's here ties those together. An account is attached to the identity that asked for the link,
//! for `session_days`: the provider's tokens are only read once, and only the ID token is kept, to
//! sign out with. The account can give roles, which go when the sign-in does.

pub mod backups;
pub mod oidc;
pub mod pages;
pub mod store;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fireside_proto::{JoinMethod, Member, Permissions, Role, RoleId, ServerMsg, SessionId, sign_in};

use crate::Ctx;
use crate::config::Config;
use crate::conn::close_soon;
use crate::db::{admin_key_role, now};
use backups::HandedIn;
use oidc::{Account, Attempt, Provider};
use store::Outcome;

/// The client's credentials at the provider. The secret is only ever read from here: config.toml is
/// rewritten by the server and gets copied around.
const CLIENT_ID_VAR: &str = "FIRESIDE_OIDC_CLIENT_ID";
const CLIENT_SECRET_VAR: &str = "FIRESIDE_OIDC_CLIENT_SECRET";

/// How long someone has from asking for a link to handing in the code.
const LINK_LASTS: Duration = Duration::from_secs(10 * 60);
/// Links kept at once, in all and for one identity. Those that got the least far go first.
const MAX_LINKS: usize = 4096;
const MAX_LINKS_EACH: usize = 4;
/// How often sign-ins that ran out are ended.
const WATCH_EVERY: Duration = Duration::from_secs(30);

pub const LINK_EXPIRED: &str = "That sign-in ran out or was already used. Try again.";

pub struct SignIn {
    provider: Provider,
    /// What people know the provider as.
    name: String,
    required: bool,
    /// Seconds.
    lasts: i64,
    admins: bool,
    /// Role names by group.
    groups: BTreeMap<String, String>,
    /// The site's origin.
    site: String,
    links: Mutex<Vec<Link>>,
}

/// A link given to a client, and how far whoever opened it is.
struct Link {
    uid: String,
    ticket: String,
    made: Instant,
    stage: Stage,
}

enum Stage {
    /// To sign in. Not opened yet.
    Fresh,
    AtProvider {
        attempt: Attempt,
        /// The cookie of the browser that went there: only that one may come back.
        browser: String,
        /// Where the app that asked listens. `None` for the browser client.
        port: Option<u16>,
    },
    /// Signed in, for whoever has the code and the identity.
    Back { code: String, account: Account },
    /// To sign out with this ID token.
    Leaving { id_token: String },
}

impl Stage {
    /// How much would be lost with it. Anyone can ask for links, but each step past that takes a
    /// browser, and the last one an account.
    fn worth(&self) -> u8 {
        match self {
            Self::Fresh | Self::Leaving { .. } => 0,
            Self::AtProvider { .. } => 1,
            Self::Back { .. } => 2,
        }
    }
}

/// Makes room by dropping the link that's worth the least of those that `count`, the oldest of them.
fn drop_one(links: &mut Vec<Link>, count: impl Fn(&Link) -> bool) {
    let candidates = links.iter().enumerate().filter(|(_, l)| count(l));
    if let Some((at, _)) = candidates.min_by_key(|(_, l)| l.stage.worth()) {
        links.remove(at);
    }
}

impl Link {
    fn is_back_with(&self, code: &str) -> bool {
        matches!(&self.stage, Stage::Back { code: right, .. } if right == code) && self.made.elapsed() < LINK_LASTS
    }
}

/// 256 random bits, as text that can go in a URL.
fn random() -> String {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).expect("the system has randomness");
    URL_SAFE_NO_PAD.encode(raw)
}

impl SignIn {
    /// What `[oidc]` asks for, or `None` if it's off.
    pub fn from_config(config: &Config) -> anyhow::Result<Option<Self>> {
        let oidc = &config.oidc;
        if !oidc.enabled {
            return Ok(None);
        }
        ensure!(config.web.enabled, "[oidc] needs the server's site to sign people in on: turn [web] on too");
        let var = |name| std::env::var(name).ok().map(|v: String| v.trim().to_owned()).filter(|v| !v.is_empty());
        let id = var(CLIENT_ID_VAR).unwrap_or_else(|| oidc.client_id.trim().to_owned());
        ensure!(!id.is_empty(), "[oidc] is enabled but has no client_id: set it, or {CLIENT_ID_VAR}");
        let Some(secret) = var(CLIENT_SECRET_VAR) else {
            bail!(
                "[oidc] is enabled but {CLIENT_SECRET_VAR} isn't set. The client secret goes there, not in config.toml"
            )
        };
        Self::new(config, id, secret).map(Some)
    }

    pub fn new(config: &Config, client_id: String, client_secret: String) -> anyhow::Result<Self> {
        let oidc = &config.oidc;
        let site = match oidc.site_url.trim() {
            "" => format!("https://{}", config.web.domain.trim()),
            url => url.to_owned(),
        };
        let site = url::Url::parse(&site).context("[oidc] site_url isn't a URL")?;
        ensure!(oidc::is_safe(&site), "[oidc] site_url has to start with https:// (or be http://localhost)");
        // Just the origin: browsers send the cookie, and the provider compares the address, to the letter.
        let site = site.origin().ascii_serialization();
        let provider = Provider::new(&oidc.issuer, client_id, client_secret, &site).context("[oidc]")?;
        let name = match oidc.name.trim() {
            "" => url::Url::parse(provider.issuer())?.host_str().unwrap_or_default().to_owned(),
            name => name.to_owned(),
        };
        Ok(Self {
            provider,
            name,
            required: oidc.required,
            lasts: i64::from(oidc.session_days.max(1)) * 86_400,
            admins: oidc.admins,
            groups: oidc.groups.clone(),
            site,
            links: Default::default(),
        })
    }

    /// What people know the provider as.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn required(&self) -> bool {
        self.required
    }

    /// For the log at startup.
    pub fn describe(&self) -> String {
        let who = if self.required { "everyone has to" } else { "people can" };
        format!("{who} sign in with {}; its callback URL for this server is {}", self.name, self.provider.redirect())
    }

    /// A link for `uid`'s browser, on the page `path`.
    fn link(&self, uid: &str, path: &str, stage: Stage) -> String {
        let ticket = random();
        let mut links = self.links.lock().unwrap();
        links.retain(|l| l.made.elapsed() < LINK_LASTS);
        if links.iter().filter(|l| l.uid == uid).count() >= MAX_LINKS_EACH {
            drop_one(&mut links, |l| l.uid == uid);
        }
        if links.len() >= MAX_LINKS {
            drop_one(&mut links, |_| true);
        }
        links.push(Link { uid: uid.to_owned(), ticket: ticket.clone(), made: Instant::now(), stage });
        format!("{}{path}?ticket={ticket}", self.site)
    }

    /// A link for `uid` to sign in with.
    pub fn start(&self, uid: &str) -> String {
        self.link(uid, pages::START, Stage::Fresh)
    }

    /// The account someone came back from the provider with, and the identity that asked for the
    /// link. The code stays good.
    fn answered(&self, code: &str) -> Option<(String, Account)> {
        let links = self.links.lock().unwrap();
        links.iter().find(|l| l.is_back_with(code)).and_then(|l| match &l.stage {
            Stage::Back { account, .. } => Some((l.uid.clone(), account.clone())),
            _ => None,
        })
    }

    /// Gives whoever has `code` time to decide what to do with it.
    fn extend(&self, code: &str) {
        if let Some(link) = self.links.lock().unwrap().iter_mut().find(|l| l.is_back_with(code)) {
            link.made = Instant::now();
        }
    }

    /// The account someone came back from the provider with. Good once.
    fn take(&self, code: &str) -> Option<Account> {
        let mut links = self.links.lock().unwrap();
        let at = links.iter().position(|l| l.is_back_with(code))?;
        match links.remove(at).stage {
            Stage::Back { account, .. } => Some(account),
            _ => None,
        }
    }

    /// The roles someone with these claims gets. Groups nobody listed, and roles that aren't there,
    /// give nothing.
    fn roles_for(&self, roles: &[Role], admin: bool, groups: &[String]) -> Vec<RoleId> {
        let mut out: Vec<RoleId> = Vec::new();
        if admin && self.admins {
            out.extend(admin_key_role(roles, None).map(|r| r.id));
        }
        out.extend(groups.iter().filter_map(|g| self.groups.get(g)).filter_map(|name| find_role(roles, name)));
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// The highest-ranked role called `name`.
fn find_role(roles: &[Role], name: &str) -> Option<RoleId> {
    let name = name.trim().to_lowercase();
    let mut named: Vec<&Role> = roles.iter().filter(|r| !r.is_everyone() && r.name.to_lowercase() == name).collect();
    named.sort_by_key(|r| r.position);
    named.last().map(|r| r.id)
}

impl Ctx {
    /// Brings stored sign-ins in line with the settings, before anyone connects: with sign-in off,
    /// or another provider, or a group that no longer gives a role, that role goes. New ones come
    /// with the next sign-in.
    pub async fn settle_sign_ins(&self) -> anyhow::Result<()> {
        let sign_in = self.sign_in.as_ref();
        for uid in self.db.lapsed_sign_ins(sign_in.map(|s| s.provider.issuer())).await? {
            self.db.end_sign_in(&uid).await?;
        }
        let Some(sign_in) = sign_in else { return Ok(()) };
        let roles = self.roles();
        for (group, role) in sign_in.groups.iter().filter(|(_, role)| find_role(&roles, role).is_none()) {
            tracing::warn!("[oidc.groups] gives '{group}' the role '{role}', but there's no such role");
        }
        for person in self.db.all_signed_in(sign_in.provider.issuer()).await? {
            let keep = sign_in.roles_for(&roles, person.admin, &person.groups);
            self.db.limit_sign_in_roles(&person.uid, &keep).await?;
        }
        Ok(())
    }

    /// The sign-in `uid` has to do before it may be here, if it has to.
    pub async fn sign_in_needed(&self, uid: &str) -> anyhow::Result<Option<&SignIn>> {
        let Some(sign_in) = self.sign_in.as_ref().filter(|s| s.required) else { return Ok(None) };
        Ok(self.db.signed_in(uid, sign_in.provider.issuer()).await?.is_none().then_some(sign_in))
    }

    /// How signing in stands for `uid`, if it's offered.
    pub async fn sign_in_state(&self, uid: &str) -> anyhow::Result<Option<sign_in::SignIn>> {
        let Some(s) = &self.sign_in else { return Ok(None) };
        let account = self.db.signed_in(uid, s.provider.issuer()).await?;
        let backup = if account.is_some() { self.db.backup(uid).await? } else { None };
        let account = account.map(|a| a.name);
        Ok(Some(sign_in::SignIn { provider: s.name.clone(), required: s.required, account, backup }))
    }

    /// Ties `account` to `uid`, with the roles it gives. Call with `role_lock` held.
    pub async fn attach_account(&self, uid: &str, account: &Account) -> anyhow::Result<Outcome> {
        let sign_in = self.sign_in.as_ref().context("sign-in is off")?;
        let roles = sign_in.roles_for(&self.roles(), account.admin, &account.groups);
        let issuer = sign_in.provider.issuer();
        let outcome = self.db.sign_in(uid, issuer, account, &roles, now() + sign_in.lasts).await?;
        match &outcome {
            Outcome::SignedIn { .. } => {
                tracing::info!(%uid, sub = %account.sub, ?roles, "signed in with {}", sign_in.name)
            }
            Outcome::Banned(_) => tracing::info!(%uid, sub = %account.sub, "sign-in refused: the account is banned"),
        }
        Ok(outcome)
    }

    /// `ClientMsg::FinishSignIn` from a connected session. Returns what to tell it, unless that
    /// was all its identity's sessions.
    pub async fn finish_sign_in(
        &self,
        session: SessionId,
        uid: &str,
        code: &sign_in::Code,
    ) -> anyhow::Result<Option<ServerMsg>> {
        let failed = |message: String| Ok(Some(ServerMsg::SignInFailed { message }));
        if self.sign_in.is_none() {
            return failed(NOT_OFFERED.to_owned());
        }
        let account = match self.redeem(uid, code).await? {
            None => return failed(LINK_EXPIRED.to_owned()),
            Some(HandedIn::Found(found)) => return Ok(Some(ServerMsg::IdentityFound { found })),
            Some(HandedIn::Account(account)) => account,
        };
        let _guard = self.role_lock.lock().await;
        // Kicked or banned meanwhile.
        if self.hub.user(session).is_none() {
            return Ok(None);
        }
        match self.attach_account(uid, &account).await? {
            Outcome::Banned(reason) => return failed(banned(&reason)),
            Outcome::SignedIn { roles: true } => self.sign_in_changed_roles(uid).await?,
            Outcome::SignedIn { roles: false } => {}
        }
        self.tell_sign_in(uid).await?;
        Ok(None)
    }

    /// Signs `uid` out. Returns a link for signing out at the provider, if they were signed in.
    pub async fn sign_out(&self, uid: &str) -> anyhow::Result<Option<String>> {
        let Some(sign_in) = &self.sign_in else { return Ok(None) };
        let _guard = self.role_lock.lock().await;
        let id_token = self.end_sign_in(uid).await?;
        Ok(id_token.map(|id_token| sign_in.link(uid, pages::SIGN_OUT, Stage::Leaving { id_token })))
    }

    /// Ends `uid`'s sign-in, if they have one, and tells everyone it concerns.
    async fn end_sign_in(&self, uid: &str) -> anyhow::Result<Option<String>> {
        let before = self.db.member_roles(uid).await?;
        let id_token = self.db.end_sign_in(uid).await?;
        if id_token.is_some() {
            tracing::info!(%uid, "signed out");
            if self.db.member_roles(uid).await? != before {
                self.sign_in_changed_roles(uid).await?;
            }
            self.tell_sign_in(uid).await?;
        }
        Ok(id_token)
    }

    async fn tell_sign_in(&self, uid: &str) -> anyhow::Result<()> {
        if let Some(state) = self.sign_in_state(uid).await? {
            self.hub.send_each(Some(uid), |_| ServerMsg::SignIn(state.clone()));
        }
        Ok(())
    }

    /// Puts `uid`'s roles as they're stored into effect on all their devices, and tells everyone.
    async fn sign_in_changed_roles(&self, uid: &str) -> anyhow::Result<()> {
        let held = self.db.member_roles(uid).await?;
        let live = self.hub.update_identity(uid, |u| u.roles.clone_from(&held));
        // Out of a voice channel they may no longer be in right away, not after the awaits below.
        self.enforce_voice();
        if let Some(mut member) = self.db.member(uid).await? {
            // Everyone hears this, so not for someone invisible.
            if self.hub.seen_online(uid) {
                member.last_seen = now();
            }
            let roles = self.roles();
            self.hub.send_each(None, |u| {
                let may = u.permissions(&roles).has(Permissions::ASSIGN_ROLES);
                let joined_via = if may { member.joined_via.clone() } else { JoinMethod::Unknown };
                ServerMsg::MemberUpdated(Member { joined_via, ..member.clone() })
            });
        }
        if !live.is_empty() {
            self.resend_channels(Some(uid)).await;
        }
        Ok(())
    }

    /// Ends every session of `uid`, which has to sign in before it may come back.
    pub fn send_to_sign_in(&self, uid: &str) {
        for s in self.hub.sessions_of(uid) {
            // The app connects again and is told what to do. IRC has to be told in words.
            if s.conn.is_none() {
                let reason = "Sign in to this server again in the Fireside app".to_owned();
                let _ = s.tx.send(ServerMsg::Kicked { reason, banned: false });
            }
            self.hub.remove(s.session);
            self.video.moved(self, s.session, None);
            close_soon(s.conn, b"sign in again");
        }
    }

    /// Ends sign-ins that ran out, and the sessions of whoever may not be here without one.
    async fn check_sign_ins(&self) -> anyhow::Result<()> {
        let Some(sign_in) = &self.sign_in else { return Ok(()) };
        for uid in self.db.lapsed_sign_ins(Some(sign_in.provider.issuer())).await? {
            let _guard = self.role_lock.lock().await;
            // They may have just signed in again.
            if self.db.signed_in(&uid, sign_in.provider.issuer()).await?.is_none() {
                self.end_sign_in(&uid).await?;
            }
        }
        if sign_in.required {
            let mut online: Vec<String> = self.hub.users().into_iter().map(|u| u.uid).collect();
            online.sort_unstable();
            online.dedup();
            for uid in online {
                let _guard = self.role_lock.lock().await;
                if self.sign_in_needed(&uid).await?.is_some() {
                    self.send_to_sign_in(&uid);
                }
            }
        }
        Ok(())
    }
}

pub const NOT_OFFERED: &str = "This server has no sign-in.";

/// Why an account that belongs to someone banned can't be used.
pub fn banned(reason: &str) -> String {
    crate::bans::with_reason("That account is banned from this server", reason)
}

/// Ends sign-ins as they run out.
pub async fn watch(ctx: Arc<Ctx>) {
    if ctx.sign_in.is_none() {
        return;
    }
    loop {
        tokio::time::sleep(WATCH_EVERY).await;
        if let Err(e) = ctx.check_sign_ins().await {
            tracing::warn!("couldn't check who's still signed in: {e:#}");
        }
    }
}
