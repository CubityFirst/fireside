//! Message search (see [`fireside_proto::search`]): the full-text index in `messages_fts`, asked
//! only about the channels whoever is asking can see.
//!
//! The index is SQLite FTS5 and kept by triggers (migration 0022), so whatever changes `messages`
//! keeps it right. What people type never reaches it as a query: each word goes in as a quoted
//! string (see [`match_expression`]).
//!
//! A search can have a lot to look through, say for a common word. So searches have database
//! connections of their own, where they hold up nothing but each other, and one that runs past
//! [`TIME_LIMIT`] is stopped. One that only wants someone or somewhere with little to say doesn't go
//! through everyone's matches for theirs: see [`among_few`].

use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

use fireside_proto::search::{SEARCH_PAGE, Term};
use fireside_proto::{ChannelId, MessageId, SearchQuery, ServerMsg, SessionId, TextMessage};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use crate::Ctx;
use crate::db::Db;

/// How long one search may take.
const TIME_LIMIT: Duration = Duration::from_secs(3);
/// Searches that run at once; the others wait for one to finish.
const AT_ONCE: u32 = 2;
/// How long one waits before giving up.
const WAIT: Duration = Duration::from_secs(10);
/// How many SQLite instructions run between looks at the clock.
const CHECK_EVERY: i32 = 10_000;

/// The most messages [`among_few`] looks through.
const FEW: i64 = 1000;
/// What it costs [`among_few`] to read and index a message, in matches gone through in the time (about
/// half a microsecond each): this many, and one more for each `BYTES` of it.
const EACH: i64 = 20;
const BYTES: i64 = 40;
/// So little to do, by the same measure, that finding out whether it's worth it takes as long.
const LITTLE: i64 = 2500;

/// The connections searches run on. They can only read, but for a table each keeps in memory for
/// [`among_few`], which nothing else can see.
pub(crate) fn pool(path: &Path) -> SqlitePool {
    let options = SqliteConnectOptions::new().filename(path).read_only(true).pragma("temp_store", "memory");
    SqlitePoolOptions::new()
        .max_connections(AT_ONCE)
        .acquire_timeout(WAIT)
        .after_connect(|conn, _| {
            Box::pin(async move {
                // Splits text into words as `messages_fts` does, so the same things match.
                let few = "CREATE VIRTUAL TABLE temp.few
                           USING fts5(body, content = '', tokenize = 'unicode61 remove_diacritics 2')";
                sqlx::query(few).execute(conn).await?;
                Ok(())
            })
        })
        .connect_lazy_with(options)
}

/// A page of [`Db::search`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// Newest first.
    pub messages: Vec<(MessageId, ChannelId)>,
    /// There are more matches, from below this id on.
    pub next: Option<MessageId>,
}

/// `terms` as an FTS5 query for messages with all of them. Each is a quoted string, where nothing
/// but a doubled quote means anything to FTS5; a word also matches as the start of a longer one,
/// except a single letter, which would match nearly everything.
fn match_expression(terms: &[Term]) -> String {
    let quoted = terms.iter().map(|t| {
        let whole = t.phrase || single_letter(&t.text);
        format!("\"{}\"{}", t.text.replace('"', "\"\""), if whole { "" } else { " *" })
    });
    quoted.collect::<Vec<_>>().join(" AND ")
}

/// Whether `text` is one letter of an alphabet. One character can be a whole word in Chinese,
/// Japanese, Korean, Thai and their neighbours, and the index doesn't split their words up, so
/// those don't count.
fn single_letter(text: &str) -> bool {
    let word = |c: char| matches!(c, '\u{0E00}'..='\u{109F}' | '\u{1780}'..='\u{17FF}' | '\u{2E80}'..);
    text.chars().count() == 1 && !text.contains(word)
}

