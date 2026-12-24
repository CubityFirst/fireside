//! The text chats of voice channels. They're ordinary channel messages, handled where every
//! channel's are, and only the channel's permissions count: `VIEW_CHANNELS` to read and
//! `SEND_MESSAGES` to write, whoever is in the call, muted or deafened.
//!
//! What's here keeps them away from apps from before [`VOICE_CHAT_SINCE`], which have no place to
//! show them and would count and announce messages nobody can open. IRC leaves them out by giving
//! voice channels no name (see [`crate::irc::names::channel_names`]).
//!
//! [`VOICE_CHAT_SINCE`]: fireside_proto::VOICE_CHAT_SINCE

use fireside_proto::{Channel, ChannelId, ChannelKind, ServerMsg};

/// `msg` without anything about a voice channel's chat, or `None` if that's all it was. Answers to
/// a question arrive all the same, with those messages left out.
pub fn for_older_client(mut msg: ServerMsg, channels: &[Channel]) -> Option<ServerMsg> {
    let voice = |id: ChannelId| channels.iter().any(|c| c.id == id && c.kind == ChannelKind::Voice);
    // No `_`, so a new message has to be sorted into one of these.
    match &mut msg {
        ServerMsg::Text(m) | ServerMsg::MessageEdited(m) | ServerMsg::PinChanged(m) => {
            if voice(m.channel) {
                return None;
            }
        }
        ServerMsg::MessageDeleted { channel, .. }
        | ServerMsg::Reacted { channel, .. }
        | ServerMsg::Typing { channel, .. } => {
            if voice(*channel) {
                return None;
            }
        }
        ServerMsg::History { channel, messages }
        | ServerMsg::HistoryBefore { channel, messages, .. }
        | ServerMsg::HistoryAround { channel, messages, .. }
        | ServerMsg::Pins { channel, messages } => {
            if voice(*channel) {
                messages.clear();
            }
        }
        ServerMsg::SearchResults { messages, .. } | ServerMsg::Mentions { messages, .. } => {
            messages.retain(|m| !voice(m.channel));
        }
        ServerMsg::ReadState(reads) => reads.retain(|r| !voice(r.channel)),
        // Those whose channel is gone stay, even if it was a voice channel: they're the person's own
        // words with why they weren't posted, and would be lost otherwise.
        ServerMsg::ScheduledTexts(texts) => texts.retain(|t| !voice(t.channel)),
        // Nothing from a chat, or the answer to something this app itself did there.
        ServerMsg::Welcome { .. }
        | ServerMsg::Rejected(_)
        | ServerMsg::Challenge { .. }
        | ServerMsg::Kicked { .. }
        | ServerMsg::Error { .. }
        | ServerMsg::TextTooSoon { .. }
        | ServerMsg::SearchFailed { .. }
        | ServerMsg::UploadProgress { .. }
        | ServerMsg::UploadRefused { .. }
        | ServerMsg::AttachmentChunk { .. }
        | ServerMsg::AttachmentUnavailable { .. }
        | ServerMsg::UserJoined(_)
        | ServerMsg::UserLeft { .. }
        | ServerMsg::UserUpdated(_)
        | ServerMsg::KnownUser(_)
        | ServerMsg::UserUnknown { .. }
        | ServerMsg::Members(_)
        | ServerMsg::MemberUpdated(_)
        | ServerMsg::MembersRemoved { .. }
        | ServerMsg::PruneResult { .. }
        // Who is banned and why. Only people who may ban are sent these (see `crate::bans`), and
        // only by version 46 (see `for_version`).
        | ServerMsg::Bans { .. }
        | ServerMsg::BanAdded(_)
        | ServerMsg::BanLifted { .. }
        | ServerMsg::RolesUpdated(_)
        | ServerMsg::RoleUpdateDone { .. }
        | ServerMsg::ServerUpdated(_)
        | ServerMsg::ServerOwner { .. }
        | ServerMsg::ServerUpdate(_)
        | ServerMsg::ChannelsUpdated(_)
        | ServerMsg::CategoriesUpdated(_)
        | ServerMsg::NeedImage { .. }
        | ServerMsg::Image { .. }
        | ServerMsg::ImageUnavailable { .. }
        | ServerMsg::GifSearch(_)
        | ServerMsg::SoundPlayed { .. }
        | ServerMsg::SoundClip { .. }
        | ServerMsg::VideoStreams(_)
        | ServerMsg::VideoAccepted { .. }
        | ServerMsg::VideoStopped { .. }
        | ServerMsg::VideoLimits(_)
        | ServerMsg::KeyframeRequested { .. }
        | ServerMsg::VoiceMovedElsewhere { .. }
        | ServerMsg::DirectMessages(_)
        | ServerMsg::DmStored { .. }
        | ServerMsg::DmRejected { .. }
        // Webhooks and apps are only for text channels.
        | ServerMsg::Available(_)
        | ServerMsg::Integrations(_)
        | ServerMsg::IntegrationDone { .. }
        | ServerMsg::CommandDone { .. }
        | ServerMsg::SignIn(_)
        | ServerMsg::SignInStarted { .. }
        | ServerMsg::SignInFailed { .. }
        | ServerMsg::IdentityFound { .. }
        | ServerMsg::BackupRefused { .. }
        | ServerMsg::SignedOut { .. } => {}
    }
    Some(msg)
}

