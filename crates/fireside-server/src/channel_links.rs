//! Links to channels in messages (see [`fireside_proto::channel_link`]), which are stored as
//! `#!<id>`. What people type as `#name` is linked by the channels they can see, so nobody learns
//! from it which others there are, and clients that don't know links get names, by what whoever
//! reads them can see. A channel they can't see reads the same as one that's gone.

use fireside_proto::channel_link::{self, UNKNOWN};
use fireside_proto::{Channel, ChannelId, MAX_TEXT_LEN, ServerMsg, SessionId};

use crate::Ctx;

/// Longest text looked through for names, which may be longer than the ids they become. Anything
/// longer is too long for a message as it is.
const MAX_TYPED: usize = 8 * MAX_TEXT_LEN;

/// `body` with a link for each `#name` of one of `seen`, the channels its writer can see.
pub fn tag(body: &str, seen: &[Channel]) -> String {
    if body.len() > MAX_TYPED {
        return body.to_owned();
    }
    channel_link::tag(body, seen.iter().map(|c| (c.name.as_str(), c.id)))
}

/// How a link to `id` reads to someone who can see `seen`.
fn name(seen: &[Channel], id: ChannelId) -> String {
    seen.iter().find(|c| c.id == id).map_or_else(|| UNKNOWN.to_owned(), |c| format!("#{}", c.name))
}

/// `edited`, which became of the message `was` in a client from before [`channel_link::SINCE`]
/// whose person can see `seen`, with the links that client was given as names.
pub fn retag(edited: &str, was: &str, seen: &[Channel]) -> String {
    if edited.len() > MAX_TYPED {
        return edited.to_owned();
    }
    channel_link::retag(edited, was, |id| name(seen, id))
}

/// For a client from before [`channel_link::SINCE`]: the links in messages as the names of the
/// channels that `session`'s person can see now.
pub fn for_older_client(msg: &mut ServerMsg, ctx: &Ctx, session: SessionId) {
    let mut texts = texts(msg);
    texts.retain(|t| !channel_link::tokens(t).is_empty());
    if texts.is_empty() {
        return;
    }
    let seen = ctx.hub.user(session).map(|me| ctx.visible_channels(&me)).unwrap_or_default();
    for text in texts {
        // No longer than a message can be, so the client can still edit it.
        *text = channel_link::untag(text, |id| name(&seen, id), MAX_TEXT_LEN);
    }
}

