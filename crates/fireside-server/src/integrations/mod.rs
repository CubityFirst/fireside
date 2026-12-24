//! Webhooks and apps (see [`fireside_proto::integration`]): who may set them up, and when they
//! work.
//!
//! - [`webhook`]: programs posting to a webhook's URL on the site.
//! - [`command`]: people running an app's slash commands.
//! - [`request`]: the only requests the server makes to an address someone else chose.
//!
//! One works for as long as its owner could still set it up: they're a member, not banned, with
//! Manage webhooks and sight of its channels. That's looked up each time it's used, so nothing has
//! to notice when it changes, and it works again if they get their access back. Someone else takes
//! it over by giving it a new secret, so whoever answers for one is always who last saw its secret.
//!
//! A ban holds [`Integrations::hold`] while it's made, so nothing that was let through just before
//! it is posted after it: not theirs, and not the answer to a command they ran.

mod command;
pub mod request;
mod store;
#[cfg(test)]
mod tests;
pub mod webhook;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fireside_proto::integration::{
    App, AppCommand, AppId, AppSetup, AuthorKind, Available, CommandInfo, IntegrationAction, Integrations as Listing,
    MAX_APPS, MAX_COMMAND_DESCRIPTION, MAX_COMMAND_NAME, MAX_COMMANDS, MAX_WEBHOOKS, Secret, SecretFor, Webhook,
    WebhookId, author_kind, clean_command_description, clean_command_name,
};
use fireside_proto::{
    ChannelId, ChannelKind, ImageHash, MAX_NICKNAME_CHARS, Permissions, ServerMsg, SessionId, TextMessage, UserInfo,
    clean_nickname, effective_permissions,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use command::{Run, start};
use store::{StoredApp, StoredWebhook};

use crate::Ctx;
use crate::config::Config;

/// `[webhooks]` in config.toml. Webhooks are POSTed to on the site, so they need `[web]` on.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct WebhooksConfig {
    /// Messages a minute from one webhook. A third of them may come at once.
    pub per_minute: u32,
    /// Messages a minute from every webhook together.
    pub server_per_minute: u32,
}

impl Default for WebhooksConfig {
    fn default() -> Self {
        Self { per_minute: 30, server_per_minute: 120 }
    }
}

/// `[apps]` in config.toml: apps with slash commands, whose endpoints the server sends requests
/// to.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct AppsConfig {
    pub enabled: bool,
    /// How long an app has to answer.
    pub timeout_secs: u64,
    /// Commands a minute from one person. A third of them may come at once.
    pub per_minute: u32,
    /// Commands a minute from everyone together.
    pub server_per_minute: u32,
    /// Addresses that aren't on the public internet but may be called anyway, each with its port,
    /// e.g. `["127.0.0.1:9000"]`. These may use plain `http://`. Every other private, loopback or
    /// link-local address is refused, whatever name leads there.
    pub allow_private: Vec<SocketAddr>,
}

impl Default for AppsConfig {
    fn default() -> Self {
        Self { enabled: true, timeout_secs: 10, per_minute: 12, server_per_minute: 60, allow_private: Vec::new() }
    }
}

/// Every webhook and app, as last read from the database.
#[derive(Debug, Default)]
struct Known {
    webhooks: Vec<StoredWebhook>,
    apps: Vec<StoredApp>,
}

#[derive(Default)]
pub struct Integrations {
    known: RwLock<Arc<Known>>,
    /// Held across any change to them, and from the last check before one posts until its message
    /// is stored, so nothing is posted with a secret that's been replaced. Taken before
    /// `channel_lock`.
    lock: tokio::sync::Mutex<()>,
    limits: Limits,
    /// Commands waiting for each app's answer.
    running: Arc<Mutex<HashMap<AppId, usize>>>,
    /// For HTTPS to apps. Set on first use, or before it by tests.
    tls: OnceLock<Arc<rustls::ClientConfig>>,
}

