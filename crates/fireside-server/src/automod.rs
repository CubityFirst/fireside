//! AutoMod (see [`fireside_proto::automod`]): finding listed words, keeping messages that have
//! one, and what moderators decide about them.
//!
//! A held message is in a table of its own until it's approved, so nothing that reads channels has
//! to know about it. It takes its id and time from `messages` when it's sent, and goes in there
//! with those, among what was said since.
//!
//! `Ctx::held_lock` is held from changing what's waiting until people have been told, and while a
//! list of it is read and sent, so a list and the news about it can't overtake each other. It's
//! taken after `role_lock`, and before `audit_lock`.
//!
//! What was decided is in the audit log, without what the message said: a declined one is gone.

use std::collections::HashSet;

use fireside_proto::audit::{AuditEntry, AuditKind};
use fireside_proto::automod::{self, HeldMessage, HeldOutcome, HeldReview, MAX_HELD, MAX_HELD_EACH, MAX_WORDS};
use fireside_proto::{
    AttachmentId, ChannelId, CustomEmoji, MassMention, MessageId, Permissions, ScheduledId, ServerMsg, SessionId,
    UserInfo, channel_link, emoji,
};
use sqlx::{FromRow, Row};

use crate::Ctx;
use crate::attachments::Holder;
use crate::audit::{entry, person, subject, word_changes};
use crate::db::{Db, MessageRow, Pings, message_from_row, next_ms, now_ms};

/// What its author hears when the message can't be shown to them waiting.
pub const HELD: &str = "Your message is waiting for a moderator to approve it.";
/// Why an edit is refused.
pub const NOT_IN_AN_EDIT: &str = "Messages with that wording go to a moderator first, so it can't be added in an edit. \
                                  Send it as a new message instead.";

// ---------------------------------------------------------------------------------------------
// Finding words

/// The list, ready to look for.
#[derive(Default)]
pub struct Filter {
    words: Vec<Word>,
}

struct Word {
    /// As it's on the list.
    listed: String,
    /// Without the `*`s, folded.
    text: String,
    /// It may start, or end, in the middle of a word.
    open: (bool, bool),
}

impl Filter {
    fn new(list: Vec<String>) -> Self {
        let word = |listed: String| {
            let open = (listed.starts_with('*'), listed.ends_with('*'));
            let text = automod::fold(listed.trim_matches('*'));
            Word { listed, text, open }
        };
        Self { words: list.into_iter().map(word).filter(|w| !w.text.is_empty()).collect() }
    }

    fn list(&self) -> Vec<String> {
        self.words.iter().map(|w| w.listed.clone()).collect()
    }

    /// The listed words `body` has, as people read it.
    pub fn find(&self, body: &str, emoji: &[CustomEmoji]) -> Vec<String> {
        if self.words.is_empty() {
            return Vec::new();
        }
        // The numbers in links to channels and in emoji are nothing anyone wrote.
        let body = channel_link::untag(body, |_| "#".into(), body.len());
        let body = automod::fold(&emoji::untag(&body, emoji));
        // `b**a**d` reads as "bad".
        let bare: String = body.chars().filter(|c| !matches!(c, '*' | '~' | '|' | '`')).collect();
        let bare = (bare != body).then_some(bare);
        let has = |w: &&Word| w.is_in(&body) || bare.as_deref().is_some_and(|bare| w.is_in(bare));
        self.words.iter().filter(has).map(|w| w.listed.clone()).collect()
    }
}

impl Word {
    fn is_in(&self, body: &str) -> bool {
        let joins = |a: Option<char>, b: Option<char>| {
            a.is_some_and(char::is_alphanumeric) && b.is_some_and(char::is_alphanumeric)
        };
        let mut from = 0;
        while let Some(at) = body[from..].find(&self.text).map(|at| from + at) {
            let (before, rest) = body.split_at(at);
            let after = &rest[self.text.len()..];
            let starts = self.open.0 || !joins(before.chars().next_back(), rest.chars().next());
            let ends = self.open.1 || !joins(self.text.chars().next_back(), after.chars().next());
            if starts && ends {
                return true;
            }
            from = at + rest.chars().next().map_or(1, char::len_utf8);
        }
        false
    }
}

// ---------------------------------------------------------------------------------------------
// Database

/// A message on its way to being held.
pub struct New<'a> {
    pub channel: ChannelId,
    pub uid: &'a str,
    pub nickname: &'a str,
    pub body: &'a str,
    /// `here` is left out: that's whoever is there once it's approved.
    pub pings: Pings,
    pub reply_to: Option<MessageId>,
    pub files: &'a [AttachmentId],
    pub words: &'a [String],
    /// The scheduled message this is, which comes off the schedule once it's held.
    pub scheduled: Option<ScheduledId>,
}

