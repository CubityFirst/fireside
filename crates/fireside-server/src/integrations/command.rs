//! Running an app's slash command: a signed request to its endpoint, and its answer posted in the
//! channel. Whatever goes wrong is told only to whoever ran it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fireside_proto::integration::{AppId, AuthorKind, MAX_ARGUMENTS};
use fireside_proto::{ChannelId, MAX_TEXT_LEN, Permissions, ServerMsg, SessionId, emoji};
use hmac::{Hmac, KeyInit, Mac};
use http::StatusCode;
use sha2::Sha256;
use tokio::time::timeout;

use super::store::StoredApp;
use super::{Refusal, paused, post, request};
use crate::Ctx;
use crate::db::now;
use crate::outbox::Sender;

/// Commands that may wait for one app at once, and for all of them, so one that hangs can't keep
/// the others from answering.
const MAX_WAITING_PER_APP: usize = 4;
const MAX_WAITING: usize = 16;

/// A command someone wants to run.
pub struct Run {
    /// The client's number for it, for the answer.
    pub id: u32,
    pub session: SessionId,
    pub channel: ChannelId,
    pub app: AppId,
    pub command: String,
    pub arguments: String,
}

/// One of the commands waiting for an answer, until it's dropped.
struct Waiting(Arc<Mutex<HashMap<AppId, usize>>>, AppId);

impl Waiting {
    fn begin(ctx: &Ctx, app: AppId) -> Option<Self> {
        let running = &ctx.integrations.running;
        let mut counts = running.lock().unwrap();
        if counts.values().sum::<usize>() >= MAX_WAITING || counts.get(&app).is_some_and(|n| *n >= MAX_WAITING_PER_APP)
        {
            return None;
        }
        *counts.entry(app).or_default() += 1;
        Some(Self(running.clone(), app))
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut counts = self.0.lock().unwrap();
        if let Some(n) = counts.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.1);
            }
        }
    }
}

/// Runs a command off to one side, and tells `tx` how it went.
pub async fn start(ctx: &Arc<Ctx>, tx: Sender, run: Run) {
    let done = move |id, result: Result<bool, Refusal>| {
        let (posted, error) = match result {
            Ok(posted) => (posted, None),
            Err(Refusal::Because(why)) => (false, Some(why)),
            Err(Refusal::Failed(e)) => {
                tracing::warn!("a command failed: {e:#}");
                (false, Some("something went wrong on the server".to_owned()))
            }
        };
        let _ = tx.send(ServerMsg::CommandDone { id, posted, error });
    };
    match prepare(ctx, &run).await {
        Err(why) => done(run.id, Err(why)),
        Ok((ready, waiting)) => {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                let result = answer(&ctx, &run, ready).await;
                drop(waiting);
                done(run.id, result);
            });
        }
    }
}

/// Everything a request needs.
struct Ready {
    app: StoredApp,
    secret: String,
    uid: String,
    body: Vec<u8>,
}

fn find(ctx: &Ctx, run: &Run) -> Option<StoredApp> {
    let known = ctx.integrations.known();
    let app = known.apps.iter().find(|a| a.id == run.app)?;
    let has = app.setup.channels.contains(&run.channel) && app.setup.commands.iter().any(|c| c.name == run.command);
    has.then(|| app.clone())
}

async fn prepare(ctx: &Ctx, run: &Run) -> Result<(Ready, Waiting), Refusal> {
    let me = ctx.hub.user(run.session).ok_or("you're not connected any more")?;
    let channel = ctx.channels().iter().find(|c| c.id == run.channel).cloned();
    // A channel you can't see is as good as missing, and so are the commands in it.
    let gone = "there's no such command here any more";
    let channel = channel.filter(|c| ctx.can_view(&me, c.id)).ok_or(gone)?;
    let perms = me.channel_permissions(&ctx.roles(), &channel);
    if !perms.has(Permissions::SEND_MESSAGES) {
        return Err(format!("you need the Send messages permission in #{}", channel.name).into());
    }
    let config = ctx.config().apps.clone();
    let app = find(ctx, run).filter(|_| config.enabled).ok_or(gone)?;
    if run.arguments.len() > MAX_ARGUMENTS {
        return Err(format!("that's too long: at most {MAX_ARGUMENTS} bytes can follow a command").into());
    }
    if let Some(why) = paused(ctx, &app.owner, &app.setup.channels).await? {
        return Err(format!("{} is paused: {why}", app.setup.name).into());
    }
    let secret = ctx.db.app_secret(app.id).await?.ok_or(gone)?;

    let waiting = Waiting::begin(ctx, app.id).ok_or("it's busy with other commands; try again in a moment")?;
    let now_at = Instant::now();
    for (name, rate) in
        [(format!("commands/{}", me.uid), config.per_minute), ("commands".into(), config.server_per_minute)]
    {
        if let Err(wait) = ctx.integrations.limits.take(&name, rate, now_at) {
            let secs = wait.as_secs_f64().ceil();
            return Err(format!("that's a lot of commands; try again in {secs} s").into());
        }
    }
    // It posts a message, so it waits as long as one would. Last, because this counts it.
    let exempt = perms.has(Permissions::BYPASS_SLOW_MODE);
    if let Some((wait_ms, _)) = crate::slow_mode::check(ctx, &me.uid, channel.id, exempt).await? {
        return Err(format!("it's too soon to post here again; try in {} s", wait_ms.div_ceil(1000)).into());
    }
    // Only a restart needs it, so it isn't worth refusing the command over.
    if let Err(e) = ctx.db.command_used(channel.id, &me.uid).await {
        tracing::warn!("couldn't note when a command was run: {e:#}");
    }

    let mut id = [0u8; 16];
    getrandom::fill(&mut id).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let body = serde_json::json!({
        "version": 1,
        "id": hex::encode(id),
        "command": run.command,
        "arguments": run.arguments,
        "user": { "id": me.uid, "name": me.nickname },
        "channel": { "id": channel.id, "name": channel.name },
    });
    Ok((Ready { app, secret, uid: me.uid, body: body.to_string().into_bytes() }, waiting))
}

