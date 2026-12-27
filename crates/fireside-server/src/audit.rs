//! The audit log (see [`fireside_proto::audit`]): storing entries, telling people who may read it,
//! and dropping old ones.
//!
//! An entry is stored once the change it's about has been made, and told of after that. So someone
//! reading a page while something happens finds it in the page, hears of it afterwards, or both.
//! `Ctx::audit_lock` is held for each, so people hear of entries in the order of their ids.
//!
//! Timeouts are the exception ([`crate::timeouts`]): the host's command line changes them from another
//! process, so an entry is stored in one transaction with the change, and a running server looks for
//! those nobody on it made ([`Ctx::tell_what_the_host_did`]). One that can't be stored doesn't stop
//! the change there either.
//!
//! What entries say (reasons, names, topics) goes to people with the permission, not to the
//! server's own log.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use fireside_proto::audit::{
    ALLOW, AuditChange, AuditEntry, AuditField, AuditFilter, AuditKind, AuditSubject, DENY, INHERIT, KEPT_DAYS,
    MAX_ENTRIES, MAX_WORDS, PAGE,
};
use fireside_proto::{Channel, Overwrite, Permissions, ServerMsg, UserInfo};
use sqlx::{FromRow, QueryBuilder, Row, Sqlite, SqliteExecutor};

use crate::Ctx;
use crate::db::{Db, kind_from_sql, kind_to_sql, now};

/// How often old entries are dropped.
const PURGE_EVERY: Duration = Duration::from_secs(60 * 60);

/// id, at, by uid, by nickname, kind, target id, target name, channel kind, place id, place
/// name, role id, role name, reason, changes.
type AuditRow = (
    i64,
    i64,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
);

/// Stores `entry` and returns the id it got.
pub async fn add_entry(db: impl SqliteExecutor<'_>, entry: &AuditEntry) -> anyhow::Result<i64> {
    let done = sqlx::query(
        "INSERT INTO audit_log (at, by_uid, by_nickname, kind, target_id, target_name, channel_kind, place_id,
                                place_name, role_id, role_name, reason, changes)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(entry.at)
    .bind(&entry.by.id)
    .bind(&entry.by.name)
    .bind(entry.kind.key())
    .bind(&entry.target.id)
    .bind(&entry.target.name)
    .bind(entry.channel.map(kind_to_sql))
    .bind(entry.place.as_ref().map(|p| &p.id))
    .bind(entry.place.as_ref().map(|p| &p.name))
    .bind(entry.role.as_ref().map(|r| &r.id))
    .bind(entry.role.as_ref().map(|r| &r.name))
    .bind(&entry.reason)
    .bind(serde_json::to_string(&entry.changes)?)
    .execute(db)
    .await?;
    Ok(done.last_insert_rowid())
}

/// Stores `entry` and gives it its id. What it's about has happened by now, or does with this
/// transaction, so if it can't be stored that's only noted, and it stays without one.
pub async fn store(db: impl SqliteExecutor<'_>, entry: &mut AuditEntry) {
    match add_entry(db, entry).await {
        Ok(id) => entry.id = id,
        Err(e) => tracing::warn!(by = %entry.by.id, kind = entry.kind.key(), "couldn't add to the audit log: {e:#}"),
    }
}

impl Db {
    /// The id of the newest entry, or 0.
    pub async fn newest_audit_entry(&self) -> anyhow::Result<i64> {
        let (id,): (i64,) = sqlx::query_as("SELECT COALESCE(MAX(id), 0) FROM audit_log").fetch_one(&self.pool).await?;
        Ok(id)
    }

    /// The entries after `after`, up to `newest`, with nobody on the server behind them, oldest first.
    async fn nobodys_audit_entries(&self, after: i64, newest: i64) -> anyhow::Result<Vec<AuditEntry>> {
        let rows: Vec<AuditRow> = sqlx::query_as(
            "SELECT id, at, by_uid, by_nickname, kind, target_id, target_name, channel_kind, place_id, place_name,
                    role_id, role_name, reason, changes
             FROM audit_log WHERE id > ? AND id <= ? AND by_uid = '' ORDER BY id",
        )
        .bind(after)
        .bind(newest)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(entry_from_row).collect())
    }

    /// The newest [`PAGE`] entries `filter` includes, or the newest older than `before`, newest
    /// first. With them, what to give as `before` for more, if there may be any.
    pub async fn audit_page(
        &self,
        before: Option<i64>,
        filter: AuditFilter,
    ) -> anyhow::Result<(Vec<AuditEntry>, Option<i64>)> {
        let rows = page_query(before, filter).build().fetch_all(&self.pool).await?;
        let next = rows.get(PAGE - 1).map(|r| r.try_get(0)).transpose()?;
        // One that can't be read is left out, rather than losing the page.
        let entries = rows.iter().filter_map(|row| match AuditRow::from_row(row) {
            Ok(row) => Some(entry_from_row(row)),
            Err(_) => {
                tracing::warn!(id = ?row.try_get::<i64, _>(0).ok(), "an audit log entry can't be read");
                None
            }
        });
        Ok((entries.collect(), next))
    }

    /// Drops entries from before `cutoff`, and all but the newest `keep`. Returns how many went.
    async fn purge_audit_log(&self, cutoff: i64, keep: usize) -> anyhow::Result<u64> {
        let done = sqlx::query(
            "DELETE FROM audit_log
             WHERE at < ? OR id <= (SELECT id FROM audit_log ORDER BY id DESC LIMIT 1 OFFSET ?)",
        )
        .bind(cutoff)
        .bind(i64::try_from(keep).unwrap_or(i64::MAX))
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }
}

