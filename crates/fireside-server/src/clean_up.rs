//! Deleting channels, however much was said in them.
//!
//! A channel goes at once, with everything small that belongs to it. Its messages and files stay
//! behind without one, where nothing finds them: whatever is asked for is asked for by channel. Then
//! [`run`] deletes those a few at a time, so nobody's message has to wait for it. That a message's
//! channel is gone is also how what's left is found when the server was stopped meanwhile.
//! Migrations run before that, so one that copies `messages` or `attachments` to a new table has to
//! leave out those without a channel: the new table's foreign keys wouldn't take them. And one that
//! replaces `attachments` has to copy `attachment_previews` and drop that first, then make it and its
//! trigger again: dropping a table deletes its rows, and every preview still there would go with them,
//! its file too.
//!
//! Most of the work is getting their words out of the search index. It normally looks up and takes
//! out each word of each message as it's deleted (`secure-delete`, see migration 0022). For a lot of
//! messages it's many times quicker to only note there that they're gone, and then have the index
//! rewritten without them, which also goes in steps. Until that's done the database's `user_version`,
//! which nothing else uses, says so ([`TO_PURGE`]).
//!
//! SQLite overwrites what's deleted, but not the copies it leaves where it moves the rows next to
//! that. So messages are blanked first, and only deleted once those after them are blank too. Copies
//! it left when a message was changed or deleted earlier can't be found, and stay until it writes there.

use std::sync::Arc;
use std::time::{Duration, Instant};

use fireside_proto::ChannelId;
use sqlx::sqlite::{SqliteConnection, SqliteSynchronous};
use sqlx::{ConnectOptions, Connection};

use crate::Ctx;
use crate::db::Db;

/// With no more messages than this, a channel is deleted with everything in it in one go.
const FEW: i64 = 20;
/// What goes with a channel straight away: whatever refers to one, but for messages and attachments.
const BELONGINGS: [&str; 6] =
    ["app_channels", "channel_overwrites", "held_messages", "last_commands", "read_positions", "webhooks"];
/// Files or blank messages deleted in one step, or messages blanked that are only noted as gone in
/// the index.
const BATCH: i64 = 100;
/// Messages blanked in one step along with their words in the index.
const SECURE_BATCH: i64 = 10;
/// How many messages after those being deleted have to be blank: more than fit in the two pages from
/// which SQLite may move some.
const AHEAD: i64 = 200;
/// Deleting a message's words takes about as long as rewriting the index for this many messages.
const REWRITTEN: i64 = 300;
/// Pages of the index written in one step. Tests have little to index, and are to see several steps.
const PAGES: i64 = if cfg!(test) { 10 } else { 100 };
/// How long to wait after something went wrong.
const RETRY: Duration = Duration::from_secs(60);

/// `user_version` while the index may have words of deleted messages in it.
const TO_PURGE: i64 = 1;
/// `user_version` while it's being rewritten without them.
const PURGING: i64 = 2;

/// Blanks the messages that `WHERE` picks where they are, which takes their words out of the index.
const BLANK: &str = "UPDATE messages SET body = printf('%*s', octet_length(body), '') WHERE";

/// The lowest id of a channel that's gone but has messages or files. Goes from one channel to the
/// next in the indexes, so it takes no longer for there being many messages.
const GONE: &str = "WITH RECURSIVE
    m(id) AS (SELECT MIN(channel_id) FROM messages UNION ALL
              SELECT (SELECT MIN(channel_id) FROM messages WHERE channel_id > m.id) FROM m WHERE m.id IS NOT NULL),
    a(id) AS (SELECT MIN(channel_id) FROM attachments UNION ALL
              SELECT (SELECT MIN(channel_id) FROM attachments WHERE channel_id > a.id) FROM a WHERE a.id IS NOT NULL)
    SELECT MIN(id) FROM (SELECT id FROM m UNION ALL SELECT id FROM a)
    WHERE id IS NOT NULL AND id NOT IN (SELECT id FROM channels)";