impl Db {
    /// The newest [`SEARCH_PAGE`] messages below `before` in `channels` that match `terms` and
    /// the rest of `query` (whose channel the caller has already applied to `channels`). `None` if
    /// it took more than `limit`.
    async fn search(
        &self,
        terms: &[Term],
        query: &SearchQuery,
        channels: &[ChannelId],
        before: Option<MessageId>,
        limit: Duration,
    ) -> anyhow::Result<Option<Found>> {
        if channels.is_empty() {
            return Ok(Some(Found::default()));
        }
        let mut conn = self.search.acquire().await?;
        let deadline = Instant::now() + limit;
        // Every search sets its own, so what one leaves on its connection is replaced.
        conn.lock_handle().await?.set_progress_handler(CHECK_EVERY, move || Instant::now() < deadline);
        let mut messages = match find(&mut conn, terms, query, channels, before, deadline).await {
            Ok(Some(messages)) => messages,
            Ok(None) => return Ok(None),
            Err(_) if Instant::now() >= deadline => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let more = messages.len() > SEARCH_PAGE;
        messages.truncate(SEARCH_PAGE);
        let next = messages.last().map(|(id, _)| *id).filter(|_| more);
        Ok(Some(Found { messages, next }))
    }
}

/// What [`Db::search`] finds, and one more if there's more than a page. `None` if it was past
/// `deadline` between two steps.
async fn find(
    conn: &mut SqliteConnection,
    terms: &[Term],
    query: &SearchQuery,
    channels: &[ChannelId],
    before: Option<MessageId>,
    deadline: Instant,
) -> sqlx::Result<Option<Vec<(MessageId, ChannelId)>>> {
    let mut ids = 0..before.unwrap_or(MessageId::MAX);
    if query.since.is_some() || query.until.is_some() {
        let sent = sent_between(conn, query, channels).await?;
        ids = sent.start..sent.end.min(ids.end);
    }
    let few = !terms.is_empty() && are_few(conn, terms, query, channels, &ids).await?;
    // The steps so far can be too short for the progress handler to have looked.
    if Instant::now() >= deadline {
        return Ok(None);
    }
    if few {
        return among_few(conn, terms, query, channels, &ids).await.map(Some);
    }
    let mut sql = QueryBuilder::<Sqlite>::new("SELECT m.id, m.channel_id FROM ");
    // Walks the matches (or that person's messages) newest first, so it can stop at a page.
    // CROSS JOIN and the `+`s keep SQLite from starting somewhere it would have to sort.
    if terms.is_empty() {
        sql.push("messages m WHERE m.id >= ").push_bind(ids.start).push(" AND m.id < ").push_bind(ids.end);
        push_about(&mut sql, "", query, channels);
    } else {
        sql.push("messages_fts CROSS JOIN messages m ON m.id = messages_fts.rowid WHERE messages_fts MATCH ")
            .push_bind(match_expression(terms))
            .push(" AND messages_fts.rowid >= ")
            .push_bind(ids.start)
            .push(" AND messages_fts.rowid < ")
            .push_bind(ids.end);
        push_about(&mut sql, "+", query, channels);
    }
    push_rest(&mut sql, query, channels);
    sql.push(if terms.is_empty() { " ORDER BY m.id" } else { " ORDER BY messages_fts.rowid" });
    sql.push(" DESC LIMIT ").push_bind(SEARCH_PAGE as i64 + 1);
    sql.build_query_as().fetch_all(conn).await.map(Some)
}

/// Whose messages `m` the search is about, and where if that's one channel: what there are indexes
/// for, unless `plus` is one.
fn push_about(sql: &mut QueryBuilder<Sqlite>, plus: &str, query: &SearchQuery, channels: &[ChannelId]) {
    if let Some(author) = &query.author {
        sql.push(format_args!(" AND {plus}m.author_uid = ")).push_bind(author.clone());
    }
    if let [channel] = channels {
        sql.push(format_args!(" AND {plus}m.channel_id = ")).push_bind(*channel);
    }
}

/// What else the search asks of a message `m`.
fn push_rest(sql: &mut QueryBuilder<Sqlite>, query: &SearchQuery, channels: &[ChannelId]) {
    if let Some(since) = query.since {
        sql.push(" AND m.sent_at >= ").push_bind(since);
    }
    if let Some(until) = query.until {
        sql.push(" AND m.sent_at < ").push_bind(until);
    }
    if channels.len() != 1 {
        sql.push(" AND +m.channel_id IN (");
        let mut list = sql.separated(", ");
        for channel in channels {
            list.push_bind(*channel);
        }
        sql.push(")");
    }
}

/// Ids that everything in `channels` from between `query`'s dates is within, so nothing newer or
/// older has to be looked at. (Some of what's within may still be from another time.)
///
/// In a channel `sent_ms` goes up with the id, whatever the clock did, and is never before
/// `sent_at`. It's in the same second too, except for messages from before migration 0008 if the
/// clock was set back: those have an index, and none are left out.
async fn sent_between(
    conn: &mut SqliteConnection,
    query: &SearchQuery,
    channels: &[ChannelId],
) -> sqlx::Result<Range<MessageId>> {
    let (first, last, apart): (Option<MessageId>, Option<MessageId>, Option<MessageId>) = sqlx::query_as(
        "SELECT MIN((SELECT id FROM messages WHERE channel_id = value AND sent_ms >= ?2
                     ORDER BY sent_ms, id LIMIT 1)),
                MAX((SELECT id FROM messages WHERE channel_id = value AND sent_ms < ?3
                     ORDER BY sent_ms DESC, id DESC LIMIT 1)),
                (SELECT MAX(id) FROM messages INDEXED BY messages_sent_apart WHERE sent_at <> sent_ms / 1000)
         FROM json_each(?1)",
    )
    .bind(crate::reads::json(channels))
    // Nothing is before or after no time at all, so a date that wasn't asked for costs nothing.
    .bind(query.since.map(|s| s.saturating_mul(1000)))
    .bind(query.until.map(|s| s.saturating_mul(1000)))
    .fetch_one(conn)
    .await?;
    let start = if query.since.is_some() { first.unwrap_or(MessageId::MAX) } else { 0 };
    let end = if query.until.is_some() { last.max(apart).map_or(0, |id| id + 1) } else { MessageId::MAX };
    Ok(start..end)
}