fn page_query(before: Option<i64>, filter: AuditFilter) -> QueryBuilder<Sqlite> {
    let mut query = QueryBuilder::new(
        "SELECT id, at, by_uid, by_nickname, kind, target_id, target_name, channel_kind, place_id, place_name,
                role_id, role_name, reason, changes
         FROM audit_log WHERE id < ",
    );
    query.push_bind(before.unwrap_or(i64::MAX));
    if filter != AuditFilter::All {
        // Written out, not bound: that's what lets it use the indexes for the kinds that can be few.
        let kinds = AuditKind::ALL.into_iter().filter(|k| filter.includes(*k));
        let kinds: Vec<String> = kinds.map(|k| format!("'{}'", k.key())).collect();
        query.push(format_args!(" AND kind IN ({})", kinds.join(", ")));
    }
    query.push(" ORDER BY id DESC LIMIT ").push_bind(PAGE as i64);
    query
}

fn entry_from_row(row: AuditRow) -> AuditEntry {
    let (
        id,
        at,
        by,
        by_nickname,
        kind,
        target,
        target_name,
        channel,
        place,
        place_name,
        role,
        role_name,
        reason,
        changes,
    ) = row;
    AuditEntry {
        id,
        at,
        by: subject(by, &by_nickname),
        kind: AuditKind::from_key(&kind),
        target: subject(target, &target_name),
        channel: channel.map(|kind| kind_from_sql(&kind)),
        place: place.map(|id| subject(id, &place_name.unwrap_or_default())),
        role: role.map(|id| subject(id, &role_name.unwrap_or_default())),
        reason,
        // Who did what to whom still counts if these can't be read.
        changes: serde_json::from_str(&changes).unwrap_or_default(),
    }
}

/// Someone or something with an id, as it's called now.
pub fn subject(id: impl ToString, name: &str) -> AuditSubject {
    AuditSubject { id: id.to_string(), name: name.to_owned() }
}

pub fn person(user: &UserInfo) -> AuditSubject {
    subject(&user.uid, &user.nickname)
}

/// An entry with only what they all have. It gets its id when it's stored.
pub fn entry(by: AuditSubject, kind: AuditKind, target: AuditSubject) -> AuditEntry {
    AuditEntry {
        id: 0,
        at: now(),
        by,
        kind,
        target,
        channel: None,
        place: None,
        role: None,
        reason: String::new(),
        changes: Vec::new(),
    }
}

/// `None` if nothing changed.
pub fn change(field: AuditField, old: impl ToString, new: impl ToString) -> Option<AuditChange> {
    let (old, new) = (old.to_string(), new.to_string());
    (old != new).then_some(AuditChange { field, permission: Permissions::NONE, old, new })
}

