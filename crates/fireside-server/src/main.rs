//! `fireside-server`: a self-hosted Fireside server.
//!
//! ```text
//! fireside-server                      # run, using ./fireside-data
//! fireside-server --data /srv/fireside # run with another data directory
//! fireside-server token --group admin  # mint a one-time privilege key (or --role <name>)
//! fireside-server icon logo.png        # set the server icon (or --clear)
//! fireside-server owner set <UID>      # make someone the server's owner (or show, clear)
//! fireside-server timeout set <UID> 2h  # keep someone from taking part for a while (or list, lift)
//! fireside-server irc password alice   # make an IRC password for someone (see [irc] in config.toml)
//! ```

// For its features alone (see tools/shared-deps.py).
#[cfg(windows)]
use fireside_deps as _;

mod attachments;
mod audit;
mod automod;
mod bans;
mod bulk;
mod channel_links;
mod clean_up;
mod config;
mod conn;
mod db;
mod dm;
mod gifs;
mod hub;
mod integrations;
mod irc;
mod link;
mod migrations;
mod outbox;
mod owner;
mod private;
mod reactions;
mod reads;
#[cfg(test)]
mod role_gradients;
mod role_icons;
mod scheduled;
mod search;
mod sign_in;
mod slow_mode;
#[cfg(test)]
mod test_db;
mod throttle;
mod timeouts;
mod tls;
mod update;
mod video;
mod voice_chat;
mod web;
mod welcome;

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, RwLock, RwLockReadGuard};

use anyhow::Context;
use clap::{Parser, Subcommand};
use fireside_proto::{Channel, ChannelId, Permissions, Role, ServerMsg, UserInfo};
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::db::Db;
use crate::hub::Hub;

/// What's in the data directory that no other account on the machine should be able to open.
#[cfg(unix)]
const PRIVATE_FILES: [&str; 5] = ["config.toml", "key.der", "fireside.db", "fireside.db-wal", "fireside.db-shm"];

#[derive(Parser)]
#[command(version, about = "Self-hosted Fireside voice and text server")]
struct Cli {
    /// Directory for config.toml, the certificate and the database.
    #[arg(long, global = true, default_value = "fireside-data", env = "FIRESIDE_DATA")]
    data: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (the default).
    Run,
    /// Create a one-time privilege key that grants a role when redeemed.
    Token {
        /// `admin` for the highest role with the Administrator permission, or a role's name.
        #[arg(long, visible_alias = "role", default_value = db::ADMIN_GROUP)]
        group: String,
    },
    /// Set the server icon from a PNG, JPEG, WebP or GIF file (at most 512 KB). Works while the server runs.
    Icon {
        /// Image file. Omit with --clear to remove the icon.
        file: Option<PathBuf>,
        #[arg(long, conflicts_with = "file")]
        clear: bool,
    },
    /// Choose the server's owner, who can edit every role. Works while the server runs.
    Owner {
        #[command(subcommand)]
        action: owner::OwnerAction,
    },
    /// Time someone out: they can read and listen, but not take part, for a while. Works while the
    /// server runs.
    Timeout {
        #[command(subcommand)]
        action: timeouts::TimeoutAction,
    },
    /// Manage IRC passwords, which let someone use the IRC gateway as their identity.
    Irc {
        #[command(subcommand)]
        action: IrcAction,
    },
}

#[derive(Subcommand)]
enum IrcAction {
    /// Make an IRC password for someone who has connected to this server before.
    Password {
        /// Their nickname or UID.
        user: String,
        /// A note to tell passwords apart, e.g. the client it's for.
        #[arg(long, default_value = "")]
        label: String,
    },
    /// List IRC passwords (everyone's, or one person's).
    List { user: Option<String> },
    /// Revoke an IRC password by its id (see `list`).
    Revoke { id: i64 },
}