impl Db {
    async fn automod_words(&self) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT word FROM automod_words ORDER BY word").fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|(word,)| word).collect())
    }

    /// False, and nothing changed, if that would be more than [`MAX_WORDS`].
    async fn change_automod_words(&self, add: &[String], remove: &[String]) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        for word in remove {
            sqlx::query("DELETE FROM automod_words WHERE word = ?").bind(word).execute(&mut *tx).await?;
        }
        for word in add {
            sqlx::query("INSERT OR IGNORE INTO automod_words (word) VALUES (?)").bind(word).execute(&mut *tx).await?;
        }
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM automod_words").fetch_one(&mut *tx).await?;
        if !add.is_empty() && count > MAX_WORDS as i64 {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Stores a message to be looked at, and returns the id it takes. `None`, and nothing stored, if
    /// any of its files isn't there to use or it isn't scheduled any more.
    async fn hold_message(&self, new: &New<'_>) -> anyhow::Result<Option<MessageId>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(id) = new.scheduled
            && !crate::scheduled::take_scheduled(&mut tx, id).await?
        {
            return Ok(None);
        }
        // Ids are never used again, so this one is its own once it has been in the table.
        let (id, ms): (i64, i64) = sqlx::query_as(concat!(
            "INSERT INTO messages (channel_id, author_uid, author_nickname, body, sent_at, sent_ms)
             SELECT ?1, '', '', '', t / 1000, t FROM (SELECT ",
            next_ms!(),
            " AS t) RETURNING id, sent_ms"
        ))
        .bind(new.channel)
        .bind(now_ms())
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM messages WHERE id = ?").bind(id).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO held_messages (id, channel_id, author_uid, author_nickname, body, sent_at, sent_ms, pings,
                                        mass_mention, role_pings, reply_to, words)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(new.channel)
        .bind(new.uid)
        .bind(new.nickname)
        .bind(new.body)
        .bind(ms / 1000)
        .bind(ms)
        .bind(new.pings.people.join(" "))
        .bind(new.pings.mass.map(MassMention::word))
        .bind(new.pings.roles.iter().map(i64::to_string).collect::<Vec<_>>().join(" "))
        .bind(new.reply_to)
        .bind(serde_json::to_string(new.words)?)
        .execute(&mut *tx)
        .await?;
        if !crate::attachments::claim(&mut tx, new.files, new.uid, new.channel, Holder::Held(id)).await? {
            return Ok(None);
        }
        tx.commit().await?;
        Ok(Some(id))
    }

    /// Everything that's waiting, oldest first.
    async fn held_messages(&self) -> anyhow::Result<Vec<HeldMessage>> {
        let rows = sqlx::query(
            "SELECT m.id, m.author_uid, m.author_nickname, m.body, m.sent_at, m.pings, m.mass_mention, m.role_pings,
                    NULL, NULL, NULL, NULL, m.reply_to, o.author_uid, o.author_nickname, o.body, m.channel_id, m.words
             FROM held_messages m LEFT JOIN messages o ON o.id = m.reply_to AND o.channel_id = m.channel_id
             ORDER BY m.id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut held = Vec::with_capacity(rows.len());
        for row in &rows {
            let message = message_from_row(row.try_get(16)?, MessageRow::from_row(row)?);
            held.push(HeldMessage { message, words: serde_json::from_str(row.try_get(17)?).unwrap_or_default() });
        }
        // For the files of what they answer.
        self.add_attachments(held.iter_mut().map(|h| &mut h.message)).await?;
        let files: Vec<crate::attachments::FileRow> = sqlx::query_as(
            "SELECT held_id, a.id, name, media_type, a.size, p.id, p.size
             FROM attachments a LEFT JOIN attachment_previews p ON p.attachment_id = a.id
             WHERE held_id IS NOT NULL ORDER BY held_id, position",
        )
        .fetch_all(&self.pool)
        .await?;
        for (message, file) in files.into_iter().filter_map(crate::attachments::file_from_row) {
            if let Some(held) = held.iter_mut().find(|h| h.message.id == message) {
                held.message.attachments.push(file);
            }
        }
        Ok(held)
    }

    /// How many messages are waiting, and how many of those are `uid`'s.
    async fn held_count(&self, uid: &str) -> anyhow::Result<(i64, i64)> {
        Ok(sqlx::query_as("SELECT COUNT(*), COUNT(*) FILTER (WHERE author_uid = ?) FROM held_messages")
            .bind(uid)
            .fetch_one(&self.pool)
            .await?)
    }

    /// Puts a held message in its channel, with whoever an `@here` in it reaches. False if it isn't
    /// waiting.
    async fn release_message(&self, id: MessageId, here: &[String]) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let done = sqlx::query(
            "INSERT INTO messages (id, channel_id, author_uid, author_nickname, body, sent_at, sent_ms, pings,
                                   mass_mention, role_pings, reply_to)
             SELECT id, channel_id, author_uid, author_nickname, body, sent_at, sent_ms, pings, mass_mention, role_pings,
                    reply_to
             FROM held_messages WHERE id = ?",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query("UPDATE attachments SET message_id = held_id, held_id = NULL WHERE held_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        crate::db::add_here_pings(&mut tx, id, here).await?;
        sqlx::query("DELETE FROM held_messages WHERE id = ?").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Deletes a held message with its files. False if it isn't waiting.
    async fn drop_held(&self, id: MessageId) -> anyhow::Result<bool> {
        let done = sqlx::query("DELETE FROM held_messages WHERE id = ?").bind(id).execute(&self.pool).await?;
        Ok(done.rows_affected() > 0)
    }
}

// ---------------------------------------------------------------------------------------------
// Holding and deciding

impl Ctx {
    /// Reads the list again after a change, or at startup.
    pub async fn reload_automod(&self) -> anyhow::Result<Vec<String>> {
        let filter = Filter::new(self.db.automod_words().await?);
        let list = filter.list();
        *self.automod.write().unwrap() = std::sync::Arc::new(filter);
        Ok(list)
    }

    /// The listed words in `body`, from someone with `perms` on the server. None in a moderator's.
    pub fn held_for(&self, perms: Permissions, body: &str) -> Vec<String> {
        if perms.has(Permissions::DELETE_MESSAGES) {
            return Vec::new();
        }
        let filter = self.automod.read().unwrap().clone();
        filter.find(body, &self.config().custom_emoji())
    }

    /// Why `uid` can't have another message waiting, if they can't.
    async fn held_full(&self, uid: &str) -> anyhow::Result<Option<String>> {
        let (all, theirs) = self.db.held_count(uid).await?;
        Ok(if theirs >= MAX_HELD_EACH as i64 {
            Some(format!("you already have {theirs} messages waiting for a moderator; wait until they've looked"))
        } else if all >= MAX_HELD as i64 {
            Some("a moderator has to look at this message, and they have too many waiting; try again later".into())
        } else {
            None
        })
    }

    /// Holds a message, and tells its author and the moderators. Its id, or why it couldn't be held.
    pub async fn hold(&self, new: New<'_>) -> anyhow::Result<Result<MessageId, String>> {
        let _guard = self.held_lock.lock().await;
        if let Some(why) = self.held_full(new.uid).await? {
            return Ok(Err(why));
        }
        let Some(id) = self.db.hold_message(&new).await? else {
            return Ok(Err(crate::attachments::FILES_MISSING.into()));
        };
        tracing::info!(uid = new.uid, channel = new.channel, message = id, "held a message for a moderator");
        if let Some(held) = self.db.held_messages().await?.into_iter().find(|h| h.message.id == id) {
            let author = |u: &UserInfo| u.uid == new.uid;
            let theirs = HeldMessage { words: Vec::new(), ..held.clone() };
            let moderates = |u: &UserInfo| self.moderates(u, new.channel);
            self.hub.broadcast_if(&ServerMsg::MessageHeld(held), moderates);
            self.hub.broadcast_if(&ServerMsg::MessageHeld(theirs), |u| author(u) && !moderates(u));
        }
        Ok(Ok(id))
    }

    /// Whether `user` decides about messages held in `channel`.
    pub fn moderates(&self, user: &UserInfo, channel: ChannelId) -> bool {
        user.permissions(&self.roles()).has(Permissions::DELETE_MESSAGES) && self.can_view(user, channel)
    }

    /// Answers [`fireside_proto::ClientMsg::FetchHeld`].
    pub async fn send_held(&self, session: SessionId) -> anyhow::Result<()> {
        let _guard = self.held_lock.lock().await;
        let list = self.db.held_messages().await?;
        // Looked up only now, so it goes by what they may see as it's sent.
        let Some((tx, _, me)) = self.hub.handle(session) else { return Ok(()) };
        let theirs = list.into_iter().filter_map(|mut h| {
            if !self.moderates(&me, h.message.channel) {
                if h.message.author_uid != me.uid {
                    return None;
                }
                h.words.clear();
            }
            Some(h)
        });
        let _ = tx.send(ServerMsg::HeldMessages(theirs.collect()));
        Ok(())
    }

    /// What whoever is on `session` decided about a held message, or why they can't.
    pub async fn review_held(
        &self,
        session: SessionId,
        id: MessageId,
        approve: bool,
    ) -> anyhow::Result<Result<(), String>> {
        let _guard = self.held_lock.lock().await;
        let Some(me) = self.hub.user(session) else { return Ok(Ok(())) };
        let list = self.db.held_messages().await?;
        let found = list.into_iter().find(|h| h.message.id == id);
        let mine = found.as_ref().is_some_and(|h| h.message.author_uid == me.uid);
        let found = found.filter(|h| mine || self.moderates(&me, h.message.channel));
        let Some(HeldMessage { message: m, words }) = found else {
            return Ok(Err("that message isn't waiting any more".into()));
        };
        if approve && !self.moderates(&me, m.channel) {
            return Ok(Err("a moderator has to approve that message".into()));
        }
        let outcome = if approve {
            let here = crate::reads::here(self, m.channel, &m.author_uid, m.mass);
            if !self.db.release_message(id, &here).await? {
                return Ok(Err("that message isn't waiting any more".into()));
            }
            HeldOutcome::Approved
        } else {
            self.db.drop_held(id).await?;
            self.attachments.sweep_soon();
            if mine { HeldOutcome::Removed } else { HeldOutcome::Declined }
        };
        tracing::info!(uid = %me.uid, channel = m.channel, message = id, "{outcome:?} a held message by {}", m.author_uid);
        let kind = match outcome {
            HeldOutcome::Approved => AuditKind::HeldApproved,
            HeldOutcome::Removed => AuditKind::HeldWithdrawn,
            _ => AuditKind::HeldDeclined,
        };
        let channels = self.channels();
        let channel = channels.iter().find(|c| c.id == m.channel);
        let decided = AuditEntry {
            channel: channel.map(|c| c.kind),
            place: channel.map(|c| subject(c.id, &c.name)),
            changes: word_changes(&[], &words),
            ..entry(person(&me), kind, subject(&m.author_uid, &m.author_nickname))
        };
        self.held_gone(HeldReview { channel: m.channel, message: id, author_uid: m.author_uid, outcome });
        {
            let _guard = self.audit_lock.lock().await;
            self.log_action(decided).await;
        }
        if approve && let Some(message) = self.db.message(m.channel, id).await? {
            self.broadcast_in(m.channel, &ServerMsg::Text(message));
        }
        Ok(Ok(()))
    }

    fn held_gone(&self, review: HeldReview) {
        let (author, channel) = (review.author_uid.clone(), review.channel);
        let concerns = |u: &UserInfo| u.uid == author || self.moderates(u, channel);
        self.hub.broadcast_if(&ServerMsg::HeldReviewed(review), concerns);
    }

    /// Drops everything `uid` has waiting: they're banned.
    pub async fn drop_held_of(&self, uid: &str) -> anyhow::Result<()> {
        let _guard = self.held_lock.lock().await;
        for m in self.db.held_messages().await?.into_iter().map(|h| h.message).filter(|m| m.author_uid == uid) {
            if self.db.drop_held(m.id).await? {
                let outcome = HeldOutcome::Removed;
                self.held_gone(HeldReview { channel: m.channel, message: m.id, author_uid: m.author_uid, outcome });
            }
        }
        Ok(())
    }

    /// Changes the list for `me`, who may, and sends it to whoever may see it, or says why not. Call
    /// with `role_lock` held.
    pub async fn change_automod_words(
        &self,
        me: &UserInfo,
        add: Vec<String>,
        remove: Vec<String>,
    ) -> anyhow::Result<Result<(), String>> {
        if add.len() > MAX_WORDS || remove.len() > MAX_WORDS {
            return Ok(Err(format!("the list can have at most {MAX_WORDS} words and phrases")));
        }
        let mut clean = Vec::with_capacity(add.len());
        for word in &add {
            match automod::clean_word(word) {
                Ok(word) => clean.push(word),
                Err(why) => return Ok(Err(why.into())),
            }
        }
        let had = self.automod_list();
        if !self.db.change_automod_words(&clean, &remove).await? {
            return Ok(Err(format!("the list can have at most {MAX_WORDS} words and phrases")));
        }
        let list = self.reload_automod().await?;
        let without = |list: &[String], other: &HashSet<&String>| -> Vec<String> {
            list.iter().filter(|w| !other.contains(w)).cloned().collect()
        };
        let lost = without(&had, &list.iter().collect());
        let gained = without(&list, &had.iter().collect());
        if !lost.is_empty() || !gained.is_empty() {
            let _guard = self.audit_lock.lock().await;
            let changes = word_changes(&lost, &gained);
            // It's done to the server's one list, which has no id.
            self.log_action(AuditEntry { changes, ..entry(person(me), AuditKind::AutomodWords, subject("", "")) })
                .await;
        }
        let roles = self.roles();
        let may_see = |u: &UserInfo| u.permissions(&roles).has(Permissions::EDIT_SERVER);
        self.hub.broadcast_if(&ServerMsg::AutomodWords(list), may_see);
        Ok(Ok(()))
    }

    /// The list, for someone who may see it.
    pub fn automod_list(&self) -> Vec<String> {
        self.automod.read().unwrap().list()
    }
}

#[cfg(test)]
mod tests {
    use fireside_proto::attachment::{Preview, UploadTarget};
    use fireside_proto::audit::{self, AuditChange, AuditField, AuditFilter};
    use fireside_proto::{AdminAction, ChannelKind, ClientMsg, EVERYONE_ROLE, RoleId, TextMessage};

    use super::*;
    use crate::conn::tests::{Device, Server, server};

    fn find(list: &[&str], body: &str) -> Vec<String> {
        let list = list.iter().map(|w| automod::clean_word(w).unwrap()).collect();
        Filter::new(list).find(body, &[])
    }

    #[test]
    fn a_word_matches_whole_words_in_any_case() {
        for has in ["bad", "BAD!", "so bad.", "bad-tempered", "snake_bad_case", "(bad)", "a\nbad\nb", "notbad bad"] {
            assert_eq!(find(&["bad"], has), ["bad"], "{has}");
        }
        for hasnt in ["", "badly", "notbad", "b ad", "bäd", "bad1"] {
            assert!(find(&["bad"], hasnt).is_empty(), "{hasnt}");
        }
    }

    #[test]
    fn stars_let_it_match_part_of_a_word() {
        let hits = |word: &str| ["bad", "badly", "notbad", "notbadly"].map(|body| !find(&[word], body).is_empty());
        assert_eq!(hits("bad"), [true, false, false, false]);
        assert_eq!(hits("bad*"), [true, true, false, false]);
        assert_eq!(hits("*bad"), [true, false, true, false]);
        assert_eq!(hits("*bad*"), [true; 4]);
    }

    #[test]
    fn phrases_symbols_and_overlaps_match() {
        assert_eq!(find(&["buy now"], "BUY \n  now!!"), ["buy now"]);
        assert!(find(&["buy now"], "buynow").is_empty());
        assert_eq!(find(&["$$$"], "win$$$fast"), ["$$$"]);
        // The first place it could start is in the middle of a word; the next overlaps it.
        assert_eq!(find(&["a a"], "ba a a"), ["a a"]);
        assert_eq!(find(&["ärger"], "ÄRGER"), ["ärger"]);
        assert_eq!(find(&["one", "two", "three"], "three, one"), ["one", "three"]);
    }

    #[test]
    fn formatting_and_hidden_characters_dont_get_past_it() {
        for body in ["b**a**d", "**bad**", "||b||ad", "b~~a~~d", "b\u{200b}a\u{ad}d", "`bad`"] {
            assert_eq!(find(&["bad"], body), ["bad"], "{body:?}");
        }
    }

    #[test]
    fn numbers_nobody_wrote_dont_count() {
        let link = channel_link::token(123);
        assert!(find(&["123"], &format!("see {link}")).is_empty());
        assert_eq!(find(&["123"], &format!("see {link} 123")), ["123"]);
    }

    // -----------------------------------------------------------------------------------------

    struct Room {
        s: Server,
        general: ChannelId,
        admin: Device,
        /// Holds Delete messages and nothing else.
        moderator: Device,
        ash: Device,
        wren: Device,
    }

    async fn role(ctx: &Ctx, name: &str, permissions: Permissions) -> RoleId {
        let id = ctx.db.create_role(name, None, permissions, false, false).await.unwrap();
        ctx.reload_roles().await.unwrap();
        id
    }

    /// Everyone connected, with "bad" on the list and nothing in anyone's queue.
    async fn room() -> Room {
        let s = server().await;
        let general = s.ctx.channels().iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;
        let moderators = role(&s.ctx, "Moderators", Permissions::DELETE_MESSAGES).await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let moderator = Device::with_roles(&s.ctx, "moderator", &[moderators]).await;
        let ash = Device::connect(&s.ctx, "ash", false).await;
        let wren = Device::connect(&s.ctx, "wren", false).await;
        admin.send(change(&["bad"], &[])).await;
        let mut room = Room { s, general, admin, moderator, ash, wren };
        room.clear();
        room
    }

    impl Room {
        fn clear(&mut self) {
            for d in [&mut self.admin, &mut self.moderator, &mut self.ash, &mut self.wren] {
                d.received();
            }
        }

        /// What `ash` says that's held, and its id.
        async fn held(&mut self, body: &str) -> MessageId {
            self.ash.send(say(self.general, body)).await;
            let held = held(&self.ash.received());
            assert_eq!(held.len(), 1, "{body}");
            held[0].message.id
        }

        async fn history(&self) -> Vec<TextMessage> {
            self.s.ctx.db.history(self.general).await.unwrap()
        }

        async fn waiting(&self) -> Vec<HeldMessage> {
            self.s.ctx.db.held_messages().await.unwrap()
        }
    }

    fn change(add: &[&str], remove: &[&str]) -> ClientMsg {
        let owned = |list: &[&str]| list.iter().map(|w| (*w).to_owned()).collect();
        ClientMsg::Admin(AdminAction::ChangeAutomodWords { add: owned(add), remove: owned(remove) })
    }

    fn say(channel: ChannelId, body: &str) -> ClientMsg {
        ClientMsg::SendText {
            channel,
            body: body.into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            reply_to: None,
            attachments: Vec::new(),
        }
    }

    fn review(message: MessageId, approve: bool) -> ClientMsg {
        ClientMsg::ReviewHeld { message, approve }
    }

    fn held(msgs: &[ServerMsg]) -> Vec<HeldMessage> {
        msgs.iter().filter_map(|m| if let ServerMsg::MessageHeld(h) = m { Some(h.clone()) } else { None }).collect()
    }

    fn outcomes(msgs: &[ServerMsg]) -> Vec<(MessageId, HeldOutcome)> {
        let outcome = |m: &ServerMsg| {
            if let ServerMsg::HeldReviewed(r) = m { Some((r.message, r.outcome)) } else { None }
        };
        msgs.iter().filter_map(outcome).collect()
    }

    fn texts(msgs: &[ServerMsg]) -> Vec<TextMessage> {
        msgs.iter().filter_map(|m| if let ServerMsg::Text(t) = m { Some(t.clone()) } else { None }).collect()
    }

    fn errors(msgs: &[ServerMsg]) -> Vec<String> {
        let error = |m: &ServerMsg| if let ServerMsg::Error { message } = m { Some(message.clone()) } else { None };
        msgs.iter().filter_map(error).collect()
    }

    fn bodies(list: &[TextMessage]) -> Vec<&str> {
        list.iter().map(|m| m.body.as_str()).collect()
    }

    #[tokio::test]
    async fn only_its_author_and_moderators_hear_of_a_held_message() {
        let mut r = room().await;
        r.ash.send(say(r.general, "that's bad")).await;
        let got = r.ash.received();
        assert!(texts(&got).is_empty() && errors(&got).is_empty());
        let theirs = held(&got);
        assert_eq!(theirs[0].message.body, "that's bad");
        assert!(theirs[0].words.is_empty(), "they aren't told which word");
        for d in [&mut r.admin, &mut r.moderator] {
            let got = d.received();
            assert!(texts(&got).is_empty());
            assert_eq!(held(&got)[0].words, ["bad"]);
        }
        assert!(r.wren.received().is_empty(), "nobody else hears a thing");
        // Nor is it anywhere they could find it.
        assert!(r.history().await.is_empty());
        let id = theirs[0].message.id;
        assert!(r.s.ctx.db.message(r.general, id).await.unwrap().is_none());
        let query = fireside_proto::SearchQuery { text: "bad".into(), ..Default::default() };
        r.wren.send(ClientMsg::SearchMessages { id: 1, query, before: None }).await;
        let found = r.wren.received().into_iter().find_map(|m| match m {
            ServerMsg::SearchResults { messages, .. } => Some(messages),
            _ => None,
        });
        assert_eq!(found, Some(Vec::new()));
    }

    #[tokio::test]
    async fn approved_it_takes_the_place_it_was_sent_in() {
        let mut r = room().await;
        r.wren.send(say(r.general, "before")).await;
        let id = r.held("bad").await;
        r.wren.send(say(r.general, "after")).await;
        assert_eq!(bodies(&r.history().await), ["before", "after"]);
        r.clear();
        r.moderator.send(review(id, true)).await;
        let history = r.history().await;
        assert_eq!(bodies(&history), ["before", "bad", "after"]);
        assert_eq!(history[1].id, id);
        // By time as well, which is what IRC clients page through.
        let times: Vec<(i64,)> =
            sqlx::query_as("SELECT sent_ms FROM messages ORDER BY id").fetch_all(&r.s.ctx.db.pool).await.unwrap();
        assert!(times.windows(2).all(|t| t[0] < t[1]), "{times:?}");
        // Everyone gets it, and whoever had it waiting hears first that it isn't.
        let wren = r.wren.received();
        assert_eq!((texts(&wren), outcomes(&wren)), (vec![history[1].clone()], Vec::new()));
        for d in [&mut r.ash, &mut r.moderator, &mut r.admin] {
            let mut got = d.received();
            // The administrator is told of the audit log's entry as well.
            got.retain(|m| !matches!(m, ServerMsg::AuditLogged(_)));
            assert!(matches!(&got[..], [ServerMsg::HeldReviewed(_), ServerMsg::Text(_)]), "{got:?}");
            assert_eq!(outcomes(&got), [(id, HeldOutcome::Approved)]);
        }
        assert!(r.waiting().await.is_empty());
        // It can be found from now on, and only goes in once.
        r.admin.send(review(id, true)).await;
        assert_eq!(errors(&r.admin.received()).len(), 1);
        assert_eq!(r.history().await.len(), 3);
    }

    #[tokio::test]
    async fn declined_or_taken_back_its_gone() {
        let mut r = room().await;
        for (author, outcome) in [(false, HeldOutcome::Declined), (true, HeldOutcome::Removed)] {
            let id = r.held("bad").await;
            r.clear();
            let by = if author { &mut r.ash } else { &mut r.moderator };
            by.send(review(id, false)).await;
            for d in [&mut r.ash, &mut r.moderator] {
                assert_eq!(outcomes(&d.received()), [(id, outcome)]);
            }
            assert!(r.wren.received().is_empty());
            assert!(r.waiting().await.is_empty() && r.history().await.is_empty());
        }
    }

    #[tokio::test]
    async fn only_moderators_who_see_the_channel_decide() {
        let mut r = room().await;
        let id = r.held("bad").await;
        // Its author can't approve it, and to anyone else it doesn't exist.
        r.ash.send(review(id, true)).await;
        r.wren.send(review(id, true)).await;
        r.wren.send(review(id, false)).await;
        assert_eq!(errors(&r.ash.received()).len(), 1);
        assert_eq!(errors(&r.wren.received()).len(), 2);
        assert_eq!(r.waiting().await.len(), 1);
        // A moderator the channel is hidden from is like anyone else.
        let hide = AdminAction::SetChannelOverwrite {
            channel: r.general,
            role: EVERYONE_ROLE,
            change: Permissions::VIEW_CHANNELS,
            allow: Permissions::NONE,
            deny: Permissions::VIEW_CHANNELS,
        };
        r.admin.send(ClientMsg::Admin(hide)).await;
        r.clear();
        r.moderator.send(ClientMsg::FetchHeld).await;
        assert!(matches!(&r.moderator.received()[..], [ServerMsg::HeldMessages(list)] if list.is_empty()));
        r.moderator.send(review(id, true)).await;
        assert_eq!(errors(&r.moderator.received()).len(), 1);
        r.admin.send(review(id, true)).await;
        assert_eq!(r.history().await.len(), 1);
    }

    #[tokio::test]
    async fn the_list_of_whats_waiting_is_for_whoever_may_see_it() {
        let mut r = room().await;
        let id = r.held("bad").await;
        r.clear();
        let mut seen = Vec::new();
        for d in [&mut r.moderator, &mut r.ash, &mut r.wren] {
            d.send(ClientMsg::FetchHeld).await;
            let got = d.received();
            let [ServerMsg::HeldMessages(list)] = &got[..] else { panic!("{got:?}") };
            seen.push(list.iter().map(|h| (h.message.id, h.words.len())).collect::<Vec<_>>());
        }
        assert_eq!(seen, [vec![(id, 1)], vec![(id, 0)], vec![]]);
    }

    #[tokio::test]
    async fn moderators_arent_held_up() {
        let mut r = room().await;
        r.moderator.send(say(r.general, "bad")).await;
        assert_eq!(bodies(&texts(&r.wren.received())), ["bad"]);
    }

    #[tokio::test]
    async fn an_edit_cant_add_a_word_but_can_keep_one() {
        let mut r = room().await;
        r.ash.send(say(r.general, "fine")).await;
        let fine = texts(&r.ash.received())[0].id;
        let edit = |message, body: &str| ClientMsg::EditMessage {
            channel: 1,
            message,
            body: body.into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
        };
        assert_eq!(r.general, 1);
        r.ash.send(edit(fine, "bad")).await;
        assert_eq!(errors(&r.ash.received()), [NOT_IN_AN_EDIT]);
        assert_eq!(bodies(&r.history().await), ["fine"]);
        // One a moderator let through can have its spelling fixed.
        let id = r.held("bda bad").await;
        r.moderator.send(review(id, true)).await;
        r.ash.received();
        r.ash.send(edit(id, "bad bad")).await;
        assert!(errors(&r.ash.received()).is_empty());
        assert_eq!(bodies(&r.history().await), ["fine", "bad bad"]);
    }

    #[tokio::test]
    async fn a_scheduled_message_is_held_when_its_due() {
        let mut r = room().await;
        let at = crate::db::now() + 3600;
        let (body, pings, role_pings) = ("bad".into(), Vec::new(), Vec::new());
        r.ash.send(ClientMsg::ScheduleText { channel: r.general, body, pings, role_pings, send_at: at }).await;
        sqlx::query("UPDATE scheduled_messages SET send_at = 1").execute(&r.s.ctx.db.pool).await.unwrap();
        r.clear();
        crate::scheduled::post_due(&r.s.ctx).await.unwrap();
        assert_eq!(held(&r.moderator.received()).len(), 1);
        assert!(r.history().await.is_empty());
        assert!(r.s.ctx.db.scheduled_for("ash").await.unwrap().is_empty());
        // With no room for more, it waits rather than getting lost.
        for _ in 1..MAX_HELD_EACH {
            let (uid, words) = ("ash", ["bad".to_owned()]);
            let new = New {
                channel: r.general,
                uid,
                nickname: uid,
                body: "bad",
                pings: Pings::default(),
                reply_to: None,
                files: &[],
                words: &words,
                scheduled: None,
            };
            r.s.ctx.hold(new).await.unwrap().unwrap();
        }
        let (body, pings, role_pings) = ("bad".into(), Vec::new(), Vec::new());
        r.ash.send(ClientMsg::ScheduleText { channel: r.general, body, pings, role_pings, send_at: at }).await;
        sqlx::query("UPDATE scheduled_messages SET send_at = 1").execute(&r.s.ctx.db.pool).await.unwrap();
        crate::scheduled::post_due(&r.s.ctx).await.unwrap();
        let waiting = r.s.ctx.db.scheduled_for("ash").await.unwrap();
        assert!(waiting[0].send_at > 1 && waiting[0].failed.is_none(), "{waiting:?}");
        // And so does one sent straight away: it's refused, saying why.
        r.ash.received();
        r.ash.send(say(r.general, "bad")).await;
        let got = r.ash.received();
        assert!(held(&got).is_empty() && errors(&got).len() == 1, "{got:?}");
        // Anything else still goes out.
        r.ash.send(say(r.general, "good")).await;
        assert_eq!(texts(&r.ash.received()).len(), 1);
    }

    #[tokio::test]
    async fn replies_and_pings_are_kept_and_here_is_whoever_is_there_now() {
        let mut r = room().await;
        let caller = role(&r.s.ctx, "Caller", Permissions::MENTION_EVERYONE).await;
        let mut fern = Device::with_roles(&r.s.ctx, "fern", &[caller]).await;
        r.wren.send(say(r.general, "question?")).await;
        let to = texts(&r.wren.received())[0].id;
        fern.received();
        let mut msg = say(r.general, "@here @ash bad");
        if let ClientMsg::SendText { reply_to, pings, .. } = &mut msg {
            (*reply_to, *pings) = (Some(to), vec!["ash".into()]);
        }
        fern.send(msg).await;
        let waiting = held(&fern.received())[0].message.clone();
        assert_eq!(waiting.reply.as_ref().unwrap().original.as_ref().unwrap().snippet, "question?");
        r.wren.received();
        let Room { s, wren, mut moderator, .. } = r;
        wren.disconnect();
        let _late = Device::connect(&s.ctx, "late", false).await;
        moderator.send(review(waiting.id, true)).await;
        let sent = s.ctx.db.message(waiting.channel, waiting.id).await.unwrap().unwrap();
        assert_eq!(sent, waiting, "what they saw is what was sent");
        assert_eq!((&sent.pings[..], sent.mass), (&["ash".to_owned()][..], Some(MassMention::Here)));
        let here: Vec<(String,)> =
            sqlx::query_as("SELECT uid FROM here_pings ORDER BY uid").fetch_all(&s.ctx.db.pool).await.unwrap();
        let here: Vec<&str> = here.iter().map(|(uid,)| uid.as_str()).collect();
        assert_eq!(here, ["admin", "ash", "late", "moderator"]);
    }

    #[tokio::test]
    async fn only_moderators_can_open_its_files_until_its_approved() {
        let mut r = room().await;
        let [id, preview] = [7, 8].map(|n| AttachmentId([n; 16]));
        for (upload, size, preview_of) in [(id, 3, None), (preview, 2, Some(id))] {
            let start = ClientMsg::StartUpload {
                id: upload,
                target: UploadTarget::Channel(r.general),
                name: "pic.png".into(),
                media_type: "image/png".into(),
                size,
                preview_of,
            };
            r.ash.send(start).await;
            r.ash.send(ClientMsg::UploadChunk { id: upload, data: vec![1; size as usize] }).await;
        }
        r.ash.received();
        let mut msg = say(r.general, "bad");
        if let ClientMsg::SendText { attachments, .. } = &mut msg {
            attachments.push(id);
        }
        r.ash.send(msg.clone()).await;
        let waiting = held(&r.ash.received())[0].message.clone();
        assert_eq!(waiting.attachments[0].name, "pic.png");
        assert_eq!(waiting.attachments[0].preview, Some(Preview { id: preview, size: 2 }), "to see it by");
        // It's taken, though the message isn't out.
        r.ash.send(msg).await;
        assert_eq!(errors(&r.ash.received()), [crate::attachments::FILES_MISSING]);
        let ctx = r.s.ctx.clone();
        let can = |d: &Device| {
            let (ctx, me) = (ctx.clone(), ctx.hub.user(d.session()));
            async move {
                let mut can = Vec::new();
                for id in [id, preview] {
                    let got = crate::attachments::fetch(&ctx, me.as_ref(), id, 0).await.unwrap();
                    can.push(matches!(got, ServerMsg::AttachmentChunk { .. }));
                }
                assert_eq!(can[0], can[1], "a preview is for whoever may have its file");
                can[0]
            }
        };
        assert_eq!([can(&r.moderator).await, can(&r.ash).await, can(&r.wren).await], [true, true, false]);
        // Cleaning up leaves it be.
        sqlx::query("UPDATE attachments SET created_at = 1").execute(&ctx.db.pool).await.unwrap();
        crate::attachments::sweep(&ctx).await.unwrap();
        r.moderator.send(review(waiting.id, true)).await;
        assert!(can(&r.wren).await);
        assert_eq!(r.history().await[0].attachments, waiting.attachments);

        // Turned down, both are gone, for moderators too. As they'd be with a message that's deleted.
        sqlx::query("UPDATE attachments SET message_id = NULL, held_id = ?")
            .bind(r.held("bad").await)
            .execute(&ctx.db.pool)
            .await
            .unwrap();
        assert!(can(&r.moderator).await && !can(&r.wren).await);
        let again = r.waiting().await.pop().unwrap();
        assert_eq!(again.message.attachments, waiting.attachments);
        r.moderator.send(review(again.message.id, false)).await;
        crate::attachments::sweep(&ctx).await.unwrap();
        assert!(!can(&r.moderator).await && !can(&r.ash).await);
        let left = "SELECT (SELECT COUNT(*) FROM attachment_previews) + (SELECT COUNT(*) FROM attachment_trash)";
        assert_eq!(sqlx::query_scalar::<_, i64>(left).fetch_one(&ctx.db.pool).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_ban_takes_what_they_had_waiting() {
        let mut r = room().await;
        let id = r.held("bad").await;
        r.clear();
        r.admin.send(ClientMsg::Admin(AdminAction::BanMember { uid: "ash".into(), reason: String::new() })).await;
        assert_eq!(outcomes(&r.moderator.received()), [(id, HeldOutcome::Removed)]);
        assert!(r.waiting().await.is_empty());
    }

    #[tokio::test]
    async fn the_word_list_takes_edit_server_and_outlasts_a_restart() {
        let mut r = room().await;
        // Being a moderator isn't enough to see or change it.
        r.moderator.send(ClientMsg::FetchAutomodWords).await;
        r.moderator.send(change(&["worse"], &["bad"])).await;
        let got = r.moderator.received();
        assert_eq!((errors(&got).len(), got.len()), (2, 2), "{got:?}");
        r.admin.send(change(&[" Worse ", "worse", "awful*"], &["bad"])).await;
        let list = ["awful*", "worse"].map(str::to_owned).to_vec();
        assert!(r.admin.received().contains(&ServerMsg::AutomodWords(list.clone())));
        assert!(r.moderator.received().is_empty());
        r.ash.send(say(r.general, "bad")).await;
        assert_eq!(texts(&r.ash.received()).len(), 1);
        r.held("WORSE").await;
        // One that can't go on the list changes nothing.
        r.admin.received();
        r.admin.send(change(&["fine", "b*d"], &["worse"])).await;
        assert_eq!(errors(&r.admin.received()).len(), 1);
        assert_eq!(r.s.ctx.automod_list(), list);
        // Nor does going over the limit.
        let many: Vec<String> = (0..MAX_WORDS).map(|i| format!("w{i}")).collect();
        r.admin.send(ClientMsg::Admin(AdminAction::ChangeAutomodWords { add: many, remove: Vec::new() })).await;
        assert_eq!(errors(&r.admin.received()).len(), 1);
        assert_eq!(r.s.ctx.db.automod_words().await.unwrap(), list);
        *r.s.ctx.automod.write().unwrap() = Default::default();
        assert_eq!(r.s.ctx.reload_automod().await.unwrap(), list);
    }

    #[tokio::test]
    async fn older_apps_are_told_in_words() {
        let mut r = room().await;
        let mut old = Device::connect(&r.s.ctx, "olive", false).await.speaking(automod::SINCE - 1);
        old.received();
        old.send(say(r.general, "bad")).await;
        let got = old.received();
        assert_eq!((errors(&got), got.len()), (vec![HELD.to_owned()], 1));
        assert_eq!(held(&r.moderator.received()).len(), 1);
    }

    fn logged(msgs: &[ServerMsg]) -> Vec<AuditEntry> {
        msgs.iter().filter_map(|m| if let ServerMsg::AuditLogged(e) = m { Some(e.clone()) } else { None }).collect()
    }

    /// The words an entry lists as taken off, and as added or found.
    fn words(e: &AuditEntry) -> (Vec<&str>, Vec<&str>) {
        let words = |of: fn(&AuditChange) -> &str| {
            e.changes.iter().filter(|c| c.field == AuditField::Word).map(of).filter(|w| !w.is_empty()).collect()
        };
        (words(|c| &c.old), words(|c| &c.new))
    }

    #[tokio::test]
    async fn what_was_decided_is_in_the_audit_log_without_the_message() {
        let mut r = room().await;
        for (who, approve, kind) in [
            ("moderator", true, AuditKind::HeldApproved),
            ("moderator", false, AuditKind::HeldDeclined),
            ("ash", false, AuditKind::HeldWithdrawn),
        ] {
            let id = r.held("a bad secret").await;
            r.clear();
            let by = if who == "ash" { &mut r.ash } else { &mut r.moderator };
            by.send(review(id, approve)).await;
            assert!(logged(&by.received()).is_empty(), "it takes the permission");
            let got = logged(&r.admin.received());
            let [e] = got.as_slice() else { panic!("{got:?}") };
            assert_eq!((e.kind, e.by.id.as_str(), e.target.id.as_str()), (kind, who, "ash"));
            let place = e.place.as_ref().unwrap();
            assert_eq!((place.id.clone(), place.name.as_str()), (r.general.to_string(), "general"));
            assert_eq!(e.channel, Some(ChannelKind::Text));
            assert_eq!(words(e), (vec![], vec!["bad"]));
            assert!(!format!("{e:?}").contains("secret"));
            let (page, _) = r.s.ctx.db.audit_page(None, AuditFilter::Automod).await.unwrap();
            assert_eq!(page[0], *e, "stored as it was told of");
        }
        // One that's refused leaves nothing.
        let id = r.held("bad").await;
        r.clear();
        r.ash.send(review(id, true)).await;
        r.moderator.send(review(id + 1, true)).await;
        assert!(logged(&r.admin.received()).is_empty());
    }

    #[tokio::test]
    async fn changes_to_the_list_are_in_the_audit_log() {
        let mut r = room().await;
        r.admin.send(change(&["worse", "bad"], &["nothing"])).await;
        let got = logged(&r.admin.received());
        assert_eq!(got.iter().map(words).collect::<Vec<_>>(), [(vec![], vec!["worse"])], "only what really changed");
        assert_eq!((got[0].kind, got[0].by.id.as_str()), (AuditKind::AutomodWords, "admin"));
        r.admin.send(change(&["worst"], &["bad", "worse"])).await;
        assert_eq!(words(&logged(&r.admin.received())[0]), (vec!["bad", "worse"], vec!["worst"]));
        for (add, remove) in [(["worst"], ["bad"]), (["worst"], ["worst"]), (["*"], ["worst"])] {
            r.admin.send(change(&add, &remove)).await;
            assert!(logged(&r.admin.received()).is_empty(), "{add:?} {remove:?}");
        }
        // Of very many, some are listed and the rest counted.
        let many: Vec<String> = (0..audit::MAX_WORDS + 5).map(|i| format!("w{i}")).collect();
        r.admin.send(change(&many.iter().map(String::as_str).collect::<Vec<_>>(), &[])).await;
        let got = logged(&r.admin.received());
        assert_eq!(words(&got[0]).1.len(), audit::MAX_WORDS);
        let more = got[0].changes.last().unwrap();
        assert_eq!((more.field, more.old.as_str(), more.new.as_str()), (AuditField::MoreWords, "0", "5"));
    }
}