impl Integrations {
    fn known(&self) -> Arc<Known> {
        self.known.read().unwrap().clone()
    }

    /// Reads them again. Under `channel_lock`, so the last one to run leaves the newest.
    pub async fn reload(&self, db: &crate::db::Db) -> anyhow::Result<()> {
        let known = Known { webhooks: db.webhooks().await?, apps: db.apps().await? };
        *self.known.write().unwrap() = Arc::new(known);
        Ok(())
    }

    /// While this is held nothing is posted by any of them, nor are they changed. Taken after
    /// `role_lock` and before `channel_lock`.
    pub async fn hold(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock.lock().await
    }

    /// Whoever has the settings open should look again if `uid` answers for any of them: they were
    /// just paused by a ban, or work again. The app does when it's told what's available.
    pub async fn ban_changed(&self, ctx: &Ctx, uid: &str) {
        let known = self.known();
        if known.webhooks.iter().any(|w| w.owner == uid) || known.apps.iter().any(|a| a.owner == uid) {
            let _channels = ctx.channel_lock.lock().await;
            ctx.hub.send_each(None, |u| ServerMsg::Available(self.available(ctx, u)));
        }
    }

    pub fn is_empty(&self) -> bool {
        let known = self.known();
        known.webhooks.is_empty() && known.apps.is_empty()
    }

    /// What `user` should know about the ones in the channels they can see.
    pub fn available(&self, ctx: &Ctx, user: &UserInfo) -> Available {
        let known = self.known();
        let enabled = ctx.config().apps.enabled;
        let mut out = Available::default();
        for w in known.webhooks.iter().filter(|w| ctx.can_view(user, w.channel)) {
            out.avatars.extend(w.avatar.map(|a| (AuthorKind::Webhook.uid(w.id), a)));
        }
        for app in &known.apps {
            let channels: Vec<ChannelId> =
                app.setup.channels.iter().copied().filter(|c| ctx.can_view(user, *c)).collect();
            if channels.is_empty() {
                continue;
            }
            out.avatars.extend(app.setup.avatar.map(|a| (AuthorKind::App.uid(app.id), a)));
            if enabled {
                out.commands.extend(app.setup.commands.iter().map(|c| AppCommand {
                    app: app.id,
                    app_name: app.setup.name.clone(),
                    channels: channels.clone(),
                    name: c.name.clone(),
                    description: c.description.clone(),
                }));
            }
        }
        out
    }
}

/// Why something wasn't done: a reason to tell whoever asked, or a failure of the server's own.
#[derive(Debug)]
pub enum Refusal {
    Because(String),
    Failed(anyhow::Error),
}

impl From<&str> for Refusal {
    fn from(why: &str) -> Self {
        Self::Because(why.to_owned())
    }
}

impl From<String> for Refusal {
    fn from(why: String) -> Self {
        Self::Because(why)
    }
}

impl From<anyhow::Error> for Refusal {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(e)
    }
}

/// How often things may happen, by name, in memory. Each name has a bucket that holds a third of
/// a minute's worth.
#[derive(Default)]
struct Limits(Mutex<HashMap<String, (f64, Instant)>>);

impl Limits {
    /// Counts one, or says how long until there's room for it.
    fn take(&self, name: &str, per_minute: u32, now: Instant) -> Result<(), Duration> {
        let mut buckets = self.0.lock().unwrap();
        if buckets.len() > 1000 {
            // Any left alone for a minute are full again.
            buckets.retain(|_, (_, last)| now.saturating_duration_since(*last) < Duration::from_secs(60));
        }
        let per_second = f64::from(per_minute) / 60.0;
        let most = (f64::from(per_minute) / 3.0).max(1.0);
        let (tokens, last) = buckets.entry(name.to_owned()).or_insert((most, now));
        *tokens = (*tokens + now.saturating_duration_since(*last).as_secs_f64() * per_second).min(most);
        *last = now;
        if per_minute == 0 {
            return Err(Duration::from_secs(3600));
        }
        if *tokens < 1.0 {
            return Err(Duration::from_secs_f64((1.0 - *tokens) / per_second));
        }
        *tokens -= 1.0;
        Ok(())
    }
}