/// Whether it's quicker to look through all that whoever or wherever `query` is about has said (see
/// [`among_few`]) than to go through everyone's matches for theirs.
async fn are_few(
    conn: &mut SqliteConnection,
    terms: &[Term],
    query: &SearchQuery,
    channels: &[ChannelId],
    ids: &Range<MessageId>,
) -> sqlx::Result<bool> {
    if query.author.is_none() && channels.len() != 1 {
        return Ok(false);
    }
    let theirs = |select: &str, limit: i64| {
        let mut sql = QueryBuilder::<Sqlite>::new(select);
        sql.push(" FROM messages m WHERE m.id >= ").push_bind(ids.start).push(" AND m.id < ").push_bind(ids.end);
        push_about(&mut sql, "", query, channels);
        sql.push(" ORDER BY m.id DESC LIMIT ").push_bind(limit).push(")");
        sql
    };
    let mut sql = theirs("SELECT COUNT(*), (SELECT MAX(id) FROM messages) FROM (SELECT 1", FEW + 1);
    let (count, all): (i64, Option<i64>) = sql.build_query_as().fetch_one(&mut *conn).await?;
    // The fewer of all messages are theirs, the more of other people's are passed to fill a page.
    let passed = SEARCH_PAGE as i64 * all.unwrap_or(0) / count.max(1);
    if count > FEW || count * EACH > passed {
        return Ok(false);
    }
    // How long they are, going by the latest few.
    let mut sql = theirs("SELECT AVG(bytes) FROM (SELECT octet_length(m.body) AS bytes", 20);
    let (bytes,): (Option<f64>,) = sql.build_query_as().fetch_one(&mut *conn).await?;
    let work = count * (EACH + bytes.unwrap_or(0.0) as i64 / BYTES);
    if work > passed || work <= LITTLE {
        return Ok(work <= passed);
    }
    // If hardly anyone has said it, there isn't that much to go through.
    let (said,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM (SELECT 1 FROM messages_fts WHERE messages_fts MATCH ? AND rowid >= ? AND rowid < ?
                               ORDER BY rowid DESC LIMIT ?)",
    )
    .bind(match_expression(terms))
    .bind(ids.start)
    .bind(ids.end)
    .bind(work)
    .fetch_one(conn)
    .await?;
    Ok(said == work)
}

/// [`find`] for when [`are_few`]: indexes just those messages, and searches that.
async fn among_few(
    conn: &mut SqliteConnection,
    terms: &[Term],
    query: &SearchQuery,
    channels: &[ChannelId],
    ids: &Range<MessageId>,
) -> sqlx::Result<Vec<(MessageId, ChannelId)>> {
    // Cleared first as well as after: the search before may have been stopped, or given up on, at any
    // point, and nothing of it may be found in this one.
    let clear = "INSERT INTO few(few) VALUES ('delete-all')";
    sqlx::query(clear).execute(&mut *conn).await?;
    let mut fill = QueryBuilder::<Sqlite>::new("INSERT INTO few (rowid, body) SELECT m.id, m.body");
    fill.push(" FROM messages m WHERE m.id >= ").push_bind(ids.start).push(" AND m.id < ").push_bind(ids.end);
    push_about(&mut fill, "", query, channels);
    push_rest(&mut fill, query, channels);
    fill.build().execute(&mut *conn).await?;
    let found = sqlx::query_as(
        "SELECT m.id, m.channel_id FROM few CROSS JOIN messages m ON m.id = few.rowid
         WHERE few MATCH ? ORDER BY few.rowid DESC LIMIT ?",
    )
    .bind(match_expression(terms))
    .bind(SEARCH_PAGE as i64 + 1)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query(clear).execute(conn).await?;
    Ok(found)
}

/// Answers `session`'s [`ClientMsg::SearchMessages`](fireside_proto::ClientMsg::SearchMessages).
pub async fn answer(
    ctx: &Ctx,
    session: SessionId,
    id: u32,
    query: SearchQuery,
    before: Option<MessageId>,
) -> ServerMsg {
    let failed = |reason: &str| ServerMsg::SearchFailed { id, reason: reason.to_owned() };
    let terms = match query.check() {
        Ok(terms) => terms,
        Err(reason) => return failed(reason),
    };
    match run(ctx, session, &terms, &query, before).await {
        Ok(Some((messages, next))) => ServerMsg::SearchResults { id, messages, next },
        Ok(None) => failed("That took too long. Try more words, or a channel, person or dates."),
        Err(e) => {
            // Not what they searched for: that's their business.
            tracing::warn!("a search failed: {e:#}");
            failed("The server couldn't search just now. Try again in a moment.")
        }
    }
}