/// What an edit changed about a channel, given it as stored before and after.
pub fn channel_changes(old: &Channel, new: &Channel) -> Vec<AuditChange> {
    [
        change(AuditField::Name, &old.name, &new.name),
        change(AuditField::Topic, &old.topic, &new.topic),
        change(AuditField::SlowMode, old.slow_mode_secs, new.slow_mode_secs),
        change(AuditField::Bitrate, old.voice.bitrate, new.voice.bitrate),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// One change for each permission `new` treats differently from `old`.
pub fn override_changes(old: Overwrite, new: Overwrite) -> Vec<AuditChange> {
    let state = |o: Overwrite, permission| {
        if o.deny.contains(permission) {
            DENY
        } else if o.allow.contains(permission) {
            ALLOW
        } else {
            INHERIT
        }
    };
    fireside_proto::CHANNEL_PERMISSIONS
        .iter()
        .filter_map(|p| {
            let changed = change(AuditField::Permission, state(old, p.perm), state(new, p.perm))?;
            Some(AuditChange { permission: p.perm, ..changed })
        })
        .collect()
}

/// The words AutoMod's list lost and gained, or `gained` alone for those found in a message.
pub fn word_changes(lost: &[String], gained: &[String]) -> Vec<AuditChange> {
    let word = |old: &str, new: &str| change(AuditField::Word, old, new);
    let more = |words: &[String]| words.len().saturating_sub(MAX_WORDS);
    let lost_words = lost.iter().take(MAX_WORDS).filter_map(|w| word(w, ""));
    let gained_words = gained.iter().take(MAX_WORDS).filter_map(|w| word("", w));
    let rest = (more(lost) + more(gained) > 0).then(|| AuditChange {
        field: AuditField::MoreWords,
        permission: Permissions::NONE,
        old: more(lost).to_string(),
        new: more(gained).to_string(),
    });
    lost_words.chain(gained_words).chain(rest).collect()
}

impl Ctx {
    /// Stores an entry for something that was just done, and tells everyone who may read the log.
    /// Call with `audit_lock` held.
    pub async fn log_action(&self, mut entry: AuditEntry) {
        store(&self.db.pool, &mut entry).await;
        self.tell_logged(entry);
    }

    /// Tells everyone who may read the log of an entry that was just stored, if it could be. Call with
    /// `audit_lock` held since before it was.
    pub fn tell_logged(&self, entry: AuditEntry) {
        if entry.id == 0 {
            return;
        }
        let may_read = |u: &UserInfo| self.acting_permissions(u).has(Permissions::VIEW_AUDIT_LOG);
        self.hub.broadcast_if(&ServerMsg::AuditLogged(entry), may_read);
    }

    /// Tells them of what was stored since the last time, up to entry `newest`, with nobody on the
    /// server behind it: by the host's command line, or because a timeout's time was up.
    pub async fn tell_what_the_host_did(&self, newest: i64) -> anyhow::Result<()> {
        let _guard = self.audit_lock.lock().await;
        for entry in self.db.nobodys_audit_entries(self.audit_told.load(Ordering::Relaxed), newest).await? {
            self.tell_logged(entry);
        }
        self.audit_told.fetch_max(newest, Ordering::Relaxed);
        Ok(())
    }
}

/// Drops entries that are too old or too many, now and every hour after.
pub async fn purge_loop(ctx: Arc<Ctx>) {
    let mut tick = tokio::time::interval(PURGE_EVERY);
    loop {
        tick.tick().await;
        match ctx.db.purge_audit_log(now() - i64::from(KEPT_DAYS) * 86_400, MAX_ENTRIES).await {
            Ok(0) => {}
            Ok(n) => tracing::info!("dropped {n} old audit log entries"),
            Err(e) => tracing::warn!("dropping old audit log entries: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use fireside_proto::audit::{AuditField as Field, AuditKind as Kind, SINCE};
    use fireside_proto::{
        AdminAction, CategoryId, ChannelId, ChannelKind, ClientMsg, EVERYONE_ROLE, RoleId, VoiceSettings,
    };

    use super::*;
    use crate::conn::tests::{Device, Server, server};

    /// The Administrator role the first migration makes.
    const ADMIN_ROLE: RoleId = 1;

    async fn role(ctx: &Ctx, name: &str, permissions: Permissions) -> RoleId {
        let id = ctx.db.create_role(name, None, permissions, false, false).await.unwrap();
        ctx.reload_roles().await.unwrap();
        id
    }

    fn channel(ctx: &Ctx, name: &str) -> Channel {
        ctx.channels().iter().find(|c| c.name == name).unwrap_or_else(|| panic!("no #{name}")).clone()
    }

    async fn category(ctx: &Ctx, name: &str) -> CategoryId {
        ctx.db.categories().await.unwrap().into_iter().find(|c| c.name == name).unwrap().id
    }

    fn update(c: &Channel) -> AdminAction {
        AdminAction::UpdateChannel {
            channel: c.id,
            name: c.name.clone(),
            voice: c.voice,
            topic: c.topic.clone(),
            slow_mode_secs: c.slow_mode_secs,
        }
    }

    fn overwrite(channel: ChannelId, role: RoleId, allow: Permissions, deny: Permissions) -> AdminAction {
        AdminAction::SetChannelOverwrite { channel, role, change: fireside_proto::CHANNEL_PERMISSIONS, allow, deny }
    }

    fn heard(device: &mut Device) -> Vec<AuditEntry> {
        let entry = |m| if let ServerMsg::AuditLogged(entry) = m { Some(entry) } else { None };
        device.received().into_iter().filter_map(entry).collect()
    }

    /// Everything stored, oldest first.
    async fn stored(s: &Server) -> Vec<AuditEntry> {
        let (mut before, mut all) = (None, Vec::new());
        loop {
            let (page, next) = s.ctx.db.audit_page(before, AuditFilter::All).await.unwrap();
            all.extend(page);
            before = next;
            if before.is_none() {
                all.reverse();
                return all;
            }
        }
    }

    /// Does `action` and returns the entry it left, which `device` was told of as it's stored.
    async fn logged(s: &Server, device: &mut Device, action: AdminAction) -> AuditEntry {
        let had = stored(s).await.len();
        device.received();
        device.send(ClientMsg::Admin(action.clone())).await;
        let told = heard(device);
        assert_eq!(stored(s).await[had..], told, "{action:?}");
        assert_eq!(told.len(), 1, "{action:?}");
        told.into_iter().next().unwrap()
    }

    /// Does `action`, which leaves no entry, and returns what it was refused with, if it was.
    async fn unlogged(s: &Server, device: &mut Device, action: AdminAction) -> Option<String> {
        let had = stored(s).await;
        device.received();
        device.send(ClientMsg::Admin(action.clone())).await;
        assert_eq!(stored(s).await, had, "{action:?}");
        device.received().into_iter().find_map(|m| match m {
            ServerMsg::Error { message } => Some(message),
            ServerMsg::AuditLogged(entry) => panic!("{action:?} was told of: {entry:?}"),
            _ => None,
        })
    }

    /// `got` is what `by` did to `target`, with nothing else in it but what `rest` sets.
    #[track_caller]
    fn assert_entry(
        got: AuditEntry,
        by: &str,
        kind: Kind,
        target: (impl ToString, &str),
        rest: impl Fn(&mut AuditEntry),
    ) {
        assert!((now() - got.at).abs() < 60, "{got:?}");
        let mut expected = entry(subject(by, by), kind, subject(target.0, target.1));
        rest(&mut expected);
        // Each test's own entries are told apart by these.
        (expected.id, expected.at) = (got.id, got.at);
        assert_eq!(got, expected);
    }

    fn changed(field: Field, old: &str, new: &str) -> AuditChange {
        AuditChange { field, permission: Permissions::NONE, old: old.into(), new: new.into() }
    }

    fn flipped(permission: Permissions, old: &str, new: &str) -> AuditChange {
        AuditChange { field: Field::Permission, permission, old: old.into(), new: new.into() }
    }

    #[tokio::test]
    async fn kicks_bans_and_lifted_bans_are_logged() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let ash = Device::connect(&s.ctx, "ash", false).await;
        let _phone = Device::connect(&s.ctx, "ash", false).await;
        let kick = AdminAction::Kick { session: ash.session(), reason: " too\nloud ".into() };
        let got = logged(&s, &mut admin, kick).await;
        assert_entry(got, "admin", Kind::Kick, ("ash", "ash"), |e| e.reason = "too loud".into());

        let ash = Device::connect(&s.ctx, "ash", false).await;
        let got = logged(&s, &mut admin, AdminAction::Ban { session: ash.session(), reason: String::new() }).await;
        assert_entry(got, "admin", Kind::Ban, ("ash", "ash"), |_| {});
        let got = logged(&s, &mut admin, AdminAction::Unban { uid: "ash".into() }).await;
        assert_entry(got, "admin", Kind::Unban, ("ash", "ash"), |_| {});
        // Someone who isn't connected.
        let got = logged(&s, &mut admin, AdminAction::BanMember { uid: "ash".into(), reason: "spam".into() }).await;
        assert_entry(got, "admin", Kind::Ban, ("ash", "ash"), |e| e.reason = "spam".into());
    }

    #[tokio::test]
    async fn channel_changes_are_logged_with_what_changed() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let text = category(&s.ctx, "Text channels").await;
        for (name, kind) in [("raids", ChannelKind::Text), ("Den", ChannelKind::Voice)] {
            let make = AdminAction::CreateChannel { name: format!(" {name} "), kind, category: Some(text) };
            let got = logged(&s, &mut admin, make).await;
            let id = channel(&s.ctx, name).id;
            assert_entry(got, "admin", Kind::ChannelCreated, (id, name), |e| e.channel = Some(kind));
        }

        // Everything at once, under the name it had.
        let raids = channel(&s.ctx, "raids");
        let edit = Channel { name: "dungeons".into(), topic: "Bring food".into(), slow_mode_secs: 30, ..raids.clone() };
        let got = logged(&s, &mut admin, update(&edit)).await;
        assert_entry(got, "admin", Kind::ChannelUpdated, (raids.id, "raids"), |e| {
            e.channel = Some(ChannelKind::Text);
            e.changes = vec![
                changed(Field::Name, "raids", "dungeons"),
                changed(Field::Topic, "", "Bring food"),
                changed(Field::SlowMode, "0", "30"),
            ];
        });
        // Out of range: what was stored is what's logged.
        let den = channel(&s.ctx, "Den");
        let old = den.voice.bitrate.to_string();
        let edit = Channel {
            voice: VoiceSettings { bitrate: u32::MAX, ..den.voice },
            slow_mode_secs: u32::MAX,
            ..den.clone()
        };
        let got = logged(&s, &mut admin, update(&edit)).await;
        let new = channel(&s.ctx, "Den");
        let (slow, bitrate) = (new.slow_mode_secs.to_string(), new.voice.bitrate.to_string());
        assert!(new.slow_mode_secs < u32::MAX && new.voice.bitrate < u32::MAX);
        assert_entry(got, "admin", Kind::ChannelUpdated, (den.id, "Den"), |e| {
            e.channel = Some(ChannelKind::Voice);
            e.changes = vec![changed(Field::SlowMode, "0", &slow), changed(Field::Bitrate, &old, &bitrate)];
        });
        // The same again is as good as leaving it alone.
        assert_eq!(unlogged(&s, &mut admin, update(&edit)).await, None);

        let mv = |category, index| AdminAction::MoveChannel { channel: den.id, category, index };
        let voice = category(&s.ctx, "Voice channels").await;
        for (to, index, changes) in [
            (Some(text), 0, vec![]),
            (Some(voice), 1, vec![changed(Field::Category, "Text channels", "Voice channels")]),
            (None, 0, vec![changed(Field::Category, "Voice channels", "")]),
            (Some(text), 9, vec![changed(Field::Category, "", "Text channels")]),
        ] {
            let got = logged(&s, &mut admin, mv(to, index)).await;
            assert_entry(got, "admin", Kind::ChannelMoved, (den.id, "Den"), |e| {
                e.channel = Some(ChannelKind::Voice);
                e.changes = changes.clone();
            });
            assert_eq!(unlogged(&s, &mut admin, mv(to, index)).await, None, "it's there already");
        }

        let got = logged(&s, &mut admin, AdminAction::DeleteChannel { channel: den.id }).await;
        assert_entry(got, "admin", Kind::ChannelDeleted, (den.id, "Den"), |e| e.channel = Some(ChannelKind::Voice));
    }

    #[tokio::test]
    async fn an_override_is_logged_by_the_permissions_it_flipped() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mods = role(&s.ctx, "Mods", Permissions::NONE).await;
        let general = channel(&s.ctx, "general").id;
        let (send, files, view) = (Permissions::SEND_MESSAGES, Permissions::ATTACH_FILES, Permissions::VIEW_CHANNELS);
        for (allow, deny, changes) in [
            (send | files, Permissions::NONE, vec![(send, INHERIT, ALLOW), (files, INHERIT, ALLOW)]),
            (files, send | view, vec![(view, INHERIT, DENY), (send, ALLOW, DENY)]),
            (Permissions::NONE, view, vec![(send, DENY, INHERIT), (files, ALLOW, INHERIT)]),
        ] {
            let set = overwrite(general, mods, allow, deny);
            let mut got = logged(&s, &mut admin, set.clone()).await;
            // In whichever order the permissions are listed.
            got.changes.sort_by_key(|c| c.permission.0);
            let mut changes: Vec<_> = changes.into_iter().map(|(p, old, new)| flipped(p, old, new)).collect();
            changes.sort_by_key(|c| c.permission.0);
            assert_entry(got, "admin", Kind::ChannelPermissions, (general, "general"), |e| {
                e.channel = Some(ChannelKind::Text);
                e.role = Some(subject(mods, "Mods"));
                e.changes = changes.clone();
            });
            assert_eq!(unlogged(&s, &mut admin, set).await, None);
        }
    }

    #[tokio::test]
    async fn category_changes_are_logged() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let got = logged(&s, &mut admin, AdminAction::CreateCategory { name: "Info".into() }).await;
        let id = category(&s.ctx, "Info").await;
        assert_entry(got, "admin", Kind::CategoryCreated, (id, "Info"), |_| {});

        let rename = AdminAction::RenameCategory { category: id, name: "Read me".into() };
        let got = logged(&s, &mut admin, rename.clone()).await;
        assert_entry(got, "admin", Kind::CategoryRenamed, (id, "Info"), |e| {
            e.changes = vec![changed(Field::Name, "Info", "Read me")];
        });
        assert_eq!(unlogged(&s, &mut admin, rename).await, None);

        let to_the_end = AdminAction::MoveCategory { category: id, index: 99 };
        assert_eq!(unlogged(&s, &mut admin, to_the_end).await, None, "it's last already");
        let to_the_top = AdminAction::MoveCategory { category: id, index: 0 };
        let got = logged(&s, &mut admin, to_the_top.clone()).await;
        assert_entry(got, "admin", Kind::CategoryMoved, (id, "Read me"), |_| {});
        assert_eq!(unlogged(&s, &mut admin, to_the_top).await, None);

        let got = logged(&s, &mut admin, AdminAction::DeleteCategory { category: id }).await;
        assert_entry(got, "admin", Kind::CategoryDeleted, (id, "Read me"), |_| {});
    }

    #[tokio::test]
    async fn what_was_refused_isnt_logged() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        // Reads the log, but may do nothing it's about.
        let reader = role(&s.ctx, "Reader", Permissions::VIEW_AUDIT_LOG).await;
        let mut misty = Device::with_roles(&s.ctx, "misty", &[reader]).await;
        let ash = Device::connect(&s.ctx, "ash", false).await;
        let general = channel(&s.ctx, "general");
        let text = category(&s.ctx, "Text channels").await;
        let renamed = Channel { name: "mine".into(), ..general.clone() };
        let retopiced = Channel { topic: "mine".into(), ..general.clone() };
        for action in [
            AdminAction::Kick { session: ash.session(), reason: String::new() },
            AdminAction::Ban { session: ash.session(), reason: String::new() },
            AdminAction::BanMember { uid: "ash".into(), reason: String::new() },
            AdminAction::Unban { uid: "ash".into() },
            AdminAction::CreateChannel { name: "mine".into(), kind: ChannelKind::Text, category: None },
            update(&renamed),
            update(&retopiced),
            AdminAction::DeleteChannel { channel: general.id },
            AdminAction::MoveChannel { channel: general.id, category: None, index: 0 },
            overwrite(general.id, EVERYONE_ROLE, Permissions::NONE, Permissions::SEND_MESSAGES),
            AdminAction::CreateCategory { name: "mine".into() },
            AdminAction::RenameCategory { category: text, name: "mine".into() },
            AdminAction::DeleteCategory { category: text },
            AdminAction::MoveCategory { category: text, index: 9 },
        ] {
            assert!(unlogged(&s, &mut misty, action.clone()).await.is_some(), "{action:?} was refused");
        }
        // With every permission, but nothing to do it to, or against the rules.
        for action in [
            AdminAction::Kick { session: admin.session(), reason: String::new() },
            AdminAction::BanMember { uid: "nobody".into(), reason: String::new() },
            AdminAction::Unban { uid: "ash".into() },
            AdminAction::DeleteChannel { channel: general.id },
            AdminAction::DeleteChannel { channel: 999 },
            AdminAction::MoveChannel { channel: 999, category: None, index: 0 },
            AdminAction::MoveChannel { channel: general.id, category: Some(999), index: 0 },
            AdminAction::RenameCategory { category: 999, name: "mine".into() },
            AdminAction::DeleteCategory { category: 999 },
            AdminAction::MoveCategory { category: 999, index: 0 },
        ] {
            assert!(unlogged(&s, &mut admin, action.clone()).await.is_some(), "{action:?} was refused");
        }
    }

    /// What a page request got: the entries, or why not.
    async fn read(device: &mut Device) -> Result<Vec<AuditEntry>, String> {
        device.received();
        device.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::All }).await;
        match device.received().as_slice() {
            [ServerMsg::AuditLog { before: None, filter: AuditFilter::All, entries, next: None }] => {
                Ok(entries.clone())
            }
            [ServerMsg::Error { message }] => Err(message.clone()),
            other => panic!("{other:?}"),
        }
    }

    /// By what they may do now: it covers channels they can't see, and goes with the permission.
    #[tokio::test]
    async fn only_people_with_the_permission_read_it_or_hear_of_entries() {
        let s = server().await;
        let reader = role(&s.ctx, "Reader", Permissions::VIEW_AUDIT_LOG).await;
        let group = role(&s.ctx, "Managers", Permissions::SERVER_MANAGEMENT).await;
        let others = Permissions::ALL
            .difference(Permissions::ADMINISTRATOR | Permissions::SERVER_MANAGEMENT | Permissions::VIEW_AUDIT_LOG);
        let mods = role(&s.ctx, "Mods", others).await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut misty = Device::with_roles(&s.ctx, "misty", &[reader]).await;
        let mut brock = Device::with_roles(&s.ctx, "brock", &[group]).await;
        let mut oak = Device::with_roles(&s.ctx, "oak", &[mods]).await;
        let mut gary = Device::connect(&s.ctx, "gary", false).await;
        admin
            .send(ClientMsg::Admin(AdminAction::CreateChannel {
                name: "staff".into(),
                kind: ChannelKind::Text,
                category: None,
            }))
            .await;
        let staff = channel(&s.ctx, "staff");
        let hide = overwrite(staff.id, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS);
        admin.send(ClientMsg::Admin(hide)).await;
        for device in [&mut admin, &mut misty, &mut brock, &mut oak, &mut gary] {
            device.received();
        }

        let secret = Channel { topic: "sekrit".into(), ..staff.clone() };
        admin.send(ClientMsg::Admin(update(&secret))).await;
        for device in [&mut admin, &mut misty, &mut brock] {
            assert_eq!(heard(device).len(), 1);
            assert_eq!(read(device).await.unwrap().len(), 3);
        }
        for device in [&mut oak, &mut gary] {
            let msgs = format!("{:?}", device.received());
            assert!(!msgs.contains("sekrit") && !msgs.contains("AuditLogged"), "{msgs}");
            assert_eq!(read(device).await.unwrap_err(), "you need the View audit log permission to do that");
        }

        // Taken away while they're connected.
        admin
            .send(ClientMsg::Admin(AdminAction::SetMemberRole { uid: "misty".into(), role: reader, granted: false }))
            .await;
        assert!(!admin.received().iter().any(|m| matches!(m, ServerMsg::Error { .. })));
        misty.received();
        admin.send(ClientMsg::Admin(update(&staff))).await;
        assert_eq!(heard(&mut misty), []);
        assert!(read(&mut misty).await.is_err());
        // Nor does someone hear of their own ban, even with the permission.
        assert_eq!(heard(&mut brock).len(), 1);
        admin.send(ClientMsg::Admin(AdminAction::BanMember { uid: "brock".into(), reason: "bye".into() })).await;
        assert_eq!(heard(&mut brock), []);
        assert_eq!(heard(&mut admin).len(), 2);
    }

    #[tokio::test]
    async fn older_clients_hear_nothing_and_leave_the_permission_alone() {
        for version in [fireside_proto::VOICE_CHAT_SINCE - 1, fireside_proto::integration::SINCE - 1, SINCE - 1] {
            let s = server().await;
            let readers = role(&s.ctx, "Readers", Permissions::VIEW_AUDIT_LOG).await;
            let mut old = Device::connect(&s.ctx, "old", true).await.speaking(version);
            old.send(ClientMsg::Admin(AdminAction::CreateCategory { name: "Info".into() })).await;
            old.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::All }).await;
            let msgs = old.received();
            assert!(!msgs.iter().any(|m| matches!(m, ServerMsg::AuditLogged(_) | ServerMsg::AuditLog { .. })));
            assert_eq!(stored(&s).await.len(), 1, "what they do is still logged");

            // Saving a role as they see it, which is without this.
            let save = AdminAction::UpdateRole {
                role: readers,
                name: "Readers".into(),
                color: None,
                permissions: Permissions::KICK_MEMBERS,
                hoist: false,
                mentionable: false,
                icon: None,
                color_end: None,
            };
            let permissions = |ctx: &Ctx| ctx.roles().iter().find(|r| r.id == readers).map(|r| r.permissions).unwrap();
            old.send(ClientMsg::Admin(save.clone())).await;
            assert_eq!(permissions(&s.ctx), Permissions::KICK_MEMBERS | Permissions::VIEW_AUDIT_LOG, "{version}");
            Device::connect(&s.ctx, "new", true).await.send(ClientMsg::Admin(save)).await;
            assert_eq!(permissions(&s.ctx), Permissions::KICK_MEMBERS);
        }
    }

    async fn add(ctx: &Ctx, kind: Kind, at: i64) -> i64 {
        let entry = AuditEntry { at, ..entry(subject("admin", "admin"), kind, subject("1", "it")) };
        add_entry(&ctx.db.pool, &entry).await.unwrap()
    }

    #[tokio::test]
    async fn it_comes_in_pages_newest_first() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        // Exactly two pages of members' entries, and more than two of the rest.
        let mut ids = Vec::new();
        for i in 0..PAGE * 2 {
            for kind in [[Kind::Kick, Kind::Ban, Kind::Unban][i % 3], Kind::ALL[3 + i % 9]] {
                ids.push((add(&s.ctx, kind, now()).await, kind));
            }
        }
        ids.push((add(&s.ctx, Kind::ChannelMoved, now()).await, Kind::ChannelMoved));
        // Something a newer server logged, before this one was put back.
        let query = "UPDATE audit_log SET kind = 'moon_landing' WHERE id = ?";
        sqlx::query(query).bind(ids[1].0).execute(&s.ctx.db.pool).await.unwrap();
        ids[1].1 = Kind::Unknown;
        ids.reverse();

        for filter in [AuditFilter::All, AuditFilter::Members, AuditFilter::Channels] {
            let (mut before, mut listed, mut sizes) = (None, Vec::new(), Vec::new());
            loop {
                admin.received();
                admin.send(ClientMsg::FetchAuditLog { before, filter }).await;
                let Some(ServerMsg::AuditLog { before: b, filter: f, entries, next }) = admin.received().pop() else {
                    panic!()
                };
                assert_eq!((b, f), (before, filter));
                sizes.push(entries.len());
                listed.extend(entries.into_iter().map(|e| (e.id, e.kind)));
                before = next;
                if before.is_none() {
                    break;
                }
            }
            let expected: Vec<_> = ids.iter().copied().filter(|(_, kind)| filter.includes(*kind)).collect();
            assert_eq!(listed, expected, "{filter:?}");
            let full = expected.len() / PAGE;
            assert_eq!(sizes[..full], vec![PAGE; full]);
            assert_eq!(sizes[full..], [expected.len() % PAGE], "a full last page has an empty one after it");
        }
    }

    #[tokio::test]
    async fn an_entry_that_cant_be_read_doesnt_take_the_page_with_it() {
        let s = server().await;
        for _ in 0..PAGE + 2 {
            add(&s.ctx, Kind::ChannelUpdated, now()).await;
        }
        let last = PAGE as i64 + 2;
        for (sql, id) in [
            ("UPDATE audit_log SET changes = '[{' WHERE id = ?", last),
            ("UPDATE audit_log SET at = 'noon' WHERE id = ?", last - 1),
            // The one that ends the page.
            ("UPDATE audit_log SET reason = x'FF' WHERE id = ?", 3),
        ] {
            sqlx::query(sql).bind(id).execute(&s.ctx.db.pool).await.unwrap();
        }
        let (page, next) = s.ctx.db.audit_page(None, AuditFilter::All).await.unwrap();
        assert_eq!((page.len(), page[0].id, page[0].changes.len(), page[1].id), (PAGE - 2, last, 0, last - 2));
        assert_eq!(next, Some(3));
        let (page, next) = s.ctx.db.audit_page(next, AuditFilter::All).await.unwrap();
        assert_eq!((page.iter().map(|e| e.id).collect::<Vec<_>>(), next), (vec![2, 1], None));
    }

    /// The kinds that can be few are found by their index, however many channel changes there are.
    #[tokio::test]
    async fn the_members_and_automod_pages_use_their_index() {
        let s = server().await;
        for (filter, index) in
            [(AuditFilter::Members, "INDEX audit_log_members"), (AuditFilter::Automod, "INDEX audit_log_automod")]
        {
            let query = page_query(None, filter).sql().as_str().to_owned();
            let plan: Vec<(i64, i64, i64, String)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {query}")))
                    .bind(i64::MAX)
                    .bind(PAGE as i64)
                    .fetch_all(&s.ctx.db.pool)
                    .await
                    .unwrap();
            let steps: Vec<&str> = plan.iter().map(|(.., step)| step.as_str()).collect();
            assert!(steps.len() == 1 && steps[0].contains(index), "{steps:?}");
        }
    }

    #[tokio::test]
    async fn old_entries_and_the_oldest_of_too_many_are_dropped() {
        let s = server().await;
        let ids = async || stored(&s).await.iter().map(|e| e.id).collect::<Vec<_>>();
        for at in [10, 20, 30, 40, 50] {
            add(&s.ctx, Kind::Kick, at).await;
        }
        assert_eq!(s.ctx.db.purge_audit_log(20, 5).await.unwrap(), 1);
        assert_eq!(ids().await, [2, 3, 4, 5], "one from the cutoff stays");
        assert_eq!(s.ctx.db.purge_audit_log(0, 4).await.unwrap(), 0);
        assert_eq!(s.ctx.db.purge_audit_log(0, 3).await.unwrap(), 1);
        assert_eq!(ids().await, [3, 4, 5]);
        // Ids aren't used again, even once they're all gone.
        assert_eq!(s.ctx.db.purge_audit_log(100, 3).await.unwrap(), 3);
        assert_eq!(add(&s.ctx, Kind::Kick, 60).await, 6);

        // As the server does it when it starts.
        let recent = now() - i64::from(KEPT_DAYS) * 86_400 + 3600;
        add(&s.ctx, Kind::Ban, recent).await;
        let purge = tokio::spawn(purge_loop(s.ctx.clone()));
        let gone = async {
            while ids().await != [7] {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), gone).await.expect("the old one went");
        purge.abort();
    }

    #[tokio::test]
    async fn entries_outlive_what_they_name() {
        let mut s = server().await;
        let mods = role(&s.ctx, "Mods", Permissions::EDIT_CHANNELS | Permissions::DELETE_CHANNELS).await;
        let helpers = role(&s.ctx, "Helpers", Permissions::NONE).await;
        s.ctx.db.move_role(mods, 2).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut brock = Device::with_roles(&s.ctx, "brock", &[mods]).await;
        let lounge = channel(&s.ctx, "Lounge").id;
        let deny = overwrite(lounge, helpers, Permissions::NONE, Permissions::SEND_MESSAGES);
        brock.send(ClientMsg::Admin(deny)).await;
        brock.send(ClientMsg::Admin(AdminAction::DeleteChannel { channel: lounge })).await;
        brock.disconnect();
        let before = stored(&s).await;
        assert_eq!(before.iter().map(|e| e.kind).collect::<Vec<_>>(), [Kind::ChannelPermissions, Kind::ChannelDeleted]);

        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        admin.send(ClientMsg::Admin(AdminAction::DeleteRole { role: helpers })).await;
        assert_eq!(s.ctx.db.prune_members(&["brock".into()], now() + 60).await.unwrap(), ["brock"]);
        s.restart().await;
        assert_eq!(stored(&s).await, before);
        let gone = &before[0];
        assert_eq!((gone.by.name.as_str(), gone.target.name.as_str()), ("brock", "Lounge"));
        assert_eq!(gone.role, Some(subject(helpers, "Helpers")));
    }

    /// What it's about has happened, whether or not it can be noted.
    #[tokio::test]
    async fn a_log_that_cant_be_written_stops_nothing() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let ash = Device::connect(&s.ctx, "ash", false).await;
        sqlx::query("DROP TABLE audit_log").execute(&s.ctx.db.pool).await.unwrap();
        admin.received();
        admin.send(ClientMsg::Admin(AdminAction::CreateCategory { name: "Info".into() })).await;
        admin.send(ClientMsg::Admin(AdminAction::Ban { session: ash.session(), reason: String::new() })).await;
        category(&s.ctx, "Info").await;
        assert!(s.ctx.db.ban_of("ash").await.unwrap().is_some());
        let msgs = admin.received();
        assert!(msgs.iter().any(|m| matches!(m, ServerMsg::CategoriesUpdated(_))));
        assert!(msgs.iter().any(|m| matches!(m, ServerMsg::BanAdded(_))));
        assert!(!msgs.iter().any(|m| matches!(m, ServerMsg::Error { .. } | ServerMsg::AuditLogged(_))));
    }

    /// Edits made at the same moment are logged as they really followed each other, and whoever
    /// opens the log meanwhile misses none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn edits_at_once_are_logged_in_turn() {
        let s = server().await;
        let mut admins = Vec::new();
        for uid in ["admin", "oak"] {
            admins.push(Device::connect(&s.ctx, uid, true).await);
        }
        let mut misty = Device::with_roles(&s.ctx, "misty", &[ADMIN_ROLE]).await;
        let general = channel(&s.ctx, "general");
        let rounds = 25;
        let edits: Vec<_> = admins
            .into_iter()
            .enumerate()
            .map(|(who, mut device)| {
                let general = general.clone();
                tokio::spawn(async move {
                    for i in 0..rounds {
                        let edit = Channel { name: format!("n{who}-{i}"), ..general.clone() };
                        device.send(ClientMsg::Admin(update(&edit))).await;
                    }
                })
            })
            .collect();
        while stored(&s).await.len() < rounds / 2 {
            tokio::task::yield_now().await;
        }
        misty.received();
        misty.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::All }).await;
        for edit in edits {
            edit.await.unwrap();
        }

        let all = stored(&s).await;
        assert_eq!(all.len(), rounds * 2);
        let mut name = general.name;
        for entry in &all {
            assert_eq!((&entry.target.name, &entry.changes[0].old), (&name, &name));
            name.clone_from(&entry.changes[0].new);
        }
        assert_eq!(channel(&s.ctx, &name).id, general.id);

        // The page and what they're told of from when they asked, with nothing between them.
        let mut seen = std::collections::BTreeSet::new();
        let mut told = Vec::new();
        for msg in misty.received() {
            match msg {
                ServerMsg::AuditLog { entries, .. } => {
                    seen.extend(entries.into_iter().map(|e| e.id));
                }
                ServerMsg::AuditLogged(entry) => told.push(entry.id),
                _ => {}
            }
        }
        assert!(told.is_sorted(), "in the order they're stored");
        seen.extend(told);
        assert_eq!(seen, (1..=all.last().unwrap().id).collect());
    }
}