/// Shared by every connection.
pub struct Ctx {
    config: RwLock<Config>,
    config_path: PathBuf,
    /// Every role, lowest position first. A cache of the database, reloaded after each change.
    roles: RwLock<Arc<Vec<Role>>>,
    /// Held across a role change, from its checks to the reload, so changes don't interleave.
    pub role_lock: tokio::sync::Mutex<()>,
    /// Held across a change to channels or categories, from reading how they were until the audit
    /// log says what changed, and while anything else is logged (see [`audit`]). Taken after
    /// `role_lock` and before `channel_lock`.
    pub audit_lock: tokio::sync::Mutex<()>,
    /// The newest entry of the audit log when a running server last looked for what the host did
    /// (see [`Ctx::tell_what_the_host_did`]).
    audit_told: AtomicI64,
    /// The owner clients were last told of (see [`owner`]). Only for telling them of changes:
    /// checks go through [`Ctx::is_owner`].
    pub announced_owner: std::sync::Mutex<Option<String>>,
    /// Every channel with its overrides, in sidebar order. A cache of the database for deciding
    /// who hears what, reloaded (under `channel_lock`) after each change.
    channels: RwLock<Arc<Vec<Channel>>>,
    /// Held across reloading the channel cache and sending everyone their channel lists, so the
    /// lists go out in the order the changes were made.
    pub channel_lock: tokio::sync::Mutex<()>,
    /// Held across changing a reaction and telling people, so they hear of changes in the order
    /// they were made, and of the last one taken back before anyone is refused for joining it.
    pub reaction_lock: tokio::sync::Mutex<()>,
    /// Held while the messages waiting for a moderator change or are read (see [`automod`]).
    pub held_lock: tokio::sync::Mutex<()>,
    /// AutoMod's list, kept ready to look for its words.
    pub automod: RwLock<Arc<automod::Filter>>,
    pub db: Db,
    pub hub: Hub,
    /// Last-post times and flood buckets for text messages, in memory.
    pub slow_mode: slow_mode::SlowMode,
    /// How fast each identity may send direct messages, in memory.
    pub dm_limiters: dm::Limiters,
    pub video: video::Video,
    /// IRC connections, so one can reach the others of its identity.
    pub irc: irc::Peers,
    /// Keeps what an identity's devices hear about its read state in order.
    pub reads: reads::Locks,
    /// What people have read that's about to be stored.
    pub marks: reads::Marks,
    /// Files attached to messages.
    pub attachments: attachments::Store,
    /// Wakes the scheduled message loop when a message is scheduled.
    pub scheduler: tokio::sync::Notify,
    /// Wakes [`clean_up::run`] when a channel was deleted.
    pub cleaner: tokio::sync::Notify,
    /// Self-updates requested by administrators.
    pub updater: update::Updater,
    /// Webhooks and apps.
    pub integrations: integrations::Integrations,
    /// Signing in with an OpenID Connect provider, if this server offers it.
    pub sign_in: Option<sign_in::SignIn>,
    /// Who's timed out.
    pub timeouts: timeouts::Timeouts,
}

impl Ctx {
    pub async fn new(config: Config, config_path: PathBuf, db: Db) -> anyhow::Result<Self> {
        let channels = db.channels().await?;
        // Any whose emoji went without the server hearing of it: config.toml can be edited by hand.
        let emoji: Vec<_> = config.custom_emoji().iter().map(|e| e.id).collect();
        db.drop_lost_role_icons(&emoji).await?;
        let slow_mode = slow_mode::SlowMode::default();
        slow_mode.set_channels(&channels);
        let data = config_path.parent().unwrap_or(std::path::Path::new(""));
        let sign_in = sign_in::SignIn::from_config(&config)?;
        let ctx = Self {
            sign_in,
            attachments: attachments::Store::new(&config.attachments, data),
            config: RwLock::new(config),
            config_path,
            roles: RwLock::new(Arc::new(db.roles().await?)),
            role_lock: Default::default(),
            audit_lock: Default::default(),
            audit_told: AtomicI64::new(db.newest_audit_entry().await?),
            announced_owner: std::sync::Mutex::new(db.owner().await?),
            channels: RwLock::new(Arc::new(channels)),
            channel_lock: Default::default(),
            reaction_lock: Default::default(),
            held_lock: Default::default(),
            automod: Default::default(),
            db,
            hub: Hub::default(),
            slow_mode,
            dm_limiters: Default::default(),
            video: Default::default(),
            irc: Default::default(),
            reads: Default::default(),
            marks: Default::default(),
            scheduler: Default::default(),
            cleaner: Default::default(),
            updater: Default::default(),
            integrations: Default::default(),
            timeouts: Default::default(),
        };
        ctx.settle_sign_ins().await?;
        ctx.sync_access();
        ctx.integrations.reload(&ctx.db).await?;
        ctx.reload_automod().await?;
        // Server mutes and deafens outlast a restart: the hub puts them on whoever connects.
        for (uid, mute, deaf) in ctx.db.server_voices().await? {
            ctx.hub.set_server_voice(&uid, mute, deaf);
        }
        // So do timeouts, and those that ran out meanwhile end now, before anyone connects.
        ctx.sync_timeouts(db::now()).await?;
        Ok(ctx)
    }