async fn run(
    ctx: &Ctx,
    session: SessionId,
    terms: &[Term],
    query: &SearchQuery,
    before: Option<MessageId>,
) -> anyhow::Result<Option<(Vec<TextMessage>, Option<MessageId>)>> {
    let Some(me) = ctx.hub.user(session) else { return Ok(Some(Default::default())) };
    // A channel they can't see is left out like one that doesn't exist, asked for or not.
    let channels: Vec<ChannelId> = ctx
        .visible_channels(&me)
        .iter()
        .filter(|c| query.channel.is_none_or(|only| only == c.id))
        .map(|c| c.id)
        .collect();
    let Some(found) = ctx.db.search(terms, query, &channels, before, TIME_LIMIT).await? else { return Ok(None) };
    // Without any deleted just now.
    let mut messages = ctx.db.messages(&found.messages).await?;
    // Checked again: access may have gone while searching.
    let me = ctx.hub.user(session);
    messages.retain(|m| me.as_ref().is_some_and(|me| ctx.can_view(me, m.channel)));
    Ok(Some((messages, found.next)))
}

#[cfg(test)]
mod tests {
    use fireside_proto::search::{MAX_SEARCH_LEN, terms};
    use fireside_proto::{ChannelKind, ClientMsg, EVERYONE_ROLE, Overwrite, Permissions};

    use super::*;
    use crate::conn::tests::{Device, Server, server};
    use crate::db::Pings;

    async fn post(server: &Server, channel: ChannelId, uid: &str, body: &str) -> MessageId {
        server.ctx.db.insert_message(channel, uid, uid, body, Pings::default(), None).await.unwrap().id
    }

    async fn channel(server: &Server, name: &str) -> ChannelId {
        let id = server.ctx.db.create_channel(name, ChannelKind::Text, None).await.unwrap();
        server.ctx.channels_changed(None).await.unwrap();
        id
    }

    fn general(server: &Server) -> ChannelId {
        server.ctx.channels().iter().find(|c| c.name == "general").unwrap().id
    }

    fn text(text: &str) -> SearchQuery {
        SearchQuery { text: text.into(), ..Default::default() }
    }

    /// Searches as `device` and returns the bodies found, or the refusal.
    async fn ask(device: &mut Device, query: SearchQuery) -> Result<Vec<String>, String> {
        page(device, query, None).await.map(|(bodies, _)| bodies)
    }

    async fn page(
        device: &mut Device,
        query: SearchQuery,
        before: Option<MessageId>,
    ) -> Result<(Vec<String>, Option<MessageId>), String> {
        device.received();
        device.send(ClientMsg::SearchMessages { id: 9, query, before }).await;
        match device.received().pop() {
            Some(ServerMsg::SearchResults { id: 9, messages, next }) => {
                Ok((messages.into_iter().map(|m| m.body).collect(), next))
            }
            Some(ServerMsg::SearchFailed { id: 9, reason }) => Err(reason),
            other => panic!("not an answer to the search: {other:?}"),
        }
    }