/// Reads a JSON object someone sent. serde takes an array of the fields for a struct too, which
/// nobody here means.
fn from_json_object<T: serde::de::DeserializeOwned>(json: &[u8]) -> Option<T> {
    if json.trim_ascii_start().first() != Some(&b'{') {
        return None;
    }
    serde_json::from_slice(json).ok()
}

/// A new secret and its hash.
fn new_secret() -> anyhow::Result<(String, Vec<u8>)> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let secret = URL_SAFE_NO_PAD.encode(bytes);
    let hash = Sha256::digest(&secret).to_vec();
    Ok((secret, hash))
}

/// Where a program POSTs for webhook `id`: on the site's public address, or straight to the site
/// on a server that's only for this machine.
fn webhook_url(config: &Config, id: WebhookId, secret: &str) -> String {
    let domain = config.web.domain.trim();
    let base = match domain.split(':').next() {
        Some("localhost") => format!("http://localhost:{}", config.web.http_bind.port()),
        _ => format!("https://{domain}"),
    };
    format!("{base}{}{id}/{secret}", webhook::PATH)
}

/// Why something `owner` set up in `channels` is paused, if it is.
async fn paused(ctx: &Ctx, owner: &str, channels: &[ChannelId]) -> anyhow::Result<Option<&'static str>> {
    let Some(member) = ctx.db.member(owner).await? else {
        return Ok(Some("its owner is no longer a member of the server"));
    };
    if member.banned {
        return Ok(Some("its owner is banned"));
    }
    let roles = ctx.roles();
    if !effective_permissions(&roles, &member.roles).has(Permissions::MANAGE_WEBHOOKS) {
        return Ok(Some("its owner no longer has the Manage webhooks permission"));
    }
    let all = ctx.channels();
    let sees = |id: &ChannelId| {
        // One that's just been deleted isn't in the way.
        all.iter()
            .find(|c| c.id == *id)
            .is_none_or(|c| c.permissions(&roles, &member.roles).has(Permissions::VIEW_CHANNELS))
    };
    Ok((!channels.iter().all(sees)).then_some("its owner can't see its channel any more"))
}

/// Stores a message from a webhook or app and shows it to the channel. It pings nobody, whatever
/// it says. Call it holding [`Integrations::lock`].
async fn post(
    ctx: &Ctx,
    channel: ChannelId,
    kind: AuthorKind,
    id: i64,
    name: &str,
    body: &str,
) -> anyhow::Result<TextMessage> {
    let message = ctx.db.insert_message(channel, &kind.uid(id), name, body, Default::default(), None).await?;
    ctx.broadcast_in(channel, &ServerMsg::Text(message.clone()), None);
    Ok(message)
}

/// What a name comes down to when it's read quickly: `C.I Bot` and `ci bot` are the same.
fn squashed(name: &str) -> String {
    let letters: String = name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
    if letters.is_empty() { name.trim().to_lowercase() } else { letters }
}

/// The name for a webhook or app, checked like a nickname, and not one that belongs to a member, a
/// role or a mass mention.
async fn check_name(ctx: &Ctx, raw: &str) -> Result<String, Refusal> {
    let Some(name) = clean_nickname(raw) else {
        return Err(format!("names are 1 to {MAX_NICKNAME_CHARS} characters").into());
    };
    let wanted = squashed(&name);
    if ctx.db.all_nicknames().await?.iter().any(|n| squashed(n) == wanted) {
        return Err(format!("\"{name}\" is a member's name. Pick one nobody could mistake for a person").into());
    }
    if ["everyone", "here"].contains(&wanted.as_str()) || ctx.roles().iter().any(|r| squashed(&r.name) == wanted) {
        return Err(format!("\"{name}\" is the name of a role. Pick another").into());
    }
    Ok(name)
}

