//! Where webhooks and apps are kept.

use std::collections::HashMap;

use fireside_proto::integration::{AppId, AppSetup, CommandInfo, WebhookId};
use fireside_proto::{ChannelId, ImageHash, MAX_SLOW_MODE_SECS};

use crate::db::{Db, now};

/// A webhook, without its secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredWebhook {
    pub id: WebhookId,
    pub channel: ChannelId,
    pub name: String,
    pub avatar: Option<ImageHash>,
    pub owner: String,
    pub last_used: Option<i64>,
}

/// An app, without its secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredApp {
    pub id: AppId,
    pub setup: AppSetup,
    pub owner: String,
}

type WebhookRow = (i64, i64, String, Option<Vec<u8>>, String, Option<i64>);

fn hash(bytes: Option<Vec<u8>>) -> Option<ImageHash> {
    bytes.and_then(|b| b.try_into().ok())
}

fn webhook((id, channel, name, avatar, owner, last_used): WebhookRow) -> StoredWebhook {
    StoredWebhook { id, channel, name, avatar: hash(avatar), owner, last_used }
}

impl Db {
    pub(super) async fn webhooks(&self) -> anyhow::Result<Vec<StoredWebhook>> {
        let rows: Vec<WebhookRow> =
            sqlx::query_as("SELECT id, channel_id, name, avatar, owner_uid, last_used FROM webhooks ORDER BY id")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(webhook).collect())
    }

    pub(super) async fn webhook(&self, id: WebhookId) -> anyhow::Result<Option<StoredWebhook>> {
        let row: Option<WebhookRow> =
            sqlx::query_as("SELECT id, channel_id, name, avatar, owner_uid, last_used FROM webhooks WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(webhook))
    }

    pub(super) async fn webhook_secret_hash(&self, id: WebhookId) -> anyhow::Result<Option<Vec<u8>>> {
        let row: Option<(Vec<u8>,)> =
            sqlx::query_as("SELECT secret_hash FROM webhooks WHERE id = ?").bind(id).fetch_optional(&self.pool).await?;
        Ok(row.map(|(hash,)| hash))
    }

    pub(super) async fn add_webhook(
        &self,
        channel: ChannelId,
        name: &str,
        avatar: Option<ImageHash>,
        secret_hash: &[u8],
        owner: &str,
    ) -> anyhow::Result<WebhookId> {
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO webhooks (channel_id, name, avatar, secret_hash, owner_uid) VALUES (?, ?, ?, ?, ?)
             RETURNING id",
        )
        .bind(channel)
        .bind(name)
        .bind(avatar.map(|h| h.to_vec()))
        .bind(secret_hash)
        .bind(owner)
        .fetch_one(&self.pool)
        .await?;
        Ok(id)
    }

    pub(super) async fn update_webhook(
        &self,
        id: WebhookId,
        name: &str,
        avatar: Option<ImageHash>,
    ) -> anyhow::Result<()> {
        sqlx::query("UPDATE webhooks SET name = ?, avatar = ? WHERE id = ?")
            .bind(name)
            .bind(avatar.map(|h| h.to_vec()))
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(super) async fn set_webhook_secret(
        &self,
        id: WebhookId,
        secret_hash: &[u8],
        owner: &str,
    ) -> anyhow::Result<()> {
        sqlx::query("UPDATE webhooks SET secret_hash = ?, owner_uid = ? WHERE id = ?")
            .bind(secret_hash)
            .bind(owner)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(super) async fn webhook_used(&self, id: WebhookId) -> anyhow::Result<()> {
        sqlx::query("UPDATE webhooks SET last_used = ? WHERE id = ?").bind(now()).bind(id).execute(&self.pool).await?;
        Ok(())
    }

    /// Remembers that `uid` ran a command in `channel` just now, for [`Db::last_message_at`], and
    /// forgets those slow mode can't ask about any more.
    pub(super) async fn command_used(&self, channel: ChannelId, uid: &str) -> anyhow::Result<()> {
        let now = now();
        sqlx::query("DELETE FROM last_commands WHERE at < ?")
            .bind(now - i64::from(MAX_SLOW_MODE_SECS))
            .execute(&self.pool)
            .await?;
        sqlx::query("INSERT OR REPLACE INTO last_commands (channel_id, uid, at) VALUES (?, ?, ?)")
            .bind(channel)
            .bind(uid)
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(super) async fn delete_webhook(&self, id: WebhookId) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM webhooks WHERE id = ?").bind(id).execute(&self.pool).await?;
        Ok(())
    }

    pub(super) async fn apps(&self) -> anyhow::Result<Vec<StoredApp>> {
        // One read, so the channels and commands match the apps.
        let mut tx = self.pool.begin().await?;
        // Id, name, avatar, endpoint and owner.
        type Row = (i64, String, Option<Vec<u8>>, String, String);
        let rows: Vec<Row> = sqlx::query_as("SELECT id, name, avatar, endpoint, owner_uid FROM apps ORDER BY id")
            .fetch_all(&mut *tx)
            .await?;
        let mut channels: HashMap<AppId, Vec<ChannelId>> = HashMap::new();
        let links: Vec<(i64, i64)> =
            sqlx::query_as("SELECT app_id, channel_id FROM app_channels ORDER BY app_id, channel_id")
                .fetch_all(&mut *tx)
                .await?;
        for (app, channel) in links {
            channels.entry(app).or_default().push(channel);
        }
        let mut commands: HashMap<AppId, Vec<CommandInfo>> = HashMap::new();
        let list: Vec<(i64, String, String)> =
            sqlx::query_as("SELECT app_id, name, description FROM app_commands ORDER BY app_id, position")
                .fetch_all(&mut *tx)
                .await?;
        for (app, name, description) in list {
            commands.entry(app).or_default().push(CommandInfo { name, description });
        }
        Ok(rows
            .into_iter()
            .map(|(id, name, avatar, endpoint, owner)| StoredApp {
                id,
                setup: AppSetup {
                    name,
                    avatar: hash(avatar),
                    endpoint,
                    channels: channels.remove(&id).unwrap_or_default(),
                    commands: commands.remove(&id).unwrap_or_default(),
                },
                owner,
            })
            .collect())
    }

    pub(super) async fn app_secret(&self, id: AppId) -> anyhow::Result<Option<String>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT secret FROM apps WHERE id = ?").bind(id).fetch_optional(&self.pool).await?;
        Ok(row.map(|(secret,)| secret))
    }

    /// Changes app `id`, or adds one signing with `new_secret`. Returns its id.
    pub(super) async fn save_app(
        &self,
        id: Option<AppId>,
        setup: &AppSetup,
        new_secret: &str,
        owner: &str,
    ) -> anyhow::Result<AppId> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let avatar = setup.avatar.map(|h| h.to_vec());
        let id = match id {
            Some(id) => {
                sqlx::query("UPDATE apps SET name = ?, avatar = ?, endpoint = ?, owner_uid = ? WHERE id = ?")
                    .bind(&setup.name)
                    .bind(avatar)
                    .bind(&setup.endpoint)
                    .bind(owner)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM app_channels WHERE app_id = ?").bind(id).execute(&mut *tx).await?;
                sqlx::query("DELETE FROM app_commands WHERE app_id = ?").bind(id).execute(&mut *tx).await?;
                id
            }
            None => {
                let (id,): (i64,) = sqlx::query_as(
                    "INSERT INTO apps (name, avatar, endpoint, secret, owner_uid) VALUES (?, ?, ?, ?, ?) RETURNING id",
                )
                .bind(&setup.name)
                .bind(avatar)
                .bind(&setup.endpoint)
                .bind(new_secret)
                .bind(owner)
                .fetch_one(&mut *tx)
                .await?;
                id
            }
        };
        for channel in &setup.channels {
            sqlx::query("INSERT INTO app_channels (app_id, channel_id) VALUES (?, ?)")
                .bind(id)
                .bind(channel)
                .execute(&mut *tx)
                .await?;
        }
        for (i, command) in setup.commands.iter().enumerate() {
            sqlx::query("INSERT INTO app_commands (app_id, name, description, position) VALUES (?, ?, ?, ?)")
                .bind(id)
                .bind(&command.name)
                .bind(&command.description)
                .bind(i as i64)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(id)
    }

    pub(super) async fn set_app_secret(&self, id: AppId, secret: &str, owner: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE apps SET secret = ?, owner_uid = ? WHERE id = ?")
            .bind(secret)
            .bind(owner)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(super) async fn delete_app(&self, id: AppId) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM apps WHERE id = ?").bind(id).execute(&self.pool).await?;
        Ok(())
    }

    /// Every nickname the server knows, for keeping webhooks and apps from taking one.
    pub(super) async fn all_nicknames(&self) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as("SELECT nickname FROM users").fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|(nickname,)| nickname).collect())
    }
}