    /// Gives the hub the current channels and roles, which decide who sees whom in which voice
    /// channel. After either cache changes.
    fn sync_access(&self) {
        self.hub.set_access(|| hub::Access { channels: self.channels(), roles: self.roles() });
    }

    pub fn config(&self) -> RwLockReadGuard<'_, Config> {
        self.config.read().unwrap()
    }

    /// The folder the site serves the browser client from (`web.site_dir`), if it serves one.
    /// A relative one is inside the data directory, where `config.toml` is.
    pub fn site_dir(&self) -> Option<PathBuf> {
        let config = self.config();
        let dir = config.web.site_dir.as_ref().filter(|_| config.web.enabled)?;
        Some(self.config_path.parent().unwrap_or(std::path::Path::new("")).join(dir))
    }

    /// Screen share and camera limits from the config.
    pub fn video_limits(&self) -> fireside_proto::video::Limits {
        let config = self.config();
        video::limits(&config.screen_share, &config.camera)
    }

    /// Changes the live config, saves it to disk, and returns what clients should now see.
    pub fn update_config(&self, change: impl FnOnce(&mut Config)) -> anyhow::Result<fireside_proto::ServerInfo> {
        // So saving doesn't put the old icon back. If the file can't be read, `watch_icon` says so.
        let _ = self.pick_up_icon();
        let mut config = self.config.write().unwrap();
        let mut next = config.clone();
        change(&mut next);
        next.save(&self.config_path)?;
        *config = next;
        Ok(config.server_info())
    }

    /// Takes in the icon `fireside-server icon` left in `config.toml`, if it's another one, and
    /// tells clients.
    fn pick_up_icon(&self) -> anyhow::Result<()> {
        let info = {
            let mut config = self.config.write().unwrap();
            let icon = Config::load(&self.config_path)?.icon;
            if icon == config.icon {
                return Ok(());
            }
            config.icon = icon;
            config.server_info()
        };
        tracing::info!("the server's icon was changed on the host");
        self.hub.broadcast(&ServerMsg::ServerUpdated(info));
        Ok(())
    }

    /// Every role, `@everyone` first, then by position.
    pub fn roles(&self) -> Arc<Vec<Role>> {
        self.roles.read().unwrap().clone()
    }

    /// Reloads the role cache from the database after a change, and returns it.
    pub async fn reload_roles(&self) -> anyhow::Result<Arc<Vec<Role>>> {
        let roles = Arc::new(self.db.roles().await?);
        *self.roles.write().unwrap() = roles.clone();
        self.sync_access();
        Ok(roles)
    }

    /// Every channel, as of the last change.
    pub fn channels(&self) -> Arc<Vec<Channel>> {
        self.channels.read().unwrap().clone()
    }

    /// What `user` may do in `channel` (see [`fireside_proto::channel_permissions`]), or `None`
    /// if there's no such channel.
    pub fn channel_permissions(&self, user: &UserInfo, channel: ChannelId) -> Option<Permissions> {
        let channels = self.channels.read().unwrap();
        let channel = channels.iter().find(|c| c.id == channel)?;
        Some(user.channel_permissions(&self.roles(), channel))
    }

    /// May `user` speak in the voice channel they're in?
    pub fn may_speak(&self, user: &UserInfo) -> bool {
        let perms = user.voice_channel.and_then(|c| self.channel_permissions(user, c));
        perms.is_some_and(|p| p.has(Permissions::SPEAK))
    }

    /// May `user` see `channel` and what's said in it?
    pub fn can_view(&self, user: &UserInfo, channel: ChannelId) -> bool {
        self.channel_permissions(user, channel).is_some_and(|p| p.has(Permissions::VIEW_CHANNELS))
    }

    /// The channels `user` can see, in sidebar order.
    pub fn visible_channels(&self, user: &UserInfo) -> Vec<Channel> {
        visible(&self.channels(), &self.roles(), user)
    }

    /// Sends a message to every session that can see `channel`.
    pub fn broadcast_in(&self, channel: ChannelId, msg: &ServerMsg) {
        self.hub.broadcast_if(msg, |u| self.can_view(u, channel));
    }

    /// Reloads the channel cache and sends every session (or just those of `only`, a UID) the
    /// channels it can see. Run after anything that changes who sees what: channels, overrides,
    /// roles or someone's roles. Takes anyone out of a voice channel they may no longer be in.
    pub async fn channels_changed(&self, only: Option<&str>) -> anyhow::Result<()> {
        let _guard = self.channel_lock.lock().await;
        self.reload_channels(only).await
    }

    /// Deletes a channel, and tells everyone. What was in it is cleaned up after (see [`clean_up`]).
    pub async fn delete_channel(&self, channel: ChannelId) -> anyhow::Result<()> {
        // From before it's gone until nobody can see it, so nothing is stored about it in between.
        let _guard = self.channel_lock.lock().await;
        self.db.delete_channel(channel).await?;
        self.cleaner.notify_one();
        self.attachments.sweep_soon();
        for info in self.hub.evict_channel(channel) {
            self.video.moved(self, info.session, None);
        }
        self.reload_channels(None).await
    }

    /// [`Ctx::channels_changed`] with `channel_lock` held.
    async fn reload_channels(&self, only: Option<&str>) -> anyhow::Result<()> {
        let channels = Arc::new(self.db.channels().await?);
        self.slow_mode.set_channels(&channels);
        *self.channels.write().unwrap() = channels;
        self.sync_access();
        // Webhooks go with their channel. When that leaves none, people are told once more.
        let any = !self.integrations.is_empty();
        self.integrations.reload(&self.db).await?;
        self.send_channel_lists(only, any);
        Ok(())
    }

    /// [`Ctx::channels_changed`] for when only roles changed, so the cache is still good.
    pub async fn resend_channels(&self, only: Option<&str>) {
        let _guard = self.channel_lock.lock().await;
        self.send_channel_lists(only, false);
    }

    /// `integrations` sends what's available of those even if there are none.
    fn send_channel_lists(&self, only: Option<&str>, integrations: bool) {
        let (channels, roles) = (self.channels(), self.roles());
        self.hub.send_each(only, |u| ServerMsg::ChannelsUpdated(visible(&channels, &roles, u)));
        if integrations || !self.integrations.is_empty() {
            self.hub.send_each(only, |u| ServerMsg::Available(self.integrations.available(self, u)));
        }
        self.enforce_voice();
        // Shares in channels someone can no longer see (or now can) go from (or onto) their list.
        self.video.announce_to(self, only);
    }

    /// Takes anyone out of voice who may no longer see or connect to their voice channel (a role
    /// or override changed).
    pub fn enforce_voice(&self) {
        let need = Permissions::VIEW_CHANNELS | Permissions::CONNECT_VOICE;
        let keep =
            |u: &UserInfo| u.voice_channel.and_then(|c| self.channel_permissions(u, c)).is_some_and(|p| p.has(need));
        for info in self.hub.evict_voice_unless(keep) {
            self.video.moved(self, info.session, None);
        }
    }
}