/// Checks `id` is a text channel `who` can see.
fn check_channel(ctx: &Ctx, who: &UserInfo, id: ChannelId) -> Result<(), Refusal> {
    let text = ctx.channels().iter().any(|c| c.id == id && c.kind == ChannelKind::Text);
    if text && ctx.can_view(who, id) { Ok(()) } else { Err("that isn't a text channel you can see".into()) }
}

/// The webhook `who` wants to change. One in a channel they can't see is as good as gone.
async fn their_webhook(ctx: &Ctx, who: &UserInfo, id: WebhookId) -> Result<StoredWebhook, Refusal> {
    let found = ctx.db.webhook(id).await?.filter(|w| ctx.can_view(who, w.channel));
    found.ok_or_else(|| "that webhook is gone".into())
}

fn sees_app(ctx: &Ctx, who: &UserInfo, app: &StoredApp) -> bool {
    app.setup.channels.iter().all(|c| ctx.can_view(who, *c))
}

/// Checks what someone set for an app, and tidies it. `id` is the app it's for, if there is one.
async fn check_setup(
    ctx: &Ctx,
    who: &UserInfo,
    apps: &[StoredApp],
    id: Option<AppId>,
    setup: AppSetup,
) -> Result<AppSetup, Refusal> {
    let before = id.and_then(|id| apps.iter().find(|a| a.id == id)).map(|a| &a.setup);
    let name = match before {
        Some(b) if b.name == setup.name.trim() => b.name.clone(),
        _ => check_name(ctx, &setup.name).await?,
    };
    let endpoint = request::check_endpoint(&setup.endpoint, &ctx.config().apps.allow_private)?;

    let mut channels = setup.channels;
    channels.sort_unstable();
    channels.dedup();
    if channels.is_empty() {
        return Err("pick at least one channel for its commands".into());
    }
    for channel in &channels {
        check_channel(ctx, who, *channel)?;
    }

    if setup.commands.is_empty() || setup.commands.len() > MAX_COMMANDS {
        return Err(format!("an app has 1 to {MAX_COMMANDS} commands").into());
    }
    let mut commands: Vec<CommandInfo> = Vec::new();
    for c in setup.commands {
        let Some(name) = clean_command_name(&c.name) else {
            return Err(format!("command names are 1 to {MAX_COMMAND_NAME} letters, digits, - and _").into());
        };
        let Some(description) = clean_command_description(&c.description) else {
            return Err(format!("say what /{name} does, in 1 to {MAX_COMMAND_DESCRIPTION} characters").into());
        };
        if commands.iter().any(|other| other.name == name) {
            return Err(format!("/{name} is there twice").into());
        }
        // So `/name` always means one thing in a channel.
        let shares =
            |other: &&StoredApp| Some(other.id) != id && other.setup.channels.iter().any(|c| channels.contains(c));
        if apps.iter().filter(shares).any(|other| other.setup.commands.iter().any(|c| c.name == name)) {
            return Err(format!("another app has /{name} in one of those channels").into());
        }
        commands.push(CommandInfo { name, description });
    }
    Ok(AppSetup { name, avatar: setup.avatar, endpoint, channels, commands })
}

/// The picture an action sets, which has to be uploaded first.
pub fn avatar(action: &IntegrationAction) -> Option<ImageHash> {
    match action {
        IntegrationAction::CreateWebhook { avatar, .. } | IntegrationAction::UpdateWebhook { avatar, .. } => *avatar,
        IntegrationAction::SaveApp { setup, .. } => setup.avatar,
        _ => None,
    }
}