/// Everything in `msg` that people wrote in a channel.
fn texts(msg: &mut ServerMsg) -> Vec<&mut String> {
    let messages = match msg {
        ServerMsg::Text(m) | ServerMsg::MessageEdited(m) | ServerMsg::PinChanged(m) => std::slice::from_mut(m),
        ServerMsg::History { messages, .. }
        | ServerMsg::HistoryBefore { messages, .. }
        | ServerMsg::HistoryAround { messages, .. }
        | ServerMsg::Pins { messages, .. }
        | ServerMsg::SearchResults { messages, .. }
        | ServerMsg::Mentions { messages, .. } => messages.as_mut_slice(),
        ServerMsg::ScheduledTexts(texts) => return texts.iter_mut().map(|t| &mut t.body).collect(),
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for m in messages {
        out.push(&mut m.body);
        out.extend(m.reply.as_mut().and_then(|r| r.original.as_mut()).map(|o| &mut o.snippet));
    }
    out
}

#[cfg(test)]
mod tests {
    use fireside_proto::channel_link::SINCE;
    use fireside_proto::{
        AdminAction, ChannelKind, ClientMsg, EVERYONE_ROLE, MessageId, Overwrite, Permissions, SearchQuery,
        TextMessage, VoiceSettings,
    };

    use super::*;
    use crate::conn::tests::{Device, Server, server};

    async fn channel(s: &Server, name: &str, kind: ChannelKind) -> ChannelId {
        let id = s.ctx.db.create_channel(name, kind, None).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        id
    }

    /// Hides `channel` from everyone but administrators, or shows it again.
    async fn hide(s: &Server, channel: ChannelId, hidden: bool) {
        let deny = if hidden { Permissions::VIEW_CHANNELS } else { Permissions::NONE };
        let overwrite = Overwrite { role: EVERYONE_ROLE, allow: Permissions::NONE, deny };
        s.ctx.db.set_overwrite(channel, overwrite).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
    }

    fn general(s: &Server) -> ChannelId {
        s.ctx.channels().iter().find(|c| c.name == "general").unwrap().id
    }

    fn text(channel: ChannelId, body: &str) -> ClientMsg {
        ClientMsg::SendText {
            channel,
            body: body.into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            reply_to: None,
            attachments: Vec::new(),
        }
    }

    fn edit(m: &TextMessage, body: &str) -> ClientMsg {
        let body = body.into();
        ClientMsg::EditMessage { channel: m.channel, message: m.id, body, pings: Vec::new(), role_pings: Vec::new() }
    }

    async fn ask(d: &mut Device, msg: ClientMsg) -> Vec<ServerMsg> {
        d.received();
        d.send(msg).await;
        d.received()
    }

    /// Sends it, and returns the message as `d` gets it back.
    async fn say(d: &mut Device, msg: ClientMsg) -> TextMessage {
        let got = ask(d, msg).await;
        let said = got.iter().find_map(|m| match m {
            ServerMsg::Text(m) | ServerMsg::MessageEdited(m) => Some(m.clone()),
            _ => None,
        });
        said.unwrap_or_else(|| panic!("{got:?}"))
    }

    /// Every text of a message, a reply's preview or a scheduled message in `msgs`.
    fn bodies(msgs: Vec<ServerMsg>) -> Vec<String> {
        msgs.into_iter().flat_map(|mut m| texts(&mut m).into_iter().map(|t| t.clone()).collect::<Vec<_>>()).collect()
    }

    async fn stored(s: &Server, channel: ChannelId, id: MessageId) -> String {
        s.ctx.db.message(channel, id).await.unwrap().unwrap().body
    }

    #[tokio::test]
    async fn names_the_writer_can_see_go_in_by_id() {
        let s = server().await;
        let general = general(&s);
        let raids = channel(&s, "Raid Night", ChannelKind::Text).await;
        let party = channel(&s, "Party", ChannelKind::Voice).await;
        let staff = channel(&s, "staff", ChannelKind::Text).await;
        hide(&s, staff, true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;

        let body = "#raid night, #Party, #staff, #nope, #1, `#general` and #general";
        let sent = say(&mut ash, text(general, body)).await;
        let linked = |staff: &str| format!("#!{raids}, #!{party}, {staff}, #nope, #1, `#general` and #!{general}");
        // A channel that's hidden from the writer is like one nobody has, and an id tells nothing.
        assert_eq!(sent.body, linked("#staff"));
        assert_eq!(say(&mut ash, text(general, &format!("#!{staff} #!999"))).await.body, format!("#!{staff} #!999"));
        assert_eq!(say(&mut admin, text(general, body)).await.body, linked(&format!("#!{staff}")));
    }

    #[tokio::test]
    async fn older_clients_get_the_names_they_can_see() {
        let s = server().await;
        let general = general(&s);
        let raids = channel(&s, "raids", ChannelKind::Text).await;
        let party = channel(&s, "Party", ChannelKind::Voice).await;
        let staff = channel(&s, "staff", ChannelKind::Text).await;
        hide(&s, staff, true).await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut old = Device::connect(&s.ctx, "old", false).await.speaking(SINCE - 1);
        let mut old_admin = Device::connect(&s.ctx, "old-admin", true).await.speaking(SINCE - 1);
        let mut now = Device::connect(&s.ctx, "now", false).await;
        for d in [&mut old, &mut old_admin, &mut now] {
            d.received();
        }

        let body = format!("#!{raids} #!{party} #!{staff} #!999 `#!{raids}`");
        let sent = say(&mut admin, text(general, &body)).await;
        let code = format!("`#!{raids}`");
        let shown = format!("#raids #Party unknown channel unknown channel {code}");
        assert_eq!(bodies(old.received()), std::slice::from_ref(&shown));
        assert_eq!(bodies(old_admin.received()), [format!("#raids #Party #staff unknown channel {code}")]);
        // One that knows links decides for itself what to show.
        assert_eq!(bodies(now.received()), std::slice::from_ref(&body));

        // Everything else a message comes in: a reply's preview, pins, history, search, mentions.
        let mut reply = text(general, "@old look");
        let ClientMsg::SendText { reply_to, pings, .. } = &mut reply else { unreachable!() };
        (*reply_to, *pings) = (Some(sent.id), vec!["old".into()]);
        say(&mut admin, reply).await;
        assert_eq!(bodies(old.received()), ["@old look".to_owned(), shown.clone()]);
        admin.send(ClientMsg::SetPinned { channel: general, message: sent.id, pinned: true }).await;
        assert_eq!(bodies(old.received()), std::slice::from_ref(&shown));
        let query = SearchQuery { text: "look".into(), ..Default::default() };
        for ask_for in [
            ClientMsg::FetchHistory { channel: general },
            ClientMsg::FetchHistoryBefore { channel: general, before: MessageId::MAX },
            ClientMsg::FetchHistoryAround { channel: general, message: sent.id },
            ClientMsg::FetchPins { channel: general },
            ClientMsg::SearchMessages { id: 1, query, before: None },
            ClientMsg::FetchMentions { id: 1, before: None, unread_only: false },
        ] {
            let what = format!("{ask_for:?}");
            let got = bodies(ask(&mut old, ask_for).await);
            assert!(got.contains(&shown) && !got.concat().replace(&code, "").contains("#!"), "{what}: {got:?}");
        }

        // The names are the ones of now: renamed, shown, hidden or deleted since.
        s.ctx.db.update_channel(raids, "dungeons", VoiceSettings::default(), "", 0).await.unwrap();
        hide(&s, staff, false).await;
        hide(&s, party, true).await;
        let got = bodies(ask(&mut old, ClientMsg::FetchPins { channel: general }).await);
        assert_eq!(got, [format!("#dungeons unknown channel #staff unknown channel {code}")]);
        s.ctx.db.delete_channel(raids).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let got = bodies(ask(&mut old, ClientMsg::FetchPins { channel: general }).await);
        assert!(got[0].starts_with("unknown channel unknown channel #staff"), "{got:?}");
    }

    #[tokio::test]
    async fn a_new_channel_never_gets_a_deleted_ones_id() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let last = channel(&s, "old plans", ChannelKind::Text).await;
        admin.send(ClientMsg::Admin(AdminAction::DeleteChannel { channel: last })).await;
        assert!(s.ctx.channels().iter().all(|c| c.id != last));
        assert!(channel(&s, "new plans", ChannelKind::Text).await > last);
    }

    #[tokio::test]
    async fn edits_keep_what_older_clients_see_as_names() {
        let s = server().await;
        let general = general(&s);
        let raids = channel(&s, "raids", ChannelKind::Text).await;
        let staff = channel(&s, "staff", ChannelKind::Text).await;
        let mut now = Device::connect(&s.ctx, "ash", false).await;
        let mut old = Device::connect(&s.ctx, "ash", false).await.speaking(SINCE - 1);
        let sent = say(&mut now, text(general, "#raids and #staff")).await;
        assert_eq!(sent.body, format!("#!{raids} and #!{staff}"));
        hide(&s, staff, true).await;

        // Saved as it was, it isn't edited, whichever way the client shows it.
        assert_eq!(bodies(ask(&mut old, edit(&sent, "#raids and unknown channel")).await), Vec::<String>::new());
        assert_eq!(bodies(ask(&mut now, edit(&sent, &sent.body)).await), Vec::<String>::new());

        let got = say(&mut old, edit(&sent, "#raids and unknown channel, or #general")).await;
        assert_eq!(got.body, "#raids and unknown channel, or #general");
        assert_eq!(stored(&s, general, sent.id).await, format!("#!{raids} and #!{staff}, or #!{general}"));

        // Text from before a channel had that name isn't an edit either, until it's changed.
        let plain = say(&mut now, text(general, "#later")).await;
        assert_eq!(plain.body, "#later");
        let later = channel(&s, "later", ChannelKind::Text).await;
        assert_eq!(bodies(ask(&mut now, edit(&plain, "#later")).await), Vec::<String>::new());
        assert_eq!(say(&mut now, edit(&plain, "#later!")).await.body, format!("#!{later}!"));
    }

    /// Text too long for any message isn't looked through, and nor is an edit of someone else's.
    #[tokio::test]
    async fn an_older_clients_edit_is_checked_before_its_parsed() {
        let s = server().await;
        let general = general(&s);
        let raids = channel(&s, "raids", ChannelKind::Text).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await.speaking(SINCE - 1);
        let mut birch = Device::connect(&s.ctx, "birch", false).await.speaking(SINCE - 1);
        let sent = say(&mut ash, text(general, "#raids")).await;
        let was = stored(&s, general, sent.id).await;

        let seen = s.ctx.channels();
        let fits = "#raids ".repeat(MAX_TYPED / 7);
        assert!(retag(&fits, &was, &seen).starts_with(&format!("#!{raids} ")));
        let over = "#raids ".repeat(MAX_TYPED / 7 + 1);
        assert!(retag(&over, &was, &seen) == over);

        let error = |msgs: Vec<ServerMsg>| match &msgs[..] {
            [ServerMsg::Error { message }] => message.clone(),
            other => panic!("{other:?}"),
        };
        for body in ["mine now", "", &"` `` ".repeat(200_000)] {
            assert_eq!(error(ask(&mut birch, edit(&sent, body)).await), "you can only edit your own messages");
        }
        let too_long = ask(&mut ash, edit(&sent, &"` `` ".repeat(200_000))).await;
        assert_eq!(error(too_long), "message is empty or too long");
        assert_eq!(stored(&s, general, sent.id).await, was);
    }

    #[tokio::test]
    async fn a_channels_name_pings_nobody() {
        let s = server().await;
        let general = general(&s);
        let odd = channel(&s, "for @everyone and @ash", ChannelKind::Text).await;
        s.ctx.db.upsert_user("ash", &[0; 32], "ash", 8).await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let pinging = |body: &str| {
            let mut msg = text(general, body);
            if let ClientMsg::SendText { pings, .. } = &mut msg {
                *pings = vec!["ash".into()];
            }
            msg
        };
        let sent = say(&mut admin, pinging("read #for @everyone and @ash")).await;
        assert_eq!((sent.body, sent.pings, sent.mass), (format!("read #!{odd}"), Vec::new(), None));
        let sent = say(&mut admin, pinging("read #for @ash")).await;
        assert_eq!((sent.body.as_str(), sent.pings), ("read #for @ash", vec!["ash".to_owned()]));
    }

    #[tokio::test]
    async fn length_is_what_is_stored() {
        let s = server().await;
        let general = general(&s);
        let name = "x".repeat(fireside_proto::MAX_CHANNEL_NAME_CHARS);
        let long = channel(&s, &name, ChannelKind::Text).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut old = Device::connect(&s.ctx, "old", false).await.speaking(SINCE - 1);

        let body = format!("#{name} ").repeat(500);
        assert!(body.len() > MAX_TEXT_LEN);
        let sent = say(&mut ash, text(general, &body)).await;
        assert_eq!(sent.body, format!("#!{long} ").repeat(500).trim());
        // What an older client is given is never too long for it to send back.
        let got = bodies(old.received()).pop().unwrap();
        assert!(got.len() <= MAX_TEXT_LEN && got.starts_with(&format!("#{name} ")), "{}", got.len());

        let too_long = ask(&mut ash, text(general, &"x".repeat(MAX_TEXT_LEN + 1))).await;
        assert!(matches!(&too_long[..], [ServerMsg::Error { .. }]), "{too_long:?}");
    }

    #[tokio::test]
    async fn scheduled_messages_link_when_they_are_scheduled() {
        let s = server().await;
        let general = general(&s);
        let raids = channel(&s, "raids", ChannelKind::Text).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut old = Device::connect(&s.ctx, "ash", false).await.speaking(SINCE - 1);
        old.received();
        let msg = ClientMsg::ScheduleText {
            channel: general,
            body: "see #raids".into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            send_at: crate::db::now() + 3600,
        };
        assert_eq!(bodies(ask(&mut ash, msg).await), [format!("see #!{raids}")]);
        assert_eq!(bodies(old.received()), ["see #raids"]);

        // It follows the channel until it's posted, too.
        s.ctx.db.update_channel(raids, "dungeons", VoiceSettings::default(), "", 0).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        old.received();
        sqlx::query("UPDATE scheduled_messages SET send_at = 1").execute(&s.ctx.db.pool).await.unwrap();
        crate::scheduled::post_due(&s.ctx).await.unwrap();
        assert_eq!(bodies(old.received()), ["see #dungeons"]);
    }
}