impl Db {
    /// Deletes a channel. If there's much in it, [`run`] has to be woken for the rest.
    pub async fn delete_channel(&self, id: ChannelId) -> anyhow::Result<bool> {
        let (messages,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM (SELECT 1 FROM messages WHERE channel_id = ? LIMIT ?)")
                .bind(id)
                .bind(FEW + 1)
                .fetch_one(&self.pool)
                .await?;
        // On a connection of its own, as without foreign keys nothing goes along by itself.
        let options = self.pool.connect_options().as_ref().clone();
        let mut conn = options.foreign_keys(messages <= FEW).connect().await?;
        let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        for table in BELONGINGS {
            let sql = format!("DELETE FROM {table} WHERE channel_id = ?");
            sqlx::query(sqlx::AssertSqlSafe(sql)).bind(id).execute(&mut *tx).await?;
        }
        if messages <= FEW {
            let sql = format!("{BLANK} channel_id = ?");
            sqlx::query(sqlx::AssertSqlSafe(sql)).bind(id).execute(&mut *tx).await?;
        }
        let done = sqlx::query("DELETE FROM channels WHERE id = ?").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        conn.close().await?;
        Ok(done.rows_affected() > 0)
    }

    /// A connection for [`step`]. It doesn't wait for the disk, which would hold everyone up: a power
    /// cut can only undo steps, and they're done again. It does wait long for its turn to write, which
    /// it may not get for a while if a lot is being said.
    async fn cleaner(&self) -> anyhow::Result<SqliteConnection> {
        let options = self.pool.connect_options().as_ref().clone();
        Ok(options.synchronous(SqliteSynchronous::Normal).busy_timeout(RETRY).connect().await?)
    }
}

/// Cleans up after deleted channels, now and whenever [`Ctx::cleaner`] is notified.
pub async fn run(ctx: Arc<Ctx>) {
    loop {
        if let Err(e) = clean_up(&ctx).await {
            tracing::warn!("cleaning up after a deleted channel: {e:#}");
            tokio::time::sleep(RETRY).await;
            continue;
        }
        ctx.cleaner.notified().await;
    }
}

/// Deletes all that deleted channels left behind.
async fn clean_up(ctx: &Ctx) -> anyhow::Result<()> {
    let mut conn = ctx.db.cleaner().await?;
    loop {
        let start = Instant::now();
        if !step(ctx, &mut conn).await? {
            break;
        }
        // Whoever is waiting to write looks only every so often whether they can.
        tokio::time::sleep(start.elapsed().max(Duration::from_millis(5)) * 2).await;
    }
    Ok(conn.close().await?)
}

/// One step of [`clean_up`], in one transaction. False if there was nothing left to do.
async fn step(ctx: &Ctx, conn: &mut SqliteConnection) -> anyhow::Result<bool> {
    let (gone,): (Option<ChannelId>,) = sqlx::query_as(GONE).fetch_one(&mut *conn).await?;
    let (state,): (i64,) = sqlx::query_as("PRAGMA user_version").fetch_one(&mut *conn).await?;
    let Some(channel) = gone else {
        if state != 0 {
            purge(conn, state).await?;
        }
        return Ok(state != 0);
    };
    // Rewriting the index takes as long for a few messages as for many. If it has to be anyway, though,
    // the rest may as well go the quick way.
    let (rewrite,): (bool,) = sqlx::query_as(
        "SELECT ?1 <> 0 OR EXISTS (SELECT 1 FROM messages WHERE channel_id = ?2
                                   LIMIT 1 OFFSET (SELECT MAX(id) / ?3 FROM messages))",
    )
    .bind(state)
    .bind(channel)
    .bind(REWRITTEN)
    .fetch_one(&mut *conn)
    .await?;
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let files = sqlx::query(
        "DELETE FROM attachments WHERE rowid IN (SELECT rowid FROM attachments WHERE channel_id = ? LIMIT ?)",
    )
    .bind(channel)
    .bind(BATCH)
    .execute(&mut *tx)
    .await?;
    if files.rows_affected() > 0 {
        tx.commit().await?;
        ctx.attachments.sweep_soon();
        return Ok(true);
    }
    if rewrite {
        secure_delete(&mut tx, false).await?;
    }
    let sql = format!(
        "{BLANK} id IN (SELECT id FROM (SELECT id, body FROM messages WHERE channel_id = ? ORDER BY id LIMIT ?)
                        WHERE trim(body) <> '' LIMIT ?)"
    );
    let blanked = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(channel)
        .bind(BATCH + AHEAD)
        .bind(if rewrite { BATCH } else { SECURE_BATCH })
        .execute(&mut *tx)
        .await?;
    if blanked.rows_affected() == 0 {
        let sql = "DELETE FROM messages WHERE id IN (SELECT id FROM messages WHERE channel_id = ? ORDER BY id LIMIT ?)";
        sqlx::query(sql).bind(channel).bind(BATCH).execute(&mut *tx).await?;
    }
    if rewrite {
        // Only ever off within a transaction, so never for anyone else.
        secure_delete(&mut tx, true).await?;
        set_state(&mut tx, TO_PURGE).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Sets whether the index takes out the words of messages deleted from now on.
async fn secure_delete(conn: &mut SqliteConnection, on: bool) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO messages_fts(messages_fts, rank) VALUES ('secure-delete', ?)")
        .bind(on)
        .execute(conn)
        .await?;
    Ok(())
}