/// The channels in `channels` that `user` can see.
pub fn visible(channels: &[Channel], roles: &[Role], user: &UserInfo) -> Vec<Channel> {
    channels.iter().filter(|c| user.channel_permissions(roles, c).has(Permissions::VIEW_CHANNELS)).cloned().collect()
}

/// Picks up an icon set on the host while the server runs.
async fn watch_icon(ctx: Arc<Ctx>) {
    let mut seen = None;
    loop {
        tokio::time::sleep(owner::WATCH_EVERY).await;
        let saved = std::fs::metadata(&ctx.config_path).and_then(|file| file.modified()).ok();
        if saved == seen {
            continue;
        }
        seen = saved;
        if let Err(e) = ctx.pick_up_icon() {
            tracing::warn!("couldn't check config.toml for a new server icon: {e:#}");
        }
    }
}

/// Logs the error that ended a connection. The network's are everyday, but whoever runs the server
/// needs to know of the database's.
pub fn log_ended(what: &str, peer: SocketAddr, e: &anyhow::Error) {
    if db::failed(e) {
        tracing::warn!(%peer, "{what} ended by a database error: {e:#}");
    } else {
        tracing::debug!(%peer, "{what} ended: {e:#}");
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        // Plain text under systemd/journald; colours only on a terminal.
        .with_ansi(std::io::stdout().is_terminal())
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    let cli = Cli::parse();
    if matches!(cli.command, Some(Command::Owner { .. } | Command::Timeout { .. })) {
        owner::check_data(&cli.data)?;
    }
    private::create_dir_all(&cli.data).with_context(|| format!("creating {}", cli.data.display()))?;
    let config_path = cli.data.join("config.toml");
    let mut config = Config::load_or_create(&config_path)?;
    let db = Db::open(&cli.data.join("fireside.db")).await?;
    // Emoji from before they had ids: give them ids, and the messages that have them their
    // tokens, so they survive a rename. Messages first, so a failure leaves it to try again.
    let mut ided = config.clone();
    if ided.assign_emoji_ids() {
        let list = ided.custom_emoji();
        let changed = db.rewrite_bodies(|body| fireside_proto::emoji::tag(body, &list)).await?;
        config = ided;
        config.save(&config_path)?;
        tracing::info!("gave custom emoji ids, and {changed} messages that have them");
    }

    match cli.command.unwrap_or(Command::Run) {
        Command::Token { group } => {
            let token = db.create_privilege_key(&group).await?;
            // tools/fireside-launcher parses this line; keep its shape.
            println!("Privilege key for group '{group}': {token}");
            match db.role_for_group(&group).await? {
                Some(role) => eprintln!("It grants the '{}' role.", role.name),
                None => eprintln!("Warning: no role matches '{group}' yet, so the key would grant nothing."),
            }
            Ok(())
        }
        Command::Icon { file, clear } => {
            let icon = match (file, clear) {
                (Some(file), _) => {
                    let bytes = std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
                    let hash = fireside_proto::image::validate(&bytes).map_err(anyhow::Error::msg)?;
                    db.put_image(&hash, &bytes).await?;
                    Some(fireside_proto::image::to_hex(&hash))
                }
                (None, true) => None,
                (None, false) => anyhow::bail!("give an image file, or --clear"),
            };
            // Read again: a running server may have saved a change since.
            let mut config = Config::load(&config_path)?;
            config.icon = icon;
            config.save(&config_path)?;
            println!("Server icon updated. If the server is running, clients show it within a few seconds.");
            Ok(())
        }
        Command::Owner { action } => owner::command(action, &db).await,
        Command::Timeout { action } => timeouts::command(action, &db).await,
        Command::Irc { action } => irc_command(action, &config, &db).await,
        Command::Run => run(cli.data, config_path, config, db).await,
    }
}

async fn run(data: PathBuf, config_path: PathBuf, config: Config, db: Db) -> anyhow::Result<()> {
    // Only here: another command may be run by someone the server's files don't belong to.
    #[cfg(unix)]
    for file in PRIVATE_FILES {
        private::tighten(&data.join(file));
    }
    let tls = tls::load_or_create(&data)?;
    let web = match config.web.enabled {
        true if config.web.domain.trim().is_empty() => {
            anyhow::bail!("[web] is enabled but has no domain: set it to the site's host name, e.g. chat.example.com")
        }
        true => Some(web::certs::WebCerts::start(&config.webtransport_host())?),
        false => None,
    };
    let endpoint = quinn::Endpoint::server(tls::quic_server_config(&tls, web.as_ref())?, config.bind)
        .with_context(|| format!("binding {}", config.bind))?;

    let stopped = asked_to_stop().context("listening for being told to stop")?;
    tokio::pin!(stopped);

    let invite = format!("fireside://{}?fp={}", config.invite_address(), tls.fingerprint);
    tracing::info!("'{}' listening on udp/{}", config.name, config.bind);
    tracing::info!("invite link: {invite}");
    tracing::info!("{}", config.gifs.describe());
    if config.public_address.trim().is_empty() {
        tracing::info!("set public_address in config.toml so the invite link works for other people");
    }
    if db.needs_admin_key().await? {
        let token = db.create_privilege_key(db::ADMIN_GROUP).await?;
        tracing::warn!("nobody has claimed this server yet. Admin privilege key (use it once): {token}");
    }

    let ctx = Arc::new(Ctx::new(config, config_path, db).await?);
    attachments::start(&ctx).await;
    irc::start(&ctx, &data).await?;
    tokio::spawn(dm::purge_loop(ctx.clone()));
    tokio::spawn(audit::purge_loop(ctx.clone()));
    tokio::spawn(attachments::run(ctx.clone()));
    tokio::spawn(clean_up::run(ctx.clone()));
    if let Some(web) = &web {
        web::site::spawn(web, ctx.clone(), invite.clone())?;
    }
    tokio::spawn(scheduled::run(ctx.clone()));
    tokio::spawn(owner::watch(ctx.clone()));
    tokio::spawn(watch_icon(ctx.clone()));
    if let Some(sign_in) = &ctx.sign_in {
        tracing::info!("{}", sign_in.describe());
    }
    tokio::spawn(sign_in::watch(ctx.clone()));
    tokio::spawn(timeouts::run(ctx.clone()));
    let mut restart = false;
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let ctx = ctx.clone();
                let peer = incoming.remote_address();
                tokio::spawn(async move {
                    if let Err(e) = conn::handle(incoming, ctx).await {
                        log_ended("connection", peer, &e);
                    }
                });
            }
            () = &mut stopped => {
                tracing::info!("shutting down");
                endpoint.close(0u32.into(), b"server shutting down");
                break;
            }
            _ = ctx.updater.restart_requested() => {
                tracing::info!("restarting into the update");
                // Give the "restarting" answer a moment to reach whoever asked.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                endpoint.close(0u32.into(), b"server restarting to update");
                restart = true;
                break;
            }
        }
    }
    if restart {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), endpoint.wait_idle()).await;
        fireside_update::restart();
    }
    endpoint.wait_idle().await;
    Ok(())
}