/// What the `X-Fireside-Signature` header says: an HMAC-SHA256 over the timestamp header, a dot
/// and the body.
pub(super) fn signature(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length works");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("v1={}", hex::encode(mac.finalize().into_bytes()))
}

/// Asks the app and posts what it says. False if that was nothing.
async fn answer(ctx: &Ctx, run: &Run, ready: Ready) -> Result<bool, Refusal> {
    let Ready { app, secret, uid, body } = ready;
    let config = ctx.config().apps.clone();
    let timestamp = now().to_string();
    let headers =
        [("x-fireside-signature", signature(&secret, &timestamp, &body)), ("x-fireside-timestamp", timestamp)];
    let tls = ctx.integrations.tls.get_or_init(|| request::tls(request::public_roots()));
    let request = request::send(tls, &app.setup.endpoint, &config.allow_private, &headers, body);
    let name = &app.setup.name;
    let answer = match timeout(Duration::from_secs(config.timeout_secs.clamp(1, 60)), request).await {
        Ok(Ok(answer)) => answer,
        // Not the endpoint: its address may have a key in it.
        Ok(Err(failure)) => {
            tracing::info!(app = app.id, "a command got no answer: {failure:?}");
            return Err(format!("{name} didn't answer: {}", failure.why()).into());
        }
        Err(_) => {
            tracing::info!(app = app.id, "a command got no answer in time");
            return Err(format!("{name} took too long to answer").into());
        }
    };
    if !answer.status.is_success() {
        tracing::info!(app = app.id, "a command was answered with {}", answer.status);
        return Err(format!("{name} answered with an error ({})", answer.status.as_u16()).into());
    }
    if answer.status == StatusCode::NO_CONTENT || answer.body.iter().all(u8::is_ascii_whitespace) {
        return Ok(false);
    }
    #[derive(serde::Deserialize)]
    struct Message {
        #[serde(default)]
        text: String,
    }
    let Some(Message { text }) = super::from_json_object(&answer.body) else {
        return Err(format!("{name}'s answer doesn't make sense").into());
    };
    let text = text.trim();
    if text.is_empty() {
        return Ok(false);
    }

    // Checked again: any of it may have changed while the app was thinking.
    let _guard = ctx.integrations.lock.lock().await;
    let changed = || Refusal::from(format!("{name} was changed before it answered"));
    let now = find(ctx, run).filter(|a| a.setup.endpoint == app.setup.endpoint).ok_or_else(changed)?;
    if ctx.db.app_secret(app.id).await?.as_deref() != Some(&secret)
        || paused(ctx, &now.owner, &now.setup.channels).await?.is_some()
    {
        return Err(changed());
    }
    let member = ctx.db.member(&uid).await?.filter(|m| !m.banned);
    let channel = ctx.channels().iter().find(|c| c.id == run.channel).cloned();
    let need = Permissions::VIEW_CHANNELS | Permissions::SEND_MESSAGES;
    let (Some(member), Some(channel)) = (member, channel) else { return Err(changed()) };
    if !channel.permissions(&ctx.roles(), &member.roles).has(need) {
        return Err(format!("you can't post in #{} any more", channel.name).into());
    }
    if let Some(why) = ctx.timeouts.refusal(&uid) {
        return Err(why.into());
    }
    let body = format!(
        "> {} used /{}\n{}",
        plain(&member.nickname),
        run.command,
        emoji::tag(text, &ctx.config().custom_emoji())
    );
    if body.len() > MAX_TEXT_LEN {
        return Err(format!("{name}'s answer is too long").into());
    }
    post(ctx, run.channel, AuthorKind::App, now.id, &now.setup.name, &body).await?;
    Ok(true)
}

/// A name with nothing in it that Markdown would act on.
fn plain(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(c);
    }
    out
}