async fn set_state(conn: &mut SqliteConnection, state: i64) -> anyhow::Result<()> {
    sqlx::query(sqlx::AssertSqlSafe(format!("PRAGMA user_version = {state}"))).execute(conn).await?;
    Ok(())
}

/// Rewrites a little more of the index. The index is made of segments on levels, new ones on the
/// first, and words of deleted messages are dropped when everything is merged into the last level.
async fn purge(conn: &mut SqliteConnection, state: i64) -> anyhow::Result<()> {
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let before = structure(&mut tx).await?;
    // A negative number puts all there is so far together to be merged, a positive one goes on with that.
    if state == PURGING {
        merge(&mut tx, PAGES).await?;
    }
    let mut after = structure(&mut tx).await?;
    if after == before {
        merge(&mut tx, -PAGES).await?;
        after = structure(&mut tx).await?;
    }
    let state = match levels(&after).as_deref() {
        // The last level gets them, but not all yet.
        Some([.., (1.., _), (_, 1..)]) => PURGING,
        Some([] | [.., (_, 1..)]) => 0,
        // Another level got them, as the last was empty: everything was deleted once. Then the words
        // are kept, but there can't be much to index anew. (Or this isn't how FTS5 records it any
        // more, and indexing everything anew is sure to work.)
        _ => {
            sqlx::query("INSERT INTO messages_fts(messages_fts) VALUES ('rebuild')").execute(&mut *tx).await?;
            0
        }
    };
    set_state(&mut tx, state).await?;
    tx.commit().await?;
    Ok(())
}

async fn merge(conn: &mut SqliteConnection, pages: i64) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO messages_fts(messages_fts, rank) VALUES ('merge', ?)").bind(pages).execute(conn).await?;
    Ok(())
}

/// FTS5's record of what the index is made of.
async fn structure(conn: &mut SqliteConnection) -> anyhow::Result<Vec<u8>> {
    let (record,): (Vec<u8>,) =
        sqlx::query_as("SELECT block FROM messages_fts_data WHERE id = 10").fetch_one(conn).await?;
    Ok(record)
}