    #[test]
    fn what_people_type_is_never_query_syntax() {
        let read = |text: &str| match_expression(&terms(text));
        assert_eq!(read("raid night"), r#""raid" * AND "night" *"#);
        assert_eq!(read(r#""raid night" a"#), r#""raid night" AND "a""#);
        assert_eq!(read("body:x* OR NOT(y)"), r#""body:x*" * AND "OR" * AND "NOT(y)" *"#);
    }

    #[test]
    fn one_letter_is_only_itself_in_any_alphabet() {
        let read = |text: &str| match_expression(&terms(text));
        assert_eq!(read("é я ế ω"), r#""é" AND "я" AND "ế" AND "ω""#);
        assert_eq!(read("日 か 비 ก"), r#""日" * AND "か" * AND "비" * AND "ก" *"#);
    }

    #[tokio::test]
    async fn finds_words_phrases_and_starts_of_words_newest_first() {
        let server = server().await;
        let here = general(&server);
        for body in ["Raids on Friday night", "the night raid is off", "Café menu", "don't panic", "a bird"] {
            post(&server, here, "ash", body).await;
        }
        let mut ash = Device::connect(&server.ctx, "ash", false).await;
        let ash = &mut ash;
        let both = ["the night raid is off", "Raids on Friday night"];
        assert_eq!(ask(ash, text("RAID night")).await.unwrap(), both);
        assert_eq!(ask(ash, text("\"friday night\"")).await.unwrap(), ["Raids on Friday night"]);
        assert_eq!(ask(ash, text("\"raid night\"")).await.unwrap(), [""; 0]);
        // Inside a word isn't its start, and one letter is only itself.
        assert_eq!(ask(ash, text("ight")).await.unwrap(), [""; 0]);
        assert_eq!(ask(ash, text("a")).await.unwrap(), ["a bird"]);
        assert_eq!(ask(ash, text("cafe")).await.unwrap(), ["Café menu"]);
        assert_eq!(ask(ash, text("don't")).await.unwrap(), ["don't panic"]);
        // FTS5's own syntax, broken or not, is only text.
        for odd in ["body:raid", "raid*", "NEAR(raid night)", "^raid", "raid\"", "(raid", "{body}:raid", "-raid +x"] {
            assert!(ask(ash, text(odd)).await.is_ok(), "{odd}");
        }
        assert!(ask(ash, text("!!!")).await.is_err());
        assert!(ask(ash, text("")).await.is_err());
        assert!(ask(ash, text(&"x".repeat(MAX_SEARCH_LEN + 1))).await.is_err());
    }

    #[tokio::test]
    async fn filters_narrow_it_down() {
        let server = server().await;
        let here = general(&server);
        let other = channel(&server, "other").await;
        let first = post(&server, here, "ash", "potion one").await;
        let second = post(&server, here, "misty", "potion two").await;
        post(&server, other, "ash", "potion three").await;
        for (id, at) in [(first, 100), (second, 200)] {
            sqlx::query("UPDATE messages SET sent_at = ? WHERE id = ?")
                .bind(at)
                .bind(id)
                .execute(&server.ctx.db.pool)
                .await
                .unwrap();
        }
        let mut ash = Device::connect(&server.ctx, "ash", false).await;
        let ash = &mut ash;
        let potion = text("potion");
        let query = SearchQuery { channel: Some(here), ..potion.clone() };
        assert_eq!(ask(ash, query).await.unwrap(), ["potion two", "potion one"]);
        let query = SearchQuery { author: Some("ash".into()), ..potion.clone() };
        assert_eq!(ask(ash, query).await.unwrap(), ["potion three", "potion one"]);
        // Everything someone wrote, without a word to look for.
        let query = SearchQuery { author: Some("misty".into()), ..Default::default() };
        assert_eq!(ask(ash, query).await.unwrap(), ["potion two"]);
        // From `since` up to but not at `until`.
        let query = SearchQuery { since: Some(100), until: Some(200), ..potion.clone() };
        assert_eq!(ask(ash, query).await.unwrap(), ["potion one"]);
        let query = SearchQuery { since: Some(200), ..potion.clone() };
        assert_eq!(ask(ash, query).await.unwrap(), ["potion three", "potion two"]);
        let query = SearchQuery { since: Some(200), until: Some(200), ..potion };
        assert!(ask(ash, query).await.is_err());
    }

    #[tokio::test]
    async fn pages_run_on_without_gaps_or_repeats() {
        let server = server().await;
        let here = general(&server);
        let other = channel(&server, "other").await;
        for n in 0..SEARCH_PAGE * 2 + 3 {
            post(&server, if n % 2 == 0 { here } else { other }, "ash", &format!("potion {n}")).await;
        }
        let mut ash = Device::connect(&server.ctx, "ash", false).await;
        for query in [text("potion"), SearchQuery { author: Some("ash".into()), ..Default::default() }] {
            let (mut all, mut before, mut sizes) = (Vec::new(), None, Vec::new());
            loop {
                let (bodies, next) = page(&mut ash, query.clone(), before).await.unwrap();
                sizes.push(bodies.len());
                all.extend(bodies);
                before = next;
                if before.is_none() {
                    break;
                }
            }
            assert_eq!(sizes, [SEARCH_PAGE, SEARCH_PAGE, 3]);
            let expected: Vec<String> = (0..SEARCH_PAGE * 2 + 3).rev().map(|n| format!("potion {n}")).collect();
            assert_eq!(all, expected);
        }
        // Exactly a page says there's nothing after it.
        let query = SearchQuery { channel: Some(here), ..text("potion") };
        let (bodies, next) = page(&mut ash, query.clone(), None).await.unwrap();
        assert_eq!((bodies.len(), next.is_some()), (SEARCH_PAGE, true));
        assert_eq!(page(&mut ash, query, next).await.unwrap(), (vec!["potion 2".into(), "potion 0".into()], None));
    }

    #[tokio::test]
    async fn the_index_follows_edits_deletes_and_deleted_channels() {
        let server = server().await;
        let here = general(&server);
        let other = channel(&server, "other").await;
        let db = &server.ctx.db;
        let mut ash = Device::connect(&server.ctx, "ash", false).await;
        let id = post(&server, here, "ash", "potion").await;
        let gone = post(&server, here, "ash", "potion to delete").await;
        post(&server, other, "ash", "potion elsewhere").await;
        db.edit_message(here, id, "ash", "elixir", Pings::default()).await.unwrap().unwrap();
        db.delete_message(here, gone).await.unwrap();
        assert_eq!(ask(&mut ash, text("potion")).await.unwrap(), ["potion elsewhere"]);
        assert_eq!(ask(&mut ash, text("elixir")).await.unwrap(), ["elixir"]);
        db.delete_channel(other).await.unwrap();
        // Nothing left of any of them in the index itself.
        let (left,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'potion'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
        sqlx::query("INSERT INTO messages_fts(messages_fts, rank) VALUES ('integrity-check', 1)")
            .execute(&db.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn channels_you_cant_see_give_nothing_away() {
        let server = server().await;
        let ctx = &server.ctx;
        let here = general(&server);
        let staff = channel(&server, "staff").await;
        post(&server, here, "misty", "potion for all").await;
        let secret = post(&server, staff, "misty", "potion for staff").await;
        let mut ash = Device::connect(ctx, "ash", false).await;
        let mut admin = Device::connect(ctx, "admin", true).await;
        assert_eq!(ask(&mut ash, text("potion")).await.unwrap().len(), 2);

        let hidden = Overwrite { role: EVERYONE_ROLE, allow: Permissions::NONE, deny: Permissions::VIEW_CHANNELS };
        ctx.db.set_overwrite(staff, hidden).await.unwrap();
        ctx.channels_changed(None).await.unwrap();
        let only = |channel| SearchQuery { channel: Some(channel), ..text("potion") };
        assert_eq!(ask(&mut ash, text("potion")).await.unwrap(), ["potion for all"]);
        let theirs = SearchQuery { author: Some("misty".into()), ..Default::default() };
        assert_eq!(ask(&mut ash, theirs).await.unwrap(), ["potion for all"]);
        // Asked for by name, it's no different from a channel that was never there.
        assert_eq!(page(&mut ash, only(staff), None).await, page(&mut ash, only(9999), None).await);
        let mut around = async |channel| {
            ash.received();
            ash.send(ClientMsg::FetchHistoryAround { channel, message: secret }).await;
            match ash.received().pop() {
                Some(ServerMsg::HistoryAround { messages, start, end, .. }) => (messages, start, end),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(around(staff).await, (vec![], true, true));
        assert_eq!(around(9999).await, (vec![], true, true));
        // An administrator still sees it.
        assert_eq!(ask(&mut admin, only(staff)).await.unwrap(), ["potion for staff"]);
    }

    #[tokio::test]
    async fn a_message_opens_with_what_was_said_around_it() {
        use crate::db::AROUND;
        let server = server().await;
        let here = general(&server);
        let other = channel(&server, "other").await;
        let mut ids = Vec::new();
        for n in 0..AROUND * 3 {
            ids.push(post(&server, here, "ash", &format!("m{n}")).await);
            post(&server, other, "ash", "between").await;
        }
        let mut ash = Device::connect(&server.ctx, "ash", false).await;
        let mut around = async |channel, message| {
            ash.received();
            ash.send(ClientMsg::FetchHistoryAround { channel, message }).await;
            match ash.received().pop() {
                Some(ServerMsg::HistoryAround { channel: c, message: m, messages, start, end }) => {
                    assert_eq!((c, m), (channel, message));
                    (messages.into_iter().map(|m| m.id).collect::<Vec<_>>(), start, end)
                }
                other => panic!("{other:?}"),
            }
        };
        let n = AROUND as usize;
        assert_eq!(around(here, ids[n + 5]).await, (ids[5..=2 * n + 5].to_vec(), false, false));
        assert_eq!(around(here, ids[n]).await, (ids[..=2 * n].to_vec(), true, false));
        assert_eq!(around(here, ids[2 * n - 1]).await, (ids[n - 1..].to_vec(), false, true));
        assert_eq!(around(here, ids[3 * n - 1]).await, (ids[2 * n - 1..].to_vec(), false, true));
        // Not in that channel: its neighbours, without it.
        let (found, ..) = around(other, ids[n]).await;
        assert!(!found.is_empty() && !found.contains(&ids[n]));
        for odd in [i64::MIN, -1, 0, i64::MAX] {
            assert!(!around(here, odd).await.0.contains(&odd));
        }
    }

    #[tokio::test]
    async fn a_search_that_runs_on_is_stopped_and_the_next_isnt() {
        let server = server().await;
        let here = general(&server);
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
             INSERT INTO messages (channel_id, author_uid, author_nickname, body, sent_at)
             SELECT ?, 'ash', 'ash', 'potion', 0 FROM n",
        )
        .bind(here)
        .execute(&server.ctx.db.pool)
        .await
        .unwrap();
        let db = &server.ctx.db;
        let terms = terms("potion");
        // Every message matches and none is in the channel, so it looks at them all.
        let query = text("potion");
        for _ in 0..AT_ONCE * 2 {
            assert_eq!(db.search(&terms, &query, &[9999], None, Duration::ZERO).await.unwrap(), None);
        }
        for _ in 0..AT_ONCE * 2 {
            let found = db.search(&terms, &query, &[9999], None, TIME_LIMIT).await.unwrap();
            assert_eq!(found, Some(Found::default()));
        }
    }

    /// What a search found before filters had a quick way, straight from the index: every match there
    /// is, newest first, checked against the rest of the query.
    async fn plainly(db: &Db, terms: &[Term], query: &SearchQuery, channels: &[ChannelId]) -> Vec<MessageId> {
        let mut sql = QueryBuilder::<Sqlite>::new("SELECT m.id FROM messages m WHERE true");
        if !terms.is_empty() {
            sql.push(" AND m.id IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ")
                .push_bind(match_expression(terms))
                .push(")");
        }
        if let Some(author) = &query.author {
            sql.push(" AND m.author_uid = ").push_bind(author);
        }
        sql.push(" AND m.sent_at >= ").push_bind(query.since.unwrap_or(i64::MIN));
        sql.push(" AND m.sent_at < ").push_bind(query.until.unwrap_or(i64::MAX));
        sql.push(" AND m.channel_id IN (SELECT value FROM json_each(").push_bind(crate::reads::json(channels));
        sql.push(")) ORDER BY m.id DESC");
        sql.build_query_scalar().fetch_all(&db.pool).await.unwrap()
    }

    /// Whatever the filters, and whichever way they're searched, the same messages are found, page
    /// after page, while messages are edited and deleted, and with times from a clock that was set back.
    #[tokio::test]
    async fn every_way_of_searching_finds_the_same() {
        const WORDS: &str = "potion potions Pot café CAFE\u{301} naïve İstanbul straße 東京タワー 東京 タワー 🔥 👍🏽 a don't x_y \
                             https://example.com/pot?a=1 example.com <@ash> :potion: 42 level-42 ñandú Ωmega";
        const ASKED: &str = "potion|pot|po|a|cafe|café|naive|istanbul|strasse|東京|東|タワ|https://example.com/pot|\
                             example.com|\"don't a\"|\"東京 pot\"|pot cafe|42|omega level|🔥 pot|nobody";
        let words: Vec<&str> = WORDS.split(' ').collect();
        let asked: Vec<&str> = ASKED.split('|').collect();
        let server = server().await;
        let db = &server.ctx.db;
        let mut channels = vec![general(&server)];
        for name in ["b", "c", "d"] {
            channels.push(channel(&server, name).await);
        }
        let people = ["ash", "misty", "brock"];
        let mut seed = [0; 8];
        getrandom::fill(&mut seed).unwrap();
        let mut state = u64::from_le_bytes(seed) | 1;
        println!("seed {state}");
        let mut random = move |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % below as u64) as usize
        };
        let mut body = {
            let mut random = random.clone();
            move || (0..1 + random(6)).map(|_| words[random(words.len())]).collect::<Vec<_>>().join(" ")
        };
        // Mostly the first channel and person, so some searches have a few to look through and some many.
        let mut tx = db.pool.begin().await.unwrap();
        for id in 1..=1200_i64 {
            let uneven = |n: usize| if n < 85 { 0 } else { 1 + n % 2 + usize::from(n > 97) };
            let (channel, person) = (channels[uneven(random(100))], people[uneven(random(98))]);
            // The first few hundred are from before migration 0008, some of them sent while the clock
            // was behind: it left those the second they say, but counted on from the one before.
            let behind = if id < 300 && random(4) == 0 { random(200) as i64 } else { 0 };
            sqlx::query(
                "INSERT INTO messages (id, channel_id, author_uid, author_nickname, body, sent_at, sent_ms)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6)",
            )
            .bind(id)
            .bind(channel)
            .bind(person)
            .bind(body())
            .bind(1000 + id - behind)
            .bind((1000 + id) * 1000 + 7)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();

        let (mut few, mut many, mut found_any) = (0, 0, 0);
        for round in 0..300 {
            let one = random(1200) as i64;
            match round % 3 {
                0 => drop(sqlx::query("DELETE FROM messages WHERE id = ?").bind(one).execute(&db.pool).await.unwrap()),
                1 => {
                    let edit = sqlx::query("UPDATE messages SET body = ? WHERE id = ?").bind(body()).bind(one);
                    edit.execute(&db.pool).await.unwrap();
                }
                _ => {}
            }
            let author = (random(2) == 0).then(|| people[random(3)].to_owned());
            let text = if author.is_some() && random(5) == 0 { "" } else { asked[random(asked.len())] };
            let day = |some: bool, at: usize| some.then_some(at as i64);
            let from = 900 + random(900);
            let query = SearchQuery {
                text: text.into(),
                author,
                since: day(random(3) == 0, from),
                until: day(random(3) == 0, from + 1 + random(500)),
                ..Default::default()
            };
            let theirs = match random(3) {
                0 => channels.clone(),
                1 => channels[random(4)..].to_vec(),
                _ => vec![channels[random(4)]],
            };
            let terms = query.check().unwrap();
            let all = plainly(db, &terms, &query, &theirs).await;
            let mut conn = db.search.acquire().await.unwrap();
            let ids = 0..MessageId::MAX;
            match are_few(&mut conn, &terms, &query, &theirs, &ids).await.unwrap() {
                true => few += 1,
                false => many += 1,
            }
            drop(conn);
            let (mut paged, mut before) = (Vec::new(), None);
            loop {
                let page = db.search(&terms, &query, &theirs, before, TIME_LIMIT).await.unwrap().unwrap();
                paged.extend(page.messages.iter().map(|(id, _)| *id));
                before = page.next;
                if before.is_none() {
                    break;
                }
                assert_eq!(page.messages.len(), SEARCH_PAGE);
            }
            assert_eq!(paged, all, "{query:?} in {theirs:?}");
            found_any += usize::from(!all.is_empty());
        }
        println!("{few} {many} {found_any}");
        assert!(few > 30 && many > 30 && found_any > 100, "{few} {many} {found_any}");
    }

    /// The messages one search indexes for itself are never found by another, however it ended, and
    /// never written to the disk.
    #[tokio::test]
    async fn nothing_is_left_of_a_search_for_the_next() {
        let server = server().await;
        let here = general(&server);
        let staff = channel(&server, "staff").await;
        for n in 0..40 {
            post(&server, here, "ash", &format!("hello {n}")).await;
        }
        let secret = post(&server, staff, "misty", "potion for staff").await;
        let db = &server.ctx.db;
        let (potion, query, there) = (terms("potion"), text("potion"), [staff]);
        let mut both = [db.search.acquire().await.unwrap(), db.search.acquire().await.unwrap()];
        for conn in &mut both {
            assert!(are_few(conn, &potion, &query, &[staff], &(0..MessageId::MAX)).await.unwrap());
            // As if one had been stopped halfway.
            let left = sqlx::query("INSERT INTO few (rowid, body) VALUES (?, 'potion')").bind(secret);
            left.execute(&mut **conn).await.unwrap();
            let (store,): (i64,) = sqlx::query_as("PRAGMA temp_store").fetch_one(&mut **conn).await.unwrap();
            assert_eq!(store, 2);
            // Everyone's messages are still only for reading.
            assert!(sqlx::query("DELETE FROM messages").execute(&mut **conn).await.is_err());
        }
        drop(both);
        let mut both = Vec::new();
        for _ in 0..AT_ONCE {
            assert_eq!(db.search(&potion, &query, &[here], None, TIME_LIMIT).await.unwrap(), Some(Found::default()));
            let found = db.search(&potion, &query, &[staff], None, TIME_LIMIT).await.unwrap().unwrap();
            assert_eq!(found.messages, [(secret, staff)]);
            // Given up on at once, or stopped for taking too long.
            tokio::select! {
                biased;
                _ = db.search(&potion, &query, &there, None, TIME_LIMIT) => {}
                _ = std::future::ready(()) => {}
            }
            assert_eq!(db.search(&potion, &query, &[staff], None, Duration::ZERO).await.unwrap(), None);
            assert_eq!(db.search(&potion, &query, &[here], None, TIME_LIMIT).await.unwrap(), Some(Found::default()));
            // Then the same on the other one.
            both.push(db.search.acquire().await.unwrap());
        }
        for conn in &mut both {
            let left: Vec<(i64,)> =
                sqlx::query_as("SELECT rowid FROM few WHERE few MATCH 'potion'").fetch_all(&mut **conn).await.unwrap();
            assert_eq!(left, []);
        }
    }

    /// A server that already has messages when it's updated can search those too, and editing or
    /// deleting one still takes its old words out.
    #[tokio::test]
    async fn messages_from_before_the_index_are_found() {
        let guard = crate::test_db::TempDb::empty();
        let options = SqliteConnectOptions::new().filename(guard.path()).create_if_missing(true);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        let mut before = crate::migrations::all();
        before.migrations = before.migrations.iter().filter(|m| m.version < 22).cloned().collect::<Vec<_>>().into();
        before.run(&pool).await.unwrap();
        sqlx::query("INSERT INTO channels (id, name, kind) VALUES (1, 'a', 'text')").execute(&pool).await.unwrap();
        for i in 1..=3 {
            sqlx::query(
                "INSERT INTO messages (id, channel_id, author_uid, author_nickname, body, sent_at, sent_ms)
                 VALUES (?, 1, 'x', 'x', 'old lantern', 100, ?)",
            )
            .bind(i)
            .bind(i * 1000)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;

        let db = Db::open_unflushed(guard.path()).await.unwrap();
        db.edit_message(1, 2, "x", "new torch", Pings::default()).await.unwrap().unwrap();
        sqlx::query("DELETE FROM messages WHERE id = 1").execute(&db.pool).await.unwrap();
        for (words, want) in [("lantern", vec![3]), ("torch", vec![2]), ("old", vec![3])] {
            let found = db.search(&terms(words), &text(words), &[1], None, TIME_LIMIT).await.unwrap().unwrap();
            assert_eq!(found.messages.iter().map(|(id, _)| *id).collect::<Vec<_>>(), want, "{words}");
        }
        sqlx::query("INSERT INTO messages_fts(messages_fts, rank) VALUES ('integrity-check', 1)")
            .execute(&db.pool)
            .await
            .expect("the index matches the messages");
    }
}