/// What a change is, for the log (see `admin_summary`). Not the endpoint or any name, only how
/// long they are.
pub fn summary(action: &IntegrationAction) -> String {
    match action {
        IntegrationAction::CreateWebhook { channel, name, .. } => {
            format!("create-webhook channel={channel} name_len={}", name.len())
        }
        IntegrationAction::UpdateWebhook { webhook, name, .. } => {
            format!("update-webhook webhook={webhook} name_len={}", name.len())
        }
        IntegrationAction::RegenerateWebhook { webhook } => format!("regenerate-webhook webhook={webhook}"),
        IntegrationAction::DeleteWebhook { webhook } => format!("delete-webhook webhook={webhook}"),
        IntegrationAction::SaveApp { app, setup } => format!(
            "save-app app={app:?} name_len={} endpoint_len={} channels={} commands={}",
            setup.name.len(),
            setup.endpoint.len(),
            setup.channels.len(),
            setup.commands.len()
        ),
        IntegrationAction::RegenerateApp { app } => format!("regenerate-app app={app}"),
        IntegrationAction::DeleteApp { app } => format!("delete-app app={app}"),
    }
}

/// Makes a change for whoever `session` is, and tells everyone what's available now. Returns the
/// new secret, if there is one: the only time it's ever told.
pub async fn act(
    ctx: &Ctx,
    session: SessionId,
    action: IntegrationAction,
) -> Result<Option<(SecretFor, Secret)>, Refusal> {
    let _guard = ctx.integrations.lock.lock().await;
    // As they are now that it's this change's turn.
    let who = ctx.hub.user(session).ok_or("you're not connected any more")?;
    if !who.permissions(&ctx.roles()).has(Permissions::MANAGE_WEBHOOKS) {
        return Err("you need the Manage webhooks permission to do that".into());
    }
    let db = &ctx.db;
    let secret = match action {
        IntegrationAction::CreateWebhook { channel, name, avatar } => {
            check_channel(ctx, &who, channel)?;
            let name = check_name(ctx, &name).await?;
            if db.webhooks().await?.len() >= MAX_WEBHOOKS {
                return Err("this server has the most webhooks it can have".into());
            }
            let (secret, hash) = new_secret()?;
            let id = db.add_webhook(channel, &name, avatar, &hash, &who.uid).await?;
            Some((SecretFor::Webhook(id), webhook_url(&ctx.config(), id, &secret)))
        }
        IntegrationAction::UpdateWebhook { webhook, name, avatar } => {
            let before = their_webhook(ctx, &who, webhook).await?;
            let name = if before.name == name.trim() { before.name } else { check_name(ctx, &name).await? };
            db.update_webhook(webhook, &name, avatar).await?;
            None
        }
        IntegrationAction::RegenerateWebhook { webhook } => {
            their_webhook(ctx, &who, webhook).await?;
            let (secret, hash) = new_secret()?;
            db.set_webhook_secret(webhook, &hash, &who.uid).await?;
            Some((SecretFor::Webhook(webhook), webhook_url(&ctx.config(), webhook, &secret)))
        }
        IntegrationAction::DeleteWebhook { webhook } => {
            their_webhook(ctx, &who, webhook).await?;
            db.delete_webhook(webhook).await?;
            None
        }
        IntegrationAction::SaveApp { app, setup } => {
            let apps = db.apps().await?;
            if app.is_some_and(|id| !apps.iter().any(|a| a.id == id && sees_app(ctx, &who, a))) {
                return Err("that app is gone".into());
            }
            if app.is_none() && apps.len() >= MAX_APPS {
                return Err("this server has the most apps it can have".into());
            }
            let setup = check_setup(ctx, &who, &apps, app, setup).await?;
            let (secret, _) = new_secret()?;
            let id = db.save_app(app, &setup, &secret, &who.uid).await?;
            app.is_none().then_some((SecretFor::App(id), secret))
        }
        IntegrationAction::RegenerateApp { app } | IntegrationAction::DeleteApp { app } => {
            if !db.apps().await?.iter().any(|a| a.id == app && sees_app(ctx, &who, a)) {
                return Err("that app is gone".into());
            }
            if matches!(action, IntegrationAction::DeleteApp { .. }) {
                db.delete_app(app).await?;
                None
            } else {
                let (secret, _) = new_secret()?;
                db.set_app_secret(app, &secret, &who.uid).await?;
                Some((SecretFor::App(app), secret))
            }
        }
    };
    let _channels = ctx.channel_lock.lock().await;
    ctx.integrations.reload(db).await?;
    ctx.hub.send_each(None, |u| ServerMsg::Available(ctx.integrations.available(ctx, u)));
    Ok(secret.map(|(of, secret)| (of, Secret(secret))))
}