/// For each level in a [`structure`], how many segments are being merged into the next, and how many
/// there are.
fn levels(record: &[u8]) -> Option<Vec<(u64, u64)>> {
    let mut bytes = record.get(4..)?.iter();
    let mut next = || {
        let mut n = 0;
        loop {
            let byte = u64::from(*bytes.next()?);
            n = n << 7 | byte & 0x7F;
            if byte < 0x80 {
                return Some(n);
            }
        }
    };
    let [levels, _segments, _written] = [next()?, next()?, next()?];
    let level = |_| {
        let (merging, segments) = (next()?, next()?);
        // Each one's id, first page and last.
        for _ in 0..segments * 3 {
            next()?;
        }
        Some((merging, segments))
    };
    (0..levels).map(level).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use fireside_proto::attachment::CHUNK;
    use fireside_proto::{AdminAction, AttachmentId, ChannelKind, ClientMsg, SearchQuery, ServerMsg, UploadTarget};

    use super::*;
    use crate::conn::tests::{Device, Server, server};
    use crate::db::Pings;
    use crate::test_db::TempDb;

    /// In every message of the channel to delete, and nowhere else. The index leaves out what a word
    /// has in common with the one before, so [`TRACE`] is what to look for.
    const WORD: &str = "zzqxmarker";
    const TRACE: &str = "qxmarker";

    async fn run_sql(db: &Db, statements: &[&'static str]) {
        for sql in statements {
            sqlx::query(*sql).execute(&db.pool).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    async fn count(db: &Db, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&db.pool).await.unwrap()
    }

    /// Stores `count` messages by misty in each of `channels`, taking turns. Each has the channel's
    /// word one or more times, and some of its own.
    async fn post_many(db: &Db, count: i64, channels: &[(ChannelId, &str)]) {
        let channels: Vec<String> = channels.iter().map(|(id, word)| format!("[{id}, \"{word}\"]")).collect();
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO messages (channel_id, author_uid, author_nickname, body, sent_at, sent_ms, pings)
             SELECT value ->> 0, 'misty', 'misty',
                    replace(hex(zeroblob(1 + abs(random() % 8))), '00', (value ->> 1) || ' ') || hex(randomblob(4))
                        || ' ' || hex(randomblob(4)), ?2, i, 'ash'
             FROM n CROSS JOIN json_each(?3)",
        )
        .bind(count)
        .bind(crate::db::now())
        .bind(format!("[{}]", channels.join(",")))
        .execute(&db.pool)
        .await
        .unwrap();
    }

    /// A server with a channel (id 100) with `messages` in it and a bit of everything that can belong
    /// to one, and as much in another (id 101).
    async fn busy(messages: i64) -> Server {
        let mut s = server().await;
        let db = &s.ctx.db;
        for uid in ["ash", "misty"] {
            db.upsert_user(uid, &[0; 32], uid, 8).await.unwrap();
        }
        run_sql(
            db,
            &[
                "INSERT INTO channels (id, name, kind) VALUES (100, 'doomed', 'text'), (101, 'kept', 'text')",
                "INSERT INTO apps (id, name, endpoint, secret, owner_uid) VALUES (1, 'app', '', '', 'ash')",
            ],
        )
        .await;
        post_many(db, messages, &[(100, WORD), (101, "keeper")]).await;
        run_sql(
            db,
            &[
                "UPDATE messages SET reply_to = id - 2, pinned_at = 1, pinned_by_uid = 'ash' WHERE id / 2 % 25 = 1",
                "UPDATE messages SET mass_mention = 'here' WHERE id / 2 % 25 = 2",
                "INSERT INTO here_pings SELECT id, 'ash' FROM messages WHERE mass_mention = 'here'",
                "INSERT INTO reactions (message_id, uid, emoji) SELECT id, 'ash', 'x' FROM messages WHERE id % 3 = 0",
                "INSERT INTO attachments (id, file, uploader, channel_id, message_id, claimed, name, media_type, size,
                                          created_at)
                 SELECT randomblob(16), 'sent-' || id, 'ash', channel_id, id, 1, 'a', '', 5000, 1 FROM messages
                 WHERE id / 2 % 2 = 0",
                "INSERT INTO attachments (id, file, uploader, channel_id, name, media_type, size, created_at)
                 SELECT randomblob(16), 'unsent-' || id, 'ash', id, 'a', '', 5000, 1 FROM channels WHERE id >= 100",
                "INSERT INTO attachment_previews (id, attachment_id, file, size)
                 SELECT randomblob(16), id, 'preview-' || file, 900 FROM attachments WHERE rowid % 3 > 0",
                "INSERT INTO channel_overwrites SELECT id, 0, 0, 0 FROM channels WHERE id >= 100",
                "INSERT INTO webhooks (channel_id, name, secret_hash, owner_uid)
                 SELECT id, 'hook', x'00', 'ash' FROM channels WHERE id >= 100",
                "INSERT INTO app_channels SELECT 1, id FROM channels WHERE id >= 100",
                "INSERT INTO last_commands SELECT id, 'ash', 1 FROM channels WHERE id >= 100",
                "INSERT INTO read_positions SELECT 'ash', id, 1 FROM channels WHERE id >= 100",
                "INSERT INTO read_markers SELECT 'ash', 'c:' || id, 1 FROM channels WHERE id >= 100",
                "INSERT INTO scheduled_messages (author_uid, channel_id, body, send_at, created_at)
                 SELECT 'ash', id, 'later', 1, 1 FROM channels WHERE id >= 100",
            ],
        )
        .await;
        // Pinning made them longer, so SQLite moved some and may have left copies the clean-up can't find.
        run_sql(&s.ctx.db, &["VACUUM"]).await;
        s.restart().await;
        s
    }

    /// Everything in the database: each table's rows, and each word in the index with where it is.
    async fn everything(db: &Db) -> BTreeMap<String, Vec<String>> {
        let mut conn = db.pool.acquire().await.unwrap();
        let index = "CREATE VIRTUAL TABLE temp.words USING fts5vocab(main, messages_fts, instance)";
        sqlx::query(index).execute(&mut *conn).await.unwrap();
        let tables = "SELECT m.name, group_concat('quote(' || c.name || ')', '|| '' '' ||')
             FROM sqlite_schema m JOIN pragma_table_info(m.name) c
             WHERE m.type = 'table' AND m.name NOT LIKE 'messages_fts%' GROUP BY m.name
             UNION ALL SELECT 'words', 'term || '' '' || doc || '' '' || offset'";
        let tables: Vec<(String, String)> = sqlx::query_as(tables).fetch_all(&mut *conn).await.unwrap();
        let mut all = BTreeMap::new();
        for (table, columns) in tables {
            let sql = sqlx::AssertSqlSafe(format!("SELECT {columns} FROM {table} ORDER BY 1"));
            all.insert(table, sqlx::query_scalar(sql).fetch_all(&mut *conn).await.unwrap());
        }
        sqlx::query("DROP TABLE temp.words").execute(&mut *conn).await.unwrap();
        all
    }

    /// Fails if anything of the doomed channel's messages is left in the file, or the index is wrong.
    async fn no_trace(s: &Server) {
        let db = &s.ctx.db;
        run_sql(db, &["INSERT INTO messages_fts(messages_fts, rank) VALUES ('integrity-check', 1)"]).await;
        assert_eq!(count(db, "SELECT v FROM messages_fts_config WHERE k = 'secure-delete'").await, 1);
        assert_eq!(count(db, "PRAGMA user_version").await, 0);
        assert_eq!(traces(s).await, 0);
    }

    /// How often [`TRACE`] is in the database's files.
    async fn traces(s: &Server) -> usize {
        run_sql(&s.ctx.db, &["PRAGMA wal_checkpoint(TRUNCATE)"]).await;
        let wal = std::fs::metadata(format!("{}-wal", s.path.display())).map_or(0, |m| m.len());
        assert_eq!(wal, 0, "all of it is in the main file");
        let file = std::fs::read(&s.path).unwrap();
        file.windows(TRACE.len()).filter(|w| w.eq_ignore_ascii_case(TRACE.as_bytes())).count()
    }

    #[tokio::test]
    async fn leaves_what_deleting_it_all_at_once_does() {
        for messages in [FEW, 150] {
            let s = busy(messages).await;
            let copy = TempDb::empty();
            let into = format!("VACUUM INTO '{}'", copy.path().display());
            sqlx::query(sqlx::AssertSqlSafe(into)).execute(&s.ctx.db.pool).await.unwrap();
            let old = Db::open(copy.path()).await.unwrap();
            run_sql(&old, &["DELETE FROM channels WHERE id = 100"]).await;

            assert!(traces(&s).await > 0);
            s.ctx.delete_channel(100).await.unwrap();
            assert_eq!(count(&s.ctx.db, "SELECT COUNT(*) FROM messages").await == messages, messages == FEW);
            clean_up(&s.ctx).await.unwrap();
            let (new, old) = (everything(&s.ctx.db).await, everything(&old).await);
            for (table, rows) in &old {
                assert_eq!(new.get(table), Some(rows), "{table}");
            }
            assert_eq!(new.len(), old.len());
            assert!(new["messages"].len() as i64 == messages && new["words"].len() as i64 >= messages * 3);
            no_trace(&s).await;
        }
    }

    /// Whoever adds a table that refers to channels decides here what becomes of it.
    #[tokio::test]
    async fn everything_that_belongs_to_a_channel_is_known() {
        let s = server().await;
        let referring: Vec<(String, String)> = sqlx::query_as(
            "SELECT m.name, f.\"from\" FROM sqlite_schema m JOIN pragma_foreign_key_list(m.name) f
             WHERE f.\"table\" = 'channels' ORDER BY 1",
        )
        .fetch_all(&s.ctx.db.pool)
        .await
        .unwrap();
        let mut known = BELONGINGS.to_vec();
        known.extend(["attachments", "messages"]);
        known.sort();
        assert_eq!(referring, known.into_iter().map(|t| (t.into(), "channel_id".into())).collect::<Vec<_>>());
    }

    /// What ash is shown of the channel, asking in every way there is.
    async fn seen(ctx: &Arc<Ctx>) -> Vec<ServerMsg> {
        let mut ash = Device::connect(ctx, "ash", false).await;
        let query = SearchQuery { text: WORD.into(), ..Default::default() };
        for ask in [
            ClientMsg::FetchHistory { channel: 100 },
            ClientMsg::FetchPins { channel: 100 },
            ClientMsg::FetchReadState,
            ClientMsg::FetchMentions { id: 1, before: None, unread_only: false },
            ClientMsg::SearchMessages { id: 2, query, before: None },
        ] {
            ash.send(ask).await;
        }
        let got = ash.received();
        ash.disconnect();
        let about = |m: &ServerMsg| {
            let m = format!("{m:?}");
            m.contains("channel: 100,") || m.contains(WORD)
        };
        got.into_iter().filter(about).collect()
    }

    /// The server is killed after every step there is, and each time the channel stays gone.
    #[tokio::test]
    async fn a_restart_at_any_point_carries_on() {
        let mut s = busy(5000).await;
        assert_eq!(seen(&s.ctx).await.len(), 5, "all of it is there before");
        s.ctx.delete_channel(100).await.unwrap();
        let (mut steps, mut purges) = (0, 0);
        loop {
            let mut conn = s.ctx.db.cleaner().await.unwrap();
            purges += i64::from(count(&s.ctx.db, "PRAGMA user_version").await == PURGING);
            // Killed before it's done: nothing of the step is kept.
            for sql in ["BEGIN IMMEDIATE", "DELETE FROM messages WHERE channel_id = 100"] {
                sqlx::query(sql).execute(&mut conn).await.unwrap();
            }
            drop(conn);
            let more = step(&s.ctx, &mut s.ctx.db.cleaner().await.unwrap()).await.unwrap();
            if steps % 10 == 0 || purges > 0 {
                s.restart().await;
                assert!(s.ctx.channels().iter().all(|c| c.id != 100));
                assert_eq!(seen(&s.ctx).await, [], "after {steps} steps");
            }
            if !more {
                break;
            }
            steps += 1;
        }
        assert!(steps > 50 && purges > 1, "{steps} steps, {purges} of them purging");
        assert_eq!(count(&s.ctx.db, "SELECT COUNT(*) FROM messages").await, 5000);
        no_trace(&s).await;
    }

    /// Whatever step fails, as on a full disk: nothing half done is kept, people can go on, and once
    /// there's room again the rest is deleted.
    #[tokio::test]
    async fn a_failing_step_is_done_again() {
        let s = busy(1500).await;
        let db = &s.ctx.db;
        s.ctx.delete_channel(100).await.unwrap();
        // In the order they come: its files, blanking its messages, and deleting those.
        for (full, event, what) in [
            ("full1", "DELETE ON attachments", "attachments"),
            ("full2", "UPDATE OF body ON messages", "messages"),
            ("full3", "DELETE ON messages", "messages"),
        ] {
            let sql = format!(
                "CREATE TRIGGER {full} BEFORE {event} WHEN old.channel_id = 100
                 BEGIN SELECT RAISE(ABORT, 'disk is full'); END"
            );
            sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&db.pool).await.unwrap();
            let left = format!("SELECT COUNT(*) FROM {what} WHERE channel_id = 100");
            let mut conn = db.cleaner().await.unwrap();
            let failed = loop {
                match step(&s.ctx, &mut conn).await {
                    Ok(true) => {}
                    other => break other,
                }
            };
            assert!(format!("{:#}", failed.unwrap_err()).contains("disk is full"), "{event}");
            let before: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(left.clone())).fetch_one(&db.pool).await.unwrap();
            assert!(step(&s.ctx, &mut conn).await.is_err(), "{event}: still full");
            let after: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(left)).fetch_one(&db.pool).await.unwrap();
            assert!(before > 0 && before == after, "{event}: {before} and {after}");
            // The index still takes out the words of messages others delete meanwhile.
            assert_eq!(count(db, "SELECT v FROM messages_fts_config WHERE k = 'secure-delete'").await, 1);
            assert_eq!(seen(&s.ctx).await, [], "{event}");
            let said = db.insert_message(101, "ash", "ash", "still here", Pings::default(), None).await.unwrap();
            assert!(db.delete_message(101, said.id).await.unwrap());
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP TRIGGER {full}"))).execute(&db.pool).await.unwrap();
        }
        clean_up(&s.ctx).await.unwrap();
        assert_eq!(count(db, "SELECT COUNT(*) FROM messages").await, 1500);
        no_trace(&s).await;
    }

    /// Two channels deleted at the same time, one in a server full of other people's messages, while
    /// people write, change and delete theirs.
    #[tokio::test(flavor = "multi_thread")]
    async fn others_carry_on_meanwhile() {
        let s = busy(1500).await;
        run_sql(&s.ctx.db, &["INSERT INTO channels (id, name, kind) VALUES (102, 'small', 'text')"]).await;
        post_many(&s.ctx.db, FEW + 5, &[(102, WORD)]).await;
        // What's said now is far from it in the file. SQLite may move the messages next to one that's
        // changed or deleted, which leaves copies that nothing clears.
        post_many(&s.ctx.db, 200, &[(101, "keeper")]).await;
        s.ctx.channels_changed(None).await.unwrap();
        let worker = tokio::spawn(run(s.ctx.clone()));
        let talk = |n: usize| {
            let db = s.ctx.db.clone();
            tokio::spawn(async move {
                let mut kept = 0;
                for i in 0..60 {
                    let say = |channel| db.insert_message(channel, "ash", "ash", "chatter", Pings::default(), None);
                    let id = say(101).await.unwrap().id;
                    match (i + n) % 3 {
                        0 => assert!(db.delete_message(101, id).await.unwrap()),
                        1 => {
                            let edit = db.edit_message(101, id, "ash", "changed", Pings::default()).await;
                            assert!(edit.unwrap().is_some());
                            kept += 1;
                        }
                        _ => kept += 1,
                    }
                    // Nothing goes into a channel that's gone.
                    let _ = say(100).await;
                }
                kept
            })
        };
        let talking = [talk(0), talk(1), talk(2)];
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (a, b) = tokio::join!(s.ctx.delete_channel(100), s.ctx.delete_channel(102));
        a.unwrap();
        b.unwrap();
        let late = s.ctx.db.insert_message(100, "ash", "ash", WORD, Pings::default(), None).await;
        assert!(late.is_err(), "it's gone");
        let mut kept = 0;
        for t in talking {
            kept += t.await.unwrap();
        }
        while count(&s.ctx.db, "SELECT COUNT(*) FROM messages WHERE channel_id <> 101").await > 0
            || count(&s.ctx.db, "PRAGMA user_version").await > 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        worker.abort();
        let _ = worker.await;
        assert_eq!(count(&s.ctx.db, "SELECT COUNT(*) FROM messages").await, 1700 + kept);
        no_trace(&s).await;
    }

    /// With nothing left on its last level, the index keeps deleted words however it's merged.
    #[tokio::test]
    async fn nothing_is_left_even_if_everything_was_deleted_before() {
        let s = busy(FEW + 1).await;
        let db = &s.ctx.db;
        run_sql(db, &["INSERT INTO messages_fts(messages_fts) VALUES ('optimize')"]).await;
        for keep_some in [false, true, false, true, true] {
            s.ctx.delete_channel(100).await.unwrap();
            if !keep_some {
                run_sql(db, &["DELETE FROM channels WHERE id = 101"]).await;
                run_sql(db, &["INSERT INTO messages_fts(messages_fts) VALUES ('optimize')"]).await;
            }
            clean_up(&s.ctx).await.unwrap();
            no_trace(&s).await;
            run_sql(
                db,
                &["INSERT OR IGNORE INTO channels (id, name, kind) VALUES (100, 'a', 'text'), (101, 'b', 'text')"],
            )
            .await;
            post_many(db, 2 * FEW, &[(101, "keeper"), (100, WORD)]).await;
            s.ctx.channels_changed(None).await.unwrap();
        }
    }

    #[test]
    fn reads_what_the_index_is_made_of() {
        let record = |rest: &[u8]| [&[0, 0, 0, 9], rest].concat();
        assert_eq!(levels(&record(&[0, 0, 0])), Some(vec![]));
        // 300 segments' worth of writes; two being merged into one, and a new one.
        let bytes = record(&[3, 4, 0x82, 0x2C, 0, 1, 9, 1, 1, 2, 2, 5, 4, 0x81, 0x00, 6, 1, 7, 0, 1, 8, 1, 3]);
        assert_eq!(levels(&bytes), Some(vec![(0, 1), (2, 2), (0, 1)]));
        assert_eq!(levels(&bytes[..bytes.len() - 1]), None);
        assert_eq!(levels(&[]), None);
    }

    #[tokio::test]
    async fn deleting_it_in_the_app_wakes_the_clean_up() {
        let s = busy(FEW + 10).await;
        let worker = tokio::spawn(run(s.ctx.clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        assert_eq!(s.ctx.db.channel(100).await.unwrap().unwrap().kind, ChannelKind::Text);
        admin.send(ClientMsg::Admin(AdminAction::DeleteChannel { channel: 100 })).await;
        while count(&s.ctx.db, "SELECT COUNT(*) FROM attachments WHERE channel_id = 100").await > 0
            || count(&s.ctx.db, "SELECT COUNT(*) FROM messages WHERE channel_id = 100").await > 0
            || count(&s.ctx.db, "PRAGMA user_version").await > 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        worker.abort();
        let _ = worker.await;
        no_trace(&s).await;
    }

    /// People are talking in the channel, halfway through sending a file to it, and have one there
    /// they haven't sent yet.
    #[tokio::test]
    async fn whoever_is_busy_in_it_is_stopped() {
        let s = busy(FEW + 10).await;
        run_sql(&s.ctx.db, &["UPDATE channels SET kind = 'voice' WHERE id = 100"]).await;
        s.ctx.channels_changed(None).await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let files = || std::fs::read_dir(s.path.with_extension("files")).unwrap().count();
        let [unsent, halfway] = [1, 2].map(|n| AttachmentId([n; 16]));
        let start = |id, size| ClientMsg::StartUpload {
            id,
            target: UploadTarget::Channel(100),
            name: "a".into(),
            media_type: String::new(),
            size,
            preview_of: None,
        };
        ash.send(ClientMsg::JoinVoice { channel: 100 }).await;
        ash.send(start(unsent, 3)).await;
        ash.send(ClientMsg::UploadChunk { id: unsent, data: vec![1; 3] }).await;
        ash.send(start(halfway, CHUNK as u64 + 3)).await;
        ash.send(ClientMsg::UploadChunk { id: halfway, data: vec![1; CHUNK] }).await;
        assert_eq!((s.ctx.hub.user(ash.session()).unwrap().voice_channel, files()), (Some(100), 2));

        admin.send(ClientMsg::Admin(AdminAction::DeleteChannel { channel: 100 })).await;
        assert_eq!(s.ctx.hub.user(ash.session()).unwrap().voice_channel, None);
        ash.received();
        ash.send(ClientMsg::UploadChunk { id: halfway, data: vec![1; 3] }).await;
        let got = ash.received();
        assert!(matches!(&got[..], [ServerMsg::UploadRefused { id, .. }] if *id == halfway), "{got:?}");
        ash.send(ClientMsg::JoinVoice { channel: 100 }).await;
        assert_eq!(s.ctx.hub.user(ash.session()).unwrap().voice_channel, None);

        clean_up(&s.ctx).await.unwrap();
        crate::attachments::sweep(&s.ctx).await.unwrap();
        assert_eq!(files(), 0);
        assert_eq!(count(&s.ctx.db, "SELECT COUNT(*) FROM attachments WHERE channel_id = 100").await, 0);
    }
}