#[cfg(test)]
mod tests {
    use fireside_proto::attachment::{AttachmentId, UploadTarget};
    use fireside_proto::scheduled::ScheduleFailure;
    use fireside_proto::{
        AdminAction, ClientMsg, EVERYONE_ROLE, Permissions as P, RoleId, SearchQuery, TextMessage, VOICE_CHAT_SINCE,
        VoiceSettings,
    };

    use super::*;
    use crate::Ctx;
    use crate::conn::tests::{Device, server};

    const VOICE: P = P::CONNECT_VOICE.union(P::SPEAK);

    fn named(ctx: &Ctx, name: &str) -> ChannelId {
        ctx.channels().iter().find(|c| c.name == name).unwrap().id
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

    fn edit(channel: ChannelId, message: i64, body: &str) -> ClientMsg {
        ClientMsg::EditMessage { channel, message, body: body.into(), pings: Vec::new(), role_pings: Vec::new() }
    }

    fn overwrite(channel: ChannelId, role: RoleId, allow: P, deny: P) -> ClientMsg {
        let change = fireside_proto::CHANNEL_PERMISSIONS;
        ClientMsg::Admin(AdminAction::SetChannelOverwrite { channel, role, change, allow, deny })
    }

    fn slow_mode(channel: ChannelId, slow_mode_secs: u32) -> ClientMsg {
        ClientMsg::Admin(AdminAction::UpdateChannel {
            channel,
            name: "Lounge".into(),
            voice: VoiceSettings::default(),
            topic: String::new(),
            slow_mode_secs,
        })
    }

    async fn ask(d: &mut Device, msg: ClientMsg) -> Vec<ServerMsg> {
        d.received();
        d.send(msg).await;
        d.received()
    }

    fn errors(msgs: &[ServerMsg]) -> Vec<&str> {
        let errors = msgs.iter().filter_map(|m| match m {
            ServerMsg::Error { message } => Some(message.as_str()),
            _ => None,
        });
        errors.collect()
    }

    /// The new messages among `msgs`.
    fn posted(msgs: &[ServerMsg]) -> Vec<&TextMessage> {
        let posts = msgs.iter().filter_map(|m| match m {
            ServerMsg::Text(t) => Some(t),
            _ => None,
        });
        posts.collect()
    }

    fn bodies(messages: &[TextMessage]) -> Vec<&str> {
        messages.iter().map(|m| m.body.as_str()).collect()
    }

    async fn history(d: &mut Device, channel: ChannelId) -> Option<Vec<TextMessage>> {
        ask(d, ClientMsg::FetchHistory { channel }).await.into_iter().find_map(|m| match m {
            ServerMsg::History { messages, .. } => Some(messages),
            _ => None,
        })
    }

    /// `(channel, unread, mentions)` for every channel with messages the server lists.
    async fn reads(d: &mut Device) -> Vec<(ChannelId, u32, u32)> {
        let got = ask(d, ClientMsg::FetchReadState).await;
        let reads = got.iter().find_map(|m| match m {
            ServerMsg::ReadState(reads) => Some(reads),
            _ => None,
        });
        reads.unwrap().iter().filter(|r| r.latest > 0).map(|r| (r.channel, r.unread, r.mentions)).collect()
    }

    async fn search(d: &mut Device, channel: Option<ChannelId>) -> Vec<String> {
        let query = SearchQuery { text: "campfire".into(), channel, ..Default::default() };
        let got = ask(d, ClientMsg::SearchMessages { id: 1, query, before: None }).await;
        let found = got.into_iter().find_map(|m| match m {
            ServerMsg::SearchResults { messages, .. } => Some(messages),
            _ => None,
        });
        found.unwrap().into_iter().map(|m| m.body).collect()
    }

    async fn mentions(d: &mut Device) -> Vec<String> {
        let got = ask(d, ClientMsg::FetchMentions { id: 1, before: None, unread_only: false }).await;
        let found = got.into_iter().find_map(|m| match m {
            ServerMsg::Mentions { messages, .. } => Some(messages),
            _ => None,
        });
        found.unwrap().into_iter().map(|m| m.body).collect()
    }

    #[tokio::test]
    async fn the_channels_permissions_decide_and_the_call_doesnt() {
        let s = server().await;
        let lounge = named(&s.ctx, "Lounge");
        let regulars = s.ctx.db.create_role("Regulars", None, P::NONE, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut brock = Device::with_roles(&s.ctx, "brock", &[regulars]).await;

        // Nobody's in the call, and nothing had to be set up.
        assert_eq!(history(&mut ash, lounge).await, Some(Vec::new()));
        ash.send(text(lounge, "anyone up for a call?")).await;
        assert_eq!(posted(&brock.received()).len(), 1);

        // In the call, muted and deafened by themselves and by the server.
        ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
        ash.send(ClientMsg::SetVoiceState { self_mute: true, self_deaf: true }).await;
        let muted = AdminAction::SetUserVoice { session: ash.session(), server_mute: true, server_deaf: true };
        admin.send(ClientMsg::Admin(muted)).await;
        assert!(s.ctx.hub.user(ash.session()).unwrap().voice.server_mute);
        assert_eq!(errors(&ask(&mut ash, text(lounge, "can't talk, typing")).await), [""; 0]);
        assert_eq!(
            bodies(&history(&mut brock, lounge).await.unwrap()),
            ["anyone up for a call?", "can't talk, typing"]
        );

        // Not allowed to join or speak: the chat is still theirs.
        admin.send(overwrite(lounge, EVERYONE_ROLE, P::NONE, VOICE)).await;
        assert_eq!(s.ctx.hub.user(ash.session()).unwrap().voice_channel, None, "out of the call");
        assert_eq!(errors(&ask(&mut ash, ClientMsg::JoinVoice { channel: lounge }).await).len(), 1);
        assert_eq!(posted(&ask(&mut ash, text(lounge, "from outside")).await).len(), 1);

        // Read-only for everyone but Regulars, in the call or not.
        admin.send(overwrite(lounge, EVERYONE_ROLE, P::NONE, P::SEND_MESSAGES)).await;
        admin.send(overwrite(lounge, regulars, P::SEND_MESSAGES, P::NONE)).await;
        ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
        let got = ask(&mut ash, text(lounge, "let me in")).await;
        assert_eq!((errors(&got).len(), posted(&got).len()), (1, 0), "{got:?}");
        let soon = crate::db::now() + 600;
        let later = ClientMsg::ScheduleText {
            channel: lounge,
            body: "later".into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            send_at: soon,
        };
        assert_eq!(errors(&ask(&mut ash, later).await).len(), 1);
        brock.received();
        ash.send(ClientMsg::Typing { channel: lounge }).await;
        assert!(!brock.received().iter().any(|m| matches!(m, ServerMsg::Typing { .. })));
        let file = ClientMsg::StartUpload {
            id: AttachmentId([1; 16]),
            target: UploadTarget::Channel(lounge),
            name: "a.txt".into(),
            media_type: String::new(),
            size: 1,
        };
        let got = ask(&mut ash, file).await;
        assert!(matches!(&got[..], [ServerMsg::UploadRefused { .. }]), "{got:?}");
        assert_eq!(history(&mut ash, lounge).await.unwrap().len(), 3, "and still readable");
        let id = history(&mut ash, lounge).await.unwrap()[0].id;
        let react = |add| ClientMsg::React { channel: lounge, message: id, emoji: "👍".into(), add };
        assert_eq!(errors(&ask(&mut ash, react(true)).await), [""; 0], "Add new reactions is its own permission");
        ash.send(react(false)).await;
        // Without that one, as in a text channel: only those the message has.
        admin.send(overwrite(lounge, EVERYONE_ROLE, P::NONE, P::SEND_MESSAGES | P::ADD_REACTIONS)).await;
        assert_eq!(errors(&ask(&mut ash, react(true)).await).len(), 1);
        admin.send(react(true)).await;
        assert_eq!(errors(&ask(&mut ash, react(true)).await), [""; 0], "joined");
        assert_eq!(history(&mut ash, lounge).await.unwrap()[0].reactions[0].count, 2);
        assert_eq!(posted(&ask(&mut brock, text(lounge, "regulars only")).await).len(), 1);

        // Hidden: as good as missing on every path, and nothing said there arrives.
        admin.send(overwrite(lounge, EVERYONE_ROLE, P::NONE, P::VIEW_CHANNELS)).await;
        assert_eq!(s.ctx.hub.user(ash.session()).unwrap().voice_channel, None, "out of the call again");
        ash.received();
        admin.send(text(lounge, "between us")).await;
        assert_eq!(ash.received(), []);
        assert_eq!(history(&mut ash, lounge).await, None);
        let hidden = [
            text(lounge, "hello?"),
            react(true),
            edit(lounge, id, "mine"),
            ClientMsg::DeleteMessage { channel: lounge, message: id },
            ClientMsg::FetchPins { channel: lounge },
            ClientMsg::FetchHistoryAround { channel: lounge, message: id },
        ];
        let missing = |msg: &ClientMsg| {
            let mut msg = msg.clone();
            match &mut msg {
                ClientMsg::SendText { channel, .. }
                | ClientMsg::React { channel, .. }
                | ClientMsg::EditMessage { channel, .. }
                | ClientMsg::DeleteMessage { channel, .. }
                | ClientMsg::FetchPins { channel }
                | ClientMsg::FetchHistoryAround { channel, .. } => *channel = 9999,
                other => panic!("{other:?}"),
            }
            msg
        };
        for msg in hidden {
            let same = ask(&mut ash, missing(&msg)).await;
            let got = ask(&mut ash, msg.clone()).await;
            assert!(!got.iter().any(|m| matches!(m, ServerMsg::Text(_) | ServerMsg::Pins { .. })), "{msg:?}: {got:?}");
            assert_eq!(errors(&got), errors(&same), "{msg:?} says no more than for a channel that isn't there");
        }
        assert_eq!(s.ctx.db.message(lounge, id).await.unwrap().unwrap().body, "anyone up for a call?");
    }

    #[tokio::test]
    async fn everything_a_message_can_do_outlasts_a_restart() {
        let mut s = server().await;
        let lounge = named(&s.ctx, "Lounge");
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        ash.send(text(lounge, "tonight?")).await;
        ash.send(text(lounge, "oops")).await;
        let ids: Vec<i64> = history(&mut ash, lounge).await.unwrap().iter().map(|m| m.id).collect();
        ash.send(edit(lounge, ids[0], "campfire tonight?")).await;
        ash.send(ClientMsg::DeleteMessage { channel: lounge, message: ids[1] }).await;
        admin.send(ClientMsg::React { channel: lounge, message: ids[0], emoji: "🔥".into(), add: true }).await;
        admin.send(ClientMsg::SetPinned { channel: lounge, message: ids[0], pinned: true }).await;
        let ClientMsg::SendText { channel, body, role_pings, attachments, .. } = text(lounge, "yes!") else { return };
        let reply_to = Some(ids[0]);
        admin
            .send(ClientMsg::SendText { channel, body, pings: vec!["ash".into()], role_pings, reply_to, attachments })
            .await;

        s.restart().await;
        assert_eq!(named(&s.ctx, "Lounge"), lounge);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let kept = history(&mut ash, lounge).await.unwrap();
        assert_eq!(bodies(&kept), ["campfire tonight?", "yes!"]);
        assert!(kept[0].edited_at.is_some() && kept[0].pinned.is_some());
        assert_eq!(kept[0].reactions.len(), 1);
        assert_eq!(kept[1].reply.as_ref().unwrap().to, ids[0]);
        assert_eq!(reads(&mut ash).await, [(lounge, 1, 1)]);
        assert_eq!(
            (mentions(&mut ash).await, search(&mut ash, None).await),
            (vec!["yes!".into()], vec!["campfire tonight?".into()])
        );
    }

    #[tokio::test]
    async fn counts_mentions_search_and_links_follow_access() {
        let s = server().await;
        let (general, lounge) = (named(&s.ctx, "general"), named(&s.ctx, "Lounge"));
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        // A chat nobody has written in has nothing to count.
        assert_eq!(reads(&mut ash).await, []);
        admin.send(text(lounge, "@everyone campfire in five")).await;
        admin.send(text(lounge, "bring marshmallows")).await;
        admin.send(text(general, "campfire is over there")).await;
        let mut got = reads(&mut ash).await;
        got.sort_unstable();
        let mut want = [(general, 1, 0), (lounge, 2, 1)];
        want.sort_unstable();
        assert_eq!(got, want);
        // Someone who joins the server after that starts from now, in voice channels too.
        let mut late = Device::connect(&s.ctx, "late", false).await;
        assert!(reads(&mut late).await.iter().all(|r| (r.1, r.2) == (0, 0)));

        assert_eq!(mentions(&mut ash).await, ["@everyone campfire in five"]);
        assert_eq!(search(&mut ash, None).await.len(), 2);
        assert_eq!(search(&mut ash, Some(lounge)).await, ["@everyone campfire in five"]);
        let first = history(&mut ash, lounge).await.unwrap()[0].id;
        let link = ClientMsg::FetchHistoryAround { channel: lounge, message: first };
        let got = ask(&mut ash, link.clone()).await;
        assert!(matches!(&got[..], [ServerMsg::HistoryAround { messages, .. }] if messages.len() == 2), "{got:?}");
        // Read up to the first, and the other device hears.
        let mut phone = Device::connect(&s.ctx, "ash", false).await;
        ash.send(ClientMsg::MarkRead { channels: vec![(lounge, first)] }).await;
        assert!(phone.received().iter().any(|m| matches!(m, ServerMsg::ReadState(r) if r[0].channel == lounge)));
        assert!(reads(&mut ash).await.contains(&(lounge, 1, 0)));

        admin.send(overwrite(lounge, EVERYONE_ROLE, P::NONE, P::VIEW_CHANNELS)).await;
        assert_eq!(reads(&mut ash).await, [(general, 1, 0)]);
        assert_eq!(mentions(&mut ash).await, [""; 0]);
        assert_eq!(search(&mut ash, None).await, ["campfire is over there"]);
        assert_eq!(search(&mut ash, Some(lounge)).await, [""; 0]);
        let got = ask(&mut ash, link).await;
        assert!(!got.iter().any(|m| matches!(m, ServerMsg::HistoryAround { messages, .. } if !messages.is_empty())));
    }

    #[tokio::test]
    async fn moving_between_calls_leaves_every_chat_open() {
        let s = server().await;
        let (lounge, gaming) = (named(&s.ctx, "Lounge"), named(&s.ctx, "Gaming"));
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut brock = Device::connect(&s.ctx, "brock", false).await;
        ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
        ash.send(text(lounge, "here")).await;
        ash.send(ClientMsg::JoinVoice { channel: gaming }).await;
        ash.send(text(gaming, "now here")).await;
        // What's said in the call they left still reaches them, and they can answer.
        brock.send(text(lounge, "where did you go?")).await;
        assert_eq!(posted(&ash.received()).last().unwrap().body, "where did you go?");
        ash.send(text(lounge, "Gaming")).await;
        ash.send(ClientMsg::LeaveVoice).await;
        ash.send(text(gaming, "bye")).await;
        assert_eq!(bodies(&history(&mut brock, lounge).await.unwrap()), ["here", "where did you go?", "Gaming"]);
        assert_eq!(bodies(&history(&mut brock, gaming).await.unwrap()), ["now here", "bye"]);
    }

    #[tokio::test]
    async fn deleting_the_channel_takes_its_chat() {
        let s = server().await;
        let (general, lounge) = (named(&s.ctx, "general"), named(&s.ctx, "Lounge"));
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
        admin.send(text(lounge, "@everyone campfire")).await;
        let soon = crate::db::now() + 600;
        ash.send(ClientMsg::ScheduleText {
            channel: lounge,
            body: "later".into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            send_at: soon,
        })
        .await;

        admin.send(ClientMsg::Admin(AdminAction::DeleteChannel { channel: lounge })).await;
        assert_eq!(s.ctx.hub.user(ash.session()).unwrap().voice_channel, None);
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages").fetch_one(&s.ctx.db.pool).await.unwrap();
        assert_eq!(left, 0);
        assert_eq!((reads(&mut ash).await, mentions(&mut ash).await), (vec![], vec![]));
        assert_eq!(search(&mut ash, None).await, [""; 0]);
        assert_eq!(errors(&ask(&mut ash, text(lounge, "hello?")).await), ["no such channel"]);
        // The scheduled message says why it can't go.
        sqlx::query("UPDATE scheduled_messages SET send_at = 1").execute(&s.ctx.db.pool).await.unwrap();
        crate::scheduled::post_due(&s.ctx).await.unwrap();
        let waiting = s.ctx.db.scheduled_for("ash").await.unwrap();
        assert_eq!(waiting[0].failed, Some(ScheduleFailure::ChannelGone));

        // A voice channel's chat isn't the text channel a server needs.
        let got = ask(&mut admin, ClientMsg::Admin(AdminAction::DeleteChannel { channel: general })).await;
        assert_eq!(errors(&got), ["a server needs at least one text channel"]);
    }

    #[tokio::test]
    async fn slow_mode_and_scheduled_messages_work_there() {
        let mut s = server().await;
        let lounge = named(&s.ctx, "Lounge");
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        admin.send(slow_mode(lounge, 30)).await;
        s.restart().await;
        assert_eq!(s.ctx.channels().iter().find(|c| c.id == lounge).unwrap().slow_mode_secs, 30, "stored");
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(posted(&ask(&mut ash, text(lounge, "one")).await).len(), 1);
        let got = ask(&mut ash, text(lounge, "two")).await;
        assert!(matches!(&got[..], [ServerMsg::TextTooSoon { channel, .. }] if *channel == lounge), "{got:?}");
        admin.send(overwrite(lounge, EVERYONE_ROLE, P::BYPASS_SLOW_MODE, P::NONE)).await;
        assert_eq!(posted(&ask(&mut ash, text(lounge, "two")).await).len(), 1);

        let soon = crate::db::now() + 600;
        let (pings, role_pings) = (Vec::new(), Vec::new());
        ash.send(ClientMsg::ScheduleText { channel: lounge, body: "three".into(), pings, role_pings, send_at: soon })
            .await;
        sqlx::query("UPDATE scheduled_messages SET send_at = 1").execute(&s.ctx.db.pool).await.unwrap();
        crate::scheduled::post_due(&s.ctx).await.unwrap();
        assert_eq!(bodies(&history(&mut ash, lounge).await.unwrap()), ["one", "two", "three"]);
    }

    #[tokio::test]
    async fn older_apps_hear_nothing_of_it() {
        let s = server().await;
        let (general, lounge) = (named(&s.ctx, "general"), named(&s.ctx, "Lounge"));
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut new = Device::connect(&s.ctx, "brock", false).await;
        let mut old = Device::connect(&s.ctx, "ash", false).await.speaking(VOICE_CHAT_SINCE - 1);
        for channel in [lounge, general] {
            new.received();
            old.received();
            tokio::time::sleep(crate::conn::TYPING_MIN_GAP).await;
            admin.send(ClientMsg::Typing { channel }).await;
            admin.send(text(channel, "@everyone campfire")).await;
            let id = history(&mut admin, channel).await.unwrap()[0].id;
            admin.send(edit(channel, id, "@everyone campfire!")).await;
            admin.send(ClientMsg::React { channel, message: id, emoji: "🔥".into(), add: true }).await;
            admin.send(ClientMsg::SetPinned { channel, message: id, pinned: true }).await;
            admin.send(text(channel, "oops")).await;
            let oops = history(&mut admin, channel).await.unwrap()[1].id;
            admin.send(ClientMsg::DeleteMessage { channel, message: oops }).await;
            let all = new.received();
            assert_eq!(all.len(), 7, "{all:?}");
            assert_eq!(old.received(), if channel == general { all } else { Vec::new() });
        }
        // What it asks for is answered, without them.
        let query = SearchQuery { text: "campfire".into(), ..Default::default() };
        let asked = [
            ClientMsg::SearchMessages { id: 1, query, before: None },
            ClientMsg::FetchMentions { id: 1, before: None, unread_only: false },
            ClientMsg::FetchReadState,
        ];
        let channels = |msgs: &[ServerMsg]| -> Vec<ChannelId> {
            match &msgs[0] {
                ServerMsg::SearchResults { messages, .. } | ServerMsg::Mentions { messages, .. } => {
                    messages.iter().map(|m| m.channel).collect()
                }
                ServerMsg::ReadState(reads) => reads.iter().filter(|r| r.latest > 0).map(|r| r.channel).collect(),
                other => panic!("{other:?}"),
            }
        };
        for msg in asked {
            let full = ask(&mut new, msg.clone()).await;
            assert!(channels(&full).contains(&lounge), "{msg:?}: {full:?}");
            assert_eq!(channels(&ask(&mut old, msg.clone()).await), [general], "{msg:?}");
        }
    }

    /// The official ones never ask for a voice channel's messages. One that does is answered with
    /// none, and may still write there.
    #[tokio::test]
    async fn an_older_app_that_asks_for_a_chats_messages_gets_none() {
        let s = server().await;
        let (general, lounge) = (named(&s.ctx, "general"), named(&s.ctx, "Lounge"));
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut old = Device::connect(&s.ctx, "ash", false).await.speaking(VOICE_CHAT_SINCE - 1);
        for (channel, expected) in [(general, 1), (lounge, 0)] {
            admin.send(text(channel, "campfire")).await;
            let message = history(&mut admin, channel).await.unwrap()[0].id;
            admin.send(ClientMsg::SetPinned { channel, message, pinned: true }).await;
            let asked = [
                ClientMsg::FetchHistory { channel },
                ClientMsg::FetchHistoryBefore { channel, before: message + 1 },
                ClientMsg::FetchHistoryAround { channel, message },
                ClientMsg::FetchPins { channel },
            ];
            for msg in asked {
                for (d, expected) in [(&mut admin, 1), (&mut old, expected)] {
                    let got = ask(d, msg.clone()).await;
                    let messages = match &got[..] {
                        [
                            ServerMsg::History { messages, .. }
                            | ServerMsg::HistoryBefore { messages, .. }
                            | ServerMsg::HistoryAround { messages, .. }
                            | ServerMsg::Pins { messages, .. },
                        ] => messages,
                        other => panic!("{msg:?}: {other:?}"),
                    };
                    assert_eq!(messages.len(), expected, "{msg:?}");
                }
            }
        }
        assert_eq!(errors(&ask(&mut old, text(lounge, "from an old app")).await), [""; 0]);
        assert_eq!(bodies(&history(&mut admin, lounge).await.unwrap()), ["campfire", "from an old app"]);
    }

    /// A message for a voice channel that was deleted before it was due: an older app shows it to
    /// its author, who'd lose it otherwise.
    #[tokio::test]
    async fn an_older_app_gets_back_a_scheduled_message_whose_channel_is_gone() {
        let s = server().await;
        let lounge = named(&s.ctx, "Lounge");
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut old = Device::connect(&s.ctx, "ash", false).await.speaking(VOICE_CHAT_SINCE - 1);
        let (pings, role_pings, send_at) = (Vec::new(), Vec::new(), crate::db::now() + 600);
        let later = ClientMsg::ScheduleText { channel: lounge, body: "later".into(), pings, role_pings, send_at };
        let scheduled = |msgs: &[ServerMsg]| {
            msgs.iter().rev().find_map(|m| match m {
                ServerMsg::ScheduledTexts(texts) => Some(texts.clone()),
                _ => None,
            })
        };
        assert_eq!(scheduled(&ask(&mut old, later).await), Some(Vec::new()), "not while the channel is there");
        admin.send(ClientMsg::Admin(AdminAction::DeleteChannel { channel: lounge })).await;
        sqlx::query("UPDATE scheduled_messages SET send_at = 1").execute(&s.ctx.db.pool).await.unwrap();
        crate::scheduled::post_due(&s.ctx).await.unwrap();
        let back = scheduled(&old.received()).expect("told");
        assert_eq!((back[0].body.as_str(), back[0].failed), ("later", Some(ScheduleFailure::ChannelGone)));
    }

    /// Slow mode of a voice channel, as an app without that setting last knew it, comes along with
    /// every edit it makes.
    #[tokio::test]
    async fn an_older_app_leaves_a_voice_channels_slow_mode_alone() {
        let s = server().await;
        let (general, lounge) = (named(&s.ctx, "general"), named(&s.ctx, "Lounge"));
        let topics = s.ctx.db.create_role("Topics", None, P::SET_TOPICS, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut old = Device::connect(&s.ctx, "ash", true).await.speaking(VOICE_CHAT_SINCE - 1);
        let mut helper = Device::with_roles(&s.ctx, "brock", &[topics]).await.speaking(VOICE_CHAT_SINCE - 1);
        let update = |channel, name: &str, topic: &str, slow_mode_secs| {
            let (name, topic, voice) = (name.to_owned(), topic.to_owned(), VoiceSettings::default());
            ClientMsg::Admin(AdminAction::UpdateChannel { channel, name, voice, topic, slow_mode_secs })
        };
        let stored = |id| {
            let channels = s.ctx.channels();
            let c = channels.iter().find(|c| c.id == id).unwrap();
            (c.name.clone(), c.topic.clone(), c.slow_mode_secs)
        };
        admin.send(slow_mode(lounge, 30)).await;
        assert_eq!(errors(&ask(&mut old, update(lounge, "Den", "", 0)).await), [""; 0]);
        assert_eq!(stored(lounge), ("Den".into(), String::new(), 30));
        // Nor does it need the permission to edit channels for what it doesn't mean to change.
        assert_eq!(errors(&ask(&mut helper, update(lounge, "Den", "quiet, please", 0)).await), [""; 0]);
        assert_eq!(stored(lounge), ("Den".into(), "quiet, please".into(), 30));
        // It has the setting for text channels.
        old.send(update(general, "general", "", 10)).await;
        assert_eq!(stored(general).2, 10);
        admin.send(update(lounge, "Den", "", 0)).await;
        assert_eq!(stored(lounge).2, 0, "one that has it turns it off");
    }
}