/// What the settings show `who`: the webhooks and apps in the channels they can see.
pub async fn listing(ctx: &Ctx, who: &UserInfo) -> anyhow::Result<Listing> {
    let (webhooks, apps) = (ctx.db.webhooks().await?, ctx.db.apps().await?);
    let mut out = Listing::default();
    (out.webhooks_available, out.commands_available) = {
        let config = ctx.config();
        (config.web.enabled, config.apps.enabled)
    };
    let mut names: HashMap<String, String> = HashMap::new();
    let owners: HashSet<&String> = webhooks.iter().map(|w| &w.owner).chain(apps.iter().map(|a| &a.owner)).collect();
    for uid in owners {
        let name = ctx.db.member(uid).await?.map_or_else(|| "Someone who left".to_owned(), |m| m.nickname);
        names.insert(uid.clone(), name);
    }
    for w in webhooks.into_iter().filter(|w| ctx.can_view(who, w.channel)) {
        out.webhooks.push(Webhook {
            paused: paused(ctx, &w.owner, &[w.channel]).await?.map(str::to_owned),
            owner_nickname: names[&w.owner].clone(),
            id: w.id,
            channel: w.channel,
            name: w.name,
            avatar: w.avatar,
            owner_uid: w.owner,
            last_used: w.last_used,
        });
    }
    for app in apps.into_iter().filter(|a| sees_app(ctx, who, a)) {
        out.apps.push(App {
            paused: paused(ctx, &app.owner, &app.setup.channels).await?.map(str::to_owned),
            owner_nickname: names[&app.owner].clone(),
            id: app.id,
            setup: app.setup,
            owner_uid: app.owner,
        });
    }
    Ok(out)
}

/// `msg` for a client from before these, or `None` if it would only be skipped as unknown. Their
/// messages would look like anyone's there, so the names say what they're from.
pub fn for_older_client(mut msg: ServerMsg) -> Option<ServerMsg> {
    let messages = match &mut msg {
        ServerMsg::Available(_)
        | ServerMsg::Integrations(_)
        | ServerMsg::IntegrationDone { .. }
        | ServerMsg::CommandDone { .. }
        // Newer still (see `crate::bans`).
        | ServerMsg::Bans { .. }
        | ServerMsg::BanAdded(_)
        | ServerMsg::BanLifted { .. }
        | ServerMsg::RoleUpdateDone { .. } => return None,
        ServerMsg::Text(m) | ServerMsg::MessageEdited(m) | ServerMsg::PinChanged(m) => std::slice::from_mut(m),
        ServerMsg::History { messages, .. }
        | ServerMsg::HistoryBefore { messages, .. }
        | ServerMsg::HistoryAround { messages, .. }
        | ServerMsg::SearchResults { messages, .. }
        | ServerMsg::Mentions { messages, .. }
        | ServerMsg::Pins { messages, .. } => messages.as_mut_slice(),
        _ => return Some(msg),
    };
    let mark = |uid: &str, name: &mut String| {
        if let Some(kind) = author_kind(uid) {
            *name = format!("{name} ({})", kind.noun());
        }
    };
    for m in messages {
        mark(&m.author_uid, &mut m.author_nickname);
        if let Some(original) = m.reply.as_mut().and_then(|r| r.original.as_mut()) {
            mark(&original.author_uid, &mut original.author_nickname);
        }
    }
    Some(msg)
}