/// Finishes on Ctrl+C, or what `systemctl stop` and `docker stop` send. Dying from that one would leave
/// everybody looking connected until their apps give up on the connection. Counts from this call on,
/// not only once it's waited for.
#[cfg(unix)]
fn asked_to_stop() -> anyhow::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let (mut interrupt, mut terminate) = (signal(SignalKind::interrupt())?, signal(SignalKind::terminate())?);
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    })
}

#[cfg(not(unix))]
fn asked_to_stop() -> anyhow::Result<impl Future<Output = ()>> {
    Ok(async { drop(tokio::signal::ctrl_c().await) })
}

async fn irc_command(action: IrcAction, config: &Config, db: &Db) -> anyhow::Result<()> {
    let find = |user: String| async move {
        let found = db.find_users(&user).await?;
        match found.as_slice() {
            [] => anyhow::bail!("nobody called '{user}' has connected to this server"),
            [one] => Ok(one.clone()),
            many => {
                let list: Vec<String> = many.iter().map(|(uid, nick)| format!("  {nick}  {uid}")).collect();
                anyhow::bail!("several identities use the nickname '{user}'; give a UID instead:\n{}", list.join("\n"))
            }
        }
    };
    match action {
        IrcAction::Password { user, label } => {
            let (uid, nickname) = find(user).await?;
            let (id, password) = db.create_irc_password(&uid, label.trim()).await?;
            println!("IRC password #{id} for {nickname} ({uid}):\n\n    {password}\n");
            println!("It's shown only this once. Sign in with SASL PLAIN (username: {uid}) or send it as");
            println!("the server password. Revoke it with `fireside-server irc revoke {id}`.");
            if db.known_user(&uid).await?.is_some_and(|u| u.security_level == 0) {
                println!("\nThey need to connect once with the Fireside app before it works, so the server");
                println!("learns their identity's security level.");
            }
            if !config.irc.enabled {
                println!("\nIRC is off on this server: set `enabled = true` under [irc] in config.toml.");
            }
        }
        IrcAction::List { user } => {
            let uid = match user {
                Some(user) => Some(find(user).await?.0),
                None => None,
            };
            let passwords = db.irc_passwords(uid.as_deref()).await?;
            if passwords.is_empty() {
                println!("No IRC passwords.");
            }
            for p in passwords {
                let used =
                    p.last_used.map_or("never used".to_owned(), |t| format!("last used {}", irc::format_time(t)));
                let label = if p.label.is_empty() { String::new() } else { format!(" \"{}\"", p.label) };
                println!(
                    "#{}  {} ({}){label}, made {}, {used}",
                    p.id,
                    p.nickname,
                    p.uid,
                    irc::format_time(p.created_at)
                );
            }
        }
        IrcAction::Revoke { id } => {
            if db.revoke_irc_password(id).await? {
                println!("Revoked IRC password #{id}. Anyone signed in with it stays connected until they leave.");
            } else {
                anyhow::bail!("there's no IRC password #{id}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use fireside_proto::{ClientMsg, read_frame, write_frame};
    use tokio::time::timeout;

    use super::*;
    use crate::conn::tests::{Device, Server, server};

    const SOON: Duration = Duration::from_secs(10);

    /// What `fireside-server icon` does to a running server's config. Returns the new icon.
    fn set_icon_on_the_host(s: &Server) -> Option<String> {
        s.ctx.update_config(|c| c.name = "Hearth".into()).unwrap();
        let mut config = Config::load(&s.ctx.config_path).unwrap();
        config.icon = Some("ab".repeat(32));
        config.save(&s.ctx.config_path).unwrap();
        config.icon
    }

    #[tokio::test]
    async fn a_setting_changed_in_the_app_keeps_an_icon_set_on_the_host() {
        let s = server().await;
        let icon = set_icon_on_the_host(&s);
        s.ctx.update_config(|c| c.motd = "hi".into()).unwrap();
        let saved = Config::load(&s.ctx.config_path).unwrap();
        assert_eq!((saved.name.as_str(), saved.motd.as_str(), &saved.icon), ("Hearth", "hi", &icon));
    }

    #[tokio::test]
    async fn clients_hear_of_an_icon_set_on_the_host_once() {
        let s = server().await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        set_icon_on_the_host(&s);
        ash.received();
        for told in [Some(Some([0xab; 32])), None] {
            s.ctx.pick_up_icon().unwrap();
            let icon = |m| if let ServerMsg::ServerUpdated(info) = m { Some(info.icon) } else { None };
            assert_eq!(ash.received().into_iter().find_map(icon), told);
        }
    }

    #[tokio::test]
    async fn a_client_is_told_when_the_database_ends_its_connection() {
        let s = server().await;
        s.ctx.config.write().unwrap().min_security_level = 0;
        let identity = fireside_identity::Identity::generate("ash").unwrap();
        let (_conn, mut send, mut recv) = owner::tests::knock(&s, &identity, None).await;
        let welcome = timeout(SOON, read_frame::<_, ServerMsg>(&mut recv)).await.unwrap().unwrap();
        assert!(matches!(welcome, ServerMsg::Welcome { .. }), "{welcome:?}");

        s.ctx.db.pool.close().await;
        write_frame(&mut send, &ClientMsg::FetchUser { uid: "nobody".into() }).await.unwrap();
        let rest = async {
            let mut heard = Vec::new();
            while let Ok(msg) = read_frame::<_, ServerMsg>(&mut recv).await {
                heard.push(msg);
            }
            heard
        };
        let heard = timeout(SOON, rest).await.expect("the connection ends");
        assert!(
            matches!(heard.last(), Some(ServerMsg::Error { message }) if message.contains("database")),
            "{heard:?}"
        );
    }
}
