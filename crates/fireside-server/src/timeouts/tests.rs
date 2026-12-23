//! Each rule of a timeout, and what the audit log has of it. Time is made up where it matters:
//! [`Ctx::sync_timeouts`] is told what time it is.

use std::sync::atomic::{AtomicU64, Ordering};

use fireside_proto::attachment::{AttachmentId, CHUNK, UploadTarget};
use fireside_proto::audit::AuditFilter;
use fireside_proto::automod::HeldMessage;
use fireside_proto::integration::IntegrationAction;
use fireside_proto::scheduled::ScheduleFailure;
use fireside_proto::stream_sound::SoundPacket;
use fireside_proto::video::{ShareRequest, ShareSource, VideoStream};
use fireside_proto::{AdminAction, ChannelId, ChannelKind, Presence, RoleId, SealedDm, SearchQuery, UserProfile};

use super::*;
use crate::conn::tests::{Device, Server, errors, say, server, texts};
use crate::video::ShareError;

/// The Administrator role the first migration makes.
const ADMIN_ROLE: RoleId = 1;
const SHARE: ShareRequest =
    ShareRequest { source: ShareSource::Screen, width: 1280, height: 720, fps: 30, sound: true, av1: true };

async fn role(ctx: &Ctx, name: &str, permissions: Permissions) -> RoleId {
    let id = ctx.db.create_role(name, None, permissions, false, false).await.unwrap();
    ctx.reload_roles().await.unwrap();
    id
}

fn channel(ctx: &Ctx, kind: ChannelKind) -> ChannelId {
    ctx.channels().iter().find(|c| c.kind == kind).unwrap().id
}

fn time_out(uid: &str, secs: u32, reason: &str) -> ClientMsg {
    ClientMsg::Admin(AdminAction::TimeOut { uid: uid.into(), secs, reason: reason.into() })
}

fn lift(uid: &str) -> ClientMsg {
    ClientMsg::Admin(AdminAction::LiftTimeout { uid: uid.into() })
}

fn ban(uid: &str) -> ClientMsg {
    ClientMsg::Admin(AdminAction::BanMember { uid: uid.into(), reason: "spam".into() })
}

fn unban(uid: &str) -> ClientMsg {
    ClientMsg::Admin(AdminAction::Unban { uid: uid.into() })
}

/// What `msg` got `device` back as errors.
async fn refused(device: &mut Device, msg: ClientMsg) -> Vec<String> {
    device.received();
    device.send(msg).await;
    errors(&device.received())
}

/// Does `msg`, which has to work.
async fn done(device: &mut Device, msg: ClientMsg) {
    assert_eq!(refused(device, msg).await, [""; 0]);
}

/// What `device` was told of its own timeout, in order: the seconds left and why.
fn own(device: &mut Device) -> Vec<Option<(u32, String)>> {
    let own = |m| if let ServerMsg::TimedOut(t) = m { Some(t.map(|t| (t.left_secs, t.reason))) } else { None };
    device.received().into_iter().filter_map(own).collect()
}

/// An entry of the audit log: what, to whom, by whom, why, and how long, as "was > is" in seconds,
/// with what was left.
type Line = (AuditKind, String, String, String, String);

fn line(e: &AuditEntry) -> Line {
    let one = |c: &AuditChange| match c.field {
        AuditField::Timeout => format!("{} > {}", c.old, c.new),
        AuditField::TimeoutLeft => format!("{} left > {}", c.old, c.new),
        _ => panic!("{c:?}"),
    };
    let long = e.changes.iter().map(one).collect::<Vec<_>>().join(", ");
    (e.kind, e.target.name.clone(), e.by.name.clone(), e.reason.clone(), long)
}

/// Everything in the audit log, newest first.
async fn log(ctx: &Ctx) -> Vec<AuditEntry> {
    let (mut all, mut before) = (Vec::new(), None);
    loop {
        let (page, next) = ctx.db.audit_page(before, AuditFilter::All).await.unwrap();
        all.extend(page);
        before = next;
        if before.is_none() {
            return all;
        }
    }
}

async fn kinds(ctx: &Ctx) -> Vec<AuditKind> {
    log(ctx).await.iter().map(|e| e.kind).collect()
}

/// The entries `msgs` tell of, in order.
fn logged(msgs: &[ServerMsg]) -> Vec<AuditEntry> {
    msgs.iter().filter_map(|m| if let ServerMsg::AuditLogged(e) = m { Some(e.clone()) } else { None }).collect()
}

/// Someone who may time out and read the audit log, and someone without anything.
async fn mod_and_ash(s: &Server) -> (Device, Device) {
    let mods = role(&s.ctx, "Mods", Permissions::TIMEOUT_MEMBERS | Permissions::VIEW_AUDIT_LOG).await;
    let brock = Device::with_roles(&s.ctx, "brock", &[mods]).await;
    (brock, Device::connect(&s.ctx, "ash", false).await)
}

const HOUR: u32 = 3600;

#[tokio::test]
async fn it_takes_the_permission_and_the_rank_and_never_yourself_or_the_owner() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    let mods = s.ctx.roles().iter().find(|r| r.name == "Mods").unwrap().id;
    let kicker = role(&s.ctx, "Kickers", Permissions::KICK_MEMBERS | Permissions::BAN_MEMBERS).await;
    let mut kicker = Device::with_roles(&s.ctx, "kicker", &[kicker]).await;
    Device::with_roles(&s.ctx, "peer", &[mods]).await.disconnect();
    let _admin = Device::connect(&s.ctx, "admin", true).await;
    Device::connect(&s.ctx, "owner", false).await.disconnect();
    s.ctx.db.set_owner(Some("owner")).await.unwrap();

    for device in [&mut ash, &mut kicker] {
        let why = refused(device, time_out("brock", HOUR, "")).await;
        assert_eq!(why, ["You need the Time out members permission to do that."]);
    }
    assert_eq!(refused(&mut brock, time_out("brock", HOUR, "")).await, ["You can't time yourself out."]);
    for uid in ["peer", "admin"] {
        let why = format!("{uid} is ranked level with or above you, so you can't time them out.");
        assert_eq!(refused(&mut brock, time_out(uid, HOUR, "")).await, [why]);
    }
    let owner = "owner owns this server, so they can't be timed out.";
    assert_eq!(refused(&mut brock, time_out("owner", HOUR, "")).await, [owner]);
    assert_eq!(refused(&mut brock, time_out("stranger", HOUR, "")).await, ["Nobody with that UID has been here."]);
    for secs in [0, MIN_SECS - 1, MAX_SECS + 1, u32::MAX] {
        let why = "A timeout lasts between 1 minute and 28 days.";
        assert_eq!(refused(&mut brock, time_out("ash", secs, "")).await, [why]);
    }
    assert!(s.ctx.db.active_timeouts().await.unwrap().is_empty());
    assert_eq!(log(&s.ctx).await, [], "nothing happened");

    // The roles count as they are when it's done, not when the dialog was opened.
    s.ctx.hub.update_identity("brock", |u| u.roles.clear());
    assert_eq!(refused(&mut brock, time_out("ash", HOUR, "")).await.len(), 1);
    s.ctx.hub.update_identity("brock", |u| u.roles = vec![mods]);
    for secs in [MIN_SECS, MAX_SECS] {
        done(&mut brock, time_out("ash", secs, "")).await;
        assert_eq!(own(&mut ash), [Some((secs, String::new()))]);
    }
    // Lifting one takes the same.
    s.ctx.db.set_member_role("ash", mods, true).await.unwrap();
    let why = "ash is ranked level with or above you, so you can't end their timeout.";
    assert_eq!(refused(&mut brock, lift("ash")).await, [why]);
    s.ctx.db.set_member_role("ash", mods, false).await.unwrap();
    let why = "You need the Time out members permission to end a timeout.";
    assert_eq!(refused(&mut kicker, lift("ash")).await, [why]);
    assert_eq!(refused(&mut brock, lift("peer")).await, ["They aren't timed out any more."]);
    done(&mut brock, lift("ash")).await;
}

/// Every device of theirs is told, with what was typed as one line of plain text. People who may
/// time out hear of it; nobody else does.
#[tokio::test]
async fn only_they_and_people_who_may_time_out_hear_of_it() {
    let s = server().await;
    let (mut brock, mut pc) = mod_and_ash(&s).await;
    let mut phone = Device::connect(&s.ctx, "ash", false).await;
    let bans = role(&s.ctx, "Bans", Permissions::KICK_MEMBERS | Permissions::BAN_MEMBERS).await;
    let mut banner = Device::with_roles(&s.ctx, "banner", &[bans]).await;
    let mut misty = Device::connect(&s.ctx, "misty", false).await;
    for device in [&mut brock, &mut pc, &mut phone, &mut banner, &mut misty] {
        device.received();
    }
    brock.send(time_out("ash", HOUR, " sek\r\nrit \u{202E}")).await;
    for device in [&mut pc, &mut phone] {
        assert_eq!(own(device), [Some((HOUR, "sek rit".into()))]);
    }
    let msgs = brock.received();
    let told = msgs.iter().find_map(|m| if let ServerMsg::TimeoutSet(t) = m { Some(t.clone()) } else { None }).unwrap();
    assert_eq!((told.uid.as_str(), told.secs, told.reason.as_str()), ("ash", HOUR, "sek rit"));
    assert_eq!(told.by.as_ref().unwrap().nickname, "brock");
    brock.send(ClientMsg::FetchTimeouts { after: None }).await;
    let answer = brock.received().pop();
    assert!(
        matches!(&answer, Some(ServerMsg::Timeouts { after: None, timeouts, next: None }) if timeouts[0].uid == "ash")
    );
    for device in [&mut banner, &mut misty] {
        let why = "you need the Time out members permission to do that";
        let heard = device.received();
        assert!(!format!("{heard:?}").contains("sek rit"), "{heard:?}");
        assert_eq!(refused(device, ClientMsg::FetchTimeouts { after: None }).await, [why]);
        device.send(ClientMsg::FetchUser { uid: "ash".into() }).await;
        device.send(ClientMsg::FetchMembers).await;
        assert!(!format!("{:?}", device.received()).contains("sek rit"));
    }

    done(&mut brock, lift("ash")).await;
    assert_eq!((own(&mut pc), own(&mut phone)), (vec![None], vec![None]));
}

/// Everything that takes part, with what it takes to try it.
async fn taking_part(s: &Server, ash: &mut Device, theirs: &mut Device) -> Vec<ClientMsg> {
    let general = channel(&s.ctx, ChannelKind::Text);
    done(ash, say(general, "mine")).await;
    done(theirs, say(general, "theirs")).await;
    let ids: Vec<i64> = s.ctx.db.history(general).await.unwrap().iter().map(|m| m.id).collect();
    let (mine, other) = (ids[ids.len() - 2], ids[ids.len() - 1]);
    let id = AttachmentId([9; 16]);
    vec![
        say(general, "hi"),
        ClientMsg::EditMessage {
            channel: general,
            message: mine,
            body: "changed".into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
        },
        ClientMsg::DeleteMessage { channel: general, message: mine },
        ClientMsg::ScheduleText {
            channel: general,
            body: "later".into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            send_at: now() + 600,
        },
        ClientMsg::SetPinned { channel: general, message: other, pinned: true },
        ClientMsg::React { channel: general, message: other, emoji: "👍".into(), add: true },
        ClientMsg::Typing { channel: general },
        ClientMsg::RunCommand { id: 7, channel: general, app: 1, command: "roll".into(), arguments: String::new() },
        ClientMsg::SetProfile { nickname: "loud".into(), avatar: None, profile: UserProfile::default() },
        ClientMsg::StartVideo { stream: 0, request: SHARE },
        ClientMsg::StartVideo {
            stream: 1,
            request: ShareRequest {
                source: ShareSource::Camera,
                width: 640,
                height: 480,
                fps: 30,
                sound: false,
                av1: false,
            },
        },
        ClientMsg::PlaySound { sound: 1 },
        ClientMsg::SetEntrySound { sound: None },
        ClientMsg::StartUpload {
            id,
            target: UploadTarget::Channel(general),
            name: "a.png".into(),
            media_type: "image/png".into(),
            size: 3,
            preview_of: None,
        },
    ]
}

/// Everything there is that takes part is refused, on every device, with word of why, and nobody
/// else notices a thing. Someone with every permission is no exception.
#[tokio::test]
async fn nothing_that_takes_part_works() {
    let s = server().await;
    let lounge = channel(&s.ctx, ChannelKind::Voice);
    // Ranked above Administrator, so an administrator can be timed out too.
    let boss = role(&s.ctx, "Boss", Permissions::ADMINISTRATOR).await;
    s.ctx.db.move_role(boss, 2).await.unwrap();
    s.ctx.reload_roles().await.unwrap();
    let mut boss = Device::with_roles(&s.ctx, "boss", &[boss]).await;
    let mut misty = Device::connect(&s.ctx, "misty", false).await;
    for admin in [false, true] {
        let uid = if admin { "admin" } else { "ash" };
        let mut pc = Device::connect(&s.ctx, uid, admin).await;
        let mut phone = Device::connect(&s.ctx, uid, admin).await;
        pc.send(ClientMsg::JoinVoice { channel: lounge }).await;
        let tries = taking_part(&s, &mut pc, &mut misty).await;
        done(&mut boss, time_out(uid, HOUR, "")).await;
        // New connections are in it from the start.
        let mut late = Device::connect(&s.ctx, uid, admin).await;
        for device in [&mut pc, &mut phone, &mut late] {
            for msg in &tries {
                let what = format!("{uid}: {msg:?}");
                misty.received();
                boss.received();
                device.received();
                device.send(msg.clone()).await;
                let answer = device.received();
                assert_eq!(misty.received(), [], "{what}");
                assert_eq!(boss.received(), [], "{what}");
                let why = answer.iter().find_map(|m| match m {
                    ServerMsg::Error { message } => Some(message),
                    ServerMsg::CommandDone { id: 7, posted: false, error } => error.as_ref(),
                    ServerMsg::VideoStopped { reason, .. } => Some(reason),
                    ServerMsg::UploadRefused { reason, .. } => Some(reason),
                    _ => None,
                });
                let known = "You're timed out for another 1 hour, so you can't do that.";
                match msg {
                    ClientMsg::Typing { .. } => assert_eq!(answer, [], "{what}"),
                    _ => assert_eq!((why.map(String::as_str), answer.len()), (Some(known), 1), "{what}"),
                }
            }
        }
        assert_eq!(s.ctx.db.known_user(uid).await.unwrap().unwrap().nickname, uid);
        for d in [pc, phone, late] {
            d.disconnect();
        }
    }
}

/// The same things do work once it's over, so the test above isn't about something else.
#[tokio::test]
async fn it_all_works_again_after() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    ash.send(ClientMsg::JoinVoice { channel: channel(&s.ctx, ChannelKind::Voice) }).await;
    let mut misty = Device::connect(&s.ctx, "misty", false).await;
    let tries = taking_part(&s, &mut ash, &mut misty).await;
    done(&mut brock, time_out("ash", HOUR, "")).await;
    done(&mut brock, lift("ash")).await;
    for msg in tries {
        ash.received();
        ash.send(msg.clone()).await;
        assert!(!format!("{:?}", ash.received()).contains("timed out"), "{msg:?}");
    }
    assert_eq!(s.ctx.db.known_user("ash").await.unwrap().unwrap().nickname, "loud");
}

/// Everything an administrator can do is refused while they're timed out, and everything only
/// moderators get to see. They can't end their own either.
#[tokio::test]
async fn no_moderation_or_administration_meanwhile() {
    let s = server().await;
    let boss = role(&s.ctx, "Boss", Permissions::ADMINISTRATOR).await;
    s.ctx.db.move_role(boss, 2).await.unwrap();
    s.ctx.reload_roles().await.unwrap();
    let mut boss = Device::with_roles(&s.ctx, "boss", &[boss]).await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let ash = Device::connect(&s.ctx, "ash", false).await;
    let general = channel(&s.ctx, ChannelKind::Text);
    done(&mut boss, time_out("ash", HOUR, "")).await;
    done(&mut boss, time_out("admin", HOUR, "")).await;
    let session = ash.session();
    // However it comes, not only as a message from the app.
    let why = Err("You're timed out for another 1 hour, so you can't do that.".to_owned());
    let by = admin.session();
    {
        let _guard = s.ctx.role_lock.lock().await;
        assert_eq!(s.ctx.time_out(by, "ash", 60, "").await.unwrap(), why);
        assert_eq!(s.ctx.lift_timeout(by, "ash").await.unwrap().map(|_| String::new()), why);
        assert_eq!(s.ctx.remove_member(by, "ash", "", false).await.unwrap(), why);
        assert_eq!(s.ctx.remove_member(by, "ash", "", true).await.unwrap(), why);
        assert_eq!(s.ctx.lift_ban(by, "ash").await.unwrap().map(|_| String::new()), why);
    }
    let powers = [
        AdminAction::LiftTimeout { uid: "admin".into() },
        AdminAction::LiftTimeout { uid: "ash".into() },
        AdminAction::TimeOut { uid: "ash".into(), secs: 60, reason: String::new() },
        AdminAction::Kick { session, reason: String::new() },
        AdminAction::Ban { session, reason: String::new() },
        AdminAction::BanMember { uid: "ash".into(), reason: String::new() },
        AdminAction::Unban { uid: "ash".into() },
        AdminAction::SetUserVoice { session, server_mute: true, server_deaf: true },
        AdminAction::DisconnectVoice { session },
        AdminAction::CreateChannel { name: "new".into(), kind: ChannelKind::Text, category: None },
        AdminAction::UpdateChannel {
            channel: general,
            name: "loud".into(),
            topic: "x".into(),
            voice: Default::default(),
            slow_mode_secs: 0,
        },
        AdminAction::DeleteChannel { channel: general },
        AdminAction::CreateCategory { name: "new".into() },
        AdminAction::SetMemberRole { uid: "admin".into(), role: ADMIN_ROLE, granted: false },
        AdminAction::MoveRole { role: ADMIN_ROLE, position: 1 },
        AdminAction::DeleteRole { role: ADMIN_ROLE },
        AdminAction::PruneMembers { days: 1, include_roles: false, dry_run: true },
        AdminAction::ServerUpdate { install: false },
        AdminAction::TransferOwnership { uid: "ash".into() },
        AdminAction::ChangeAutomodWords { add: vec!["word".into()], remove: Vec::new() },
    ];
    let known = ["You're timed out for another 1 hour, so you can't do that."];
    let before = (s.ctx.roles(), s.ctx.channels(), log(&s.ctx).await);
    let reads = [
        ClientMsg::FetchBans { after: None },
        ClientMsg::FetchTimeouts { after: None },
        ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::All },
        ClientMsg::FetchAutomodWords,
        ClientMsg::FetchIntegrations,
    ];
    for msg in powers.into_iter().map(ClientMsg::Admin).chain(reads) {
        assert_eq!(refused(&mut admin, msg.clone()).await, known, "{msg:?}");
    }
    // This one's answered by its id.
    admin.received();
    let hook = IntegrationAction::CreateWebhook { channel: general, name: "x".into(), avatar: None };
    admin.send(ClientMsg::Admin(AdminAction::Integration { id: 3, action: hook })).await;
    let answer = format!("{:?}", admin.received());
    assert!(answer.contains(known[0]) && !answer.contains("Secret"), "{answer}");
    let after = (s.ctx.roles(), s.ctx.channels(), log(&s.ctx).await);
    assert_eq!(before, after);
    // Nor is anything told to moderators told to them.
    admin.received();
    done(&mut boss, time_out("ash", 120, "sekrit")).await;
    done(&mut boss, ban("ash")).await;
    done(&mut boss, ClientMsg::Admin(AdminAction::ChangeAutomodWords { add: vec!["sekrit".into()], remove: vec![] }))
        .await;
    s.ctx.db.lift_timeout("ash", None, now()).await.unwrap();
    s.ctx.sync_timeouts(now()).await.unwrap();
    let heard = admin.received();
    assert!(!format!("{heard:?}").contains("sekrit") && logged(&heard).is_empty(), "{heard:?}");
    assert!(!heard.iter().any(|m| matches!(m, ServerMsg::BanAdded(_))), "{heard:?}");
    assert_eq!(logged(&boss.received()).len(), 1, "while it is to others");
}

#[tokio::test]
async fn reading_listening_and_direct_messages_go_on() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    let (general, lounge) = (channel(&s.ctx, ChannelKind::Text), channel(&s.ctx, ChannelKind::Voice));
    let mut misty = Device::connect(&s.ctx, "misty", false).await;
    for device in [&mut brock, &mut misty] {
        device.send(ClientMsg::JoinVoice { channel: lounge }).await;
    }
    s.ctx.video.start_unlinked(&s.ctx, (misty.session(), 0), SHARE).unwrap();
    let id = AttachmentId([3; 16]);
    // Direct messages have to be for a real UID.
    let friend = fireside_identity::Identity::generate("friend").unwrap().uid().to_string();
    let mut theirs = Device::connect(&s.ctx, &friend, false).await;
    let dm = UploadTarget::Dm(friend.clone());
    let upload = ClientMsg::StartUpload {
        id,
        target: dm,
        name: "a".into(),
        media_type: "x/y".into(),
        size: 3,
        preview_of: None,
    };
    done(&mut ash, upload).await;
    done(&mut brock, time_out("ash", HOUR, "")).await;
    ash.received();

    misty.send(say(general, "still there?")).await;
    assert_eq!(texts(&ash.received()), ["still there?"], "they see what's said");
    let query = SearchQuery { text: "still".into(), ..Default::default() };
    let sealed = SealedDm { format: 1, nonce: [0; 24], ciphertext: vec![0; 64] };
    for (msg, answered) in [
        (ClientMsg::FetchHistory { channel: general }, true),
        (ClientMsg::FetchPins { channel: general }, true),
        (ClientMsg::FetchMembers, true),
        (ClientMsg::FetchReadState, true),
        (ClientMsg::FetchHeld, true),
        (ClientMsg::SearchMessages { id: 1, query, before: None }, true),
        (ClientMsg::JoinVoice { channel: lounge }, true),
        (ClientMsg::SetVoiceState { self_mute: false, self_deaf: false }, false),
        (ClientMsg::SetPresence { presence: Presence::Away }, true),
        (ClientMsg::UploadChunk { id, data: vec![1, 2, 3] }, true),
        (ClientMsg::SendDm { to: friend, sealed, attachments: Vec::new() }, true),
    ] {
        let what = format!("{msg:?}");
        ash.send(msg).await;
        let answer = ash.received();
        assert!(!answered || !answer.is_empty(), "{what}");
        assert!(!format!("{answer:?}").contains("timed out"), "{what}: {answer:?}");
    }
    assert!(theirs.received().iter().any(|m| matches!(m, ServerMsg::DirectMessages(_))), "the message arrived");
    s.ctx.video.watch_unlinked(&s.ctx, ash.session(), (misty.session(), 0)).unwrap();
    assert_eq!(s.ctx.video.streams()[0].viewers.len(), 1, "they can watch");
}

fn streams_of(ctx: &Ctx, session: SessionId) -> Vec<VideoStream> {
    ctx.video.streams().into_iter().filter(|v| v.session == session).collect()
}

/// In a call they stay, and go on listening and watching. Nobody hears or sees them, and a server
/// mute of their own is as it was after.
#[tokio::test]
async fn someone_in_a_call_stays_as_a_listener() {
    let s = server().await;
    let lounge = channel(&s.ctx, ChannelKind::Voice);
    let mods = role(&s.ctx, "Mods", Permissions::TIMEOUT_MEMBERS | Permissions::MUTE_MEMBERS).await;
    let mut brock = Device::with_roles(&s.ctx, "brock", &[mods]).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    brock.send(ClientMsg::JoinVoice { channel: lounge }).await;
    let voice = |ash: &Device| s.ctx.hub.user(ash.session()).unwrap().voice;
    for muted_before in [false, true] {
        ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
        s.ctx.video.start_unlinked(&s.ctx, (ash.session(), 0), SHARE).unwrap();
        let set = |server_mute| {
            let session = ash.session();
            ClientMsg::Admin(AdminAction::SetUserVoice { session, server_mute, server_deaf: false })
        };
        let (mute, unmute) = (set(true), set(false));
        if muted_before {
            done(&mut brock, mute.clone()).await;
        }
        ash.received();
        let heard_by = || s.ctx.hub.hears_stream(ash.session(), &[brock.session()].into());
        assert_eq!(heard_by(), if muted_before { vec![] } else { vec![brock.session()] });
        done(&mut brock, time_out("ash", HOUR, "")).await;
        // Not even what's on its way as their share ends.
        assert!(s.ctx.hub.hears_stream(ash.session(), &[brock.session()].into()).is_empty());
        assert_eq!(s.ctx.hub.user(ash.session()).unwrap().voice_channel, Some(lounge), "still in it");
        assert!(voice(&ash).server_mute && !voice(&ash).server_deaf);
        assert!(streams_of(&s.ctx, ash.session()).is_empty());
        let heard = ash.received();
        let ended =
            |m: &ServerMsg| matches!(m, ServerMsg::VideoStopped { stream: 0, reason } if reason == STREAM_ENDED);
        let told = heard.iter().position(|m| matches!(m, ServerMsg::TimedOut(Some(_)))).unwrap();
        assert!(told < heard.iter().position(ended).unwrap(), "what happened before what came of it: {heard:?}");
        assert_eq!(s.ctx.video.start_unlinked(&s.ctx, (ash.session(), 0), SHARE), Err(ShareError::TimedOut));
        // They can leave and come back, and it's the same.
        ash.send(ClientMsg::LeaveVoice).await;
        ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
        assert!(voice(&ash).server_mute);

        // Muting and unmuting them is about the mute of their own.
        let why = refused(&mut brock, unmute.clone()).await;
        match muted_before {
            true => assert_eq!(why, [""; 0]),
            false => assert_eq!(why, ["ash stays muted until their timeout ends"]),
        }
        assert!(voice(&ash).server_mute, "not until it's over");
        if muted_before {
            s.ctx.hub.set_server_voice("ash", true, false);
        }
        done(&mut brock, lift("ash")).await;
        assert_eq!(voice(&ash).server_mute, muted_before);
        s.ctx.hub.set_server_voice("ash", false, false);
        s.ctx.video.start_unlinked(&s.ctx, (ash.session(), 0), SHARE).unwrap();
        s.ctx.video.stop(&s.ctx, (ash.session(), 0), None);
    }
}

/// Someone connected over the network, as streams and their sound need.
struct Online {
    session: SessionId,
    conn: quinn::Connection,
    send: quinn::SendStream,
    _recv: quinn::RecvStream,
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let done = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), done).await.expect(what);
}

impl Online {
    /// Signs in as `identity` and joins the voice channel.
    async fn in_call(s: &Server, identity: &fireside_identity::Identity) -> Self {
        let uid = identity.uid().to_string();
        let (conn, send, _recv) = crate::owner::tests::knock(s, identity, None).await;
        until("they're in", || !s.ctx.hub.sessions_of(&uid).is_empty()).await;
        let mut online = Self { session: s.ctx.hub.sessions_of(&uid)[0].session, conn, send, _recv };
        let lounge = channel(&s.ctx, ChannelKind::Voice);
        online.say(ClientMsg::JoinVoice { channel: lounge }).await;
        until("in the call", || s.ctx.hub.user(online.session).unwrap().voice_channel == Some(lounge)).await;
        online
    }

    async fn say(&mut self, msg: ClientMsg) {
        fireside_proto::write_frame(&mut self.send, &msg).await.unwrap();
    }

    /// Shares with sound, and has `viewer` watch it.
    async fn share_to(&mut self, s: &Server, viewer: &mut Self) {
        self.say(ClientMsg::StartVideo { stream: 0, request: SHARE }).await;
        until("sharing", || streams_of(&s.ctx, self.session).iter().any(|v| v.sound)).await;
        viewer.say(ClientMsg::WatchVideo { session: self.session, stream: 0, sound: true, av1: true }).await;
        until("watched", || streams_of(&s.ctx, self.session).iter().any(|v| v.viewers == [viewer.session])).await;
    }

    /// Sends sound from now on, each packet marked with its number, which goes up in `sent`.
    fn sound(&self, sent: Arc<AtomicU64>) -> tokio::task::JoinHandle<()> {
        let conn = self.conn.clone();
        tokio::spawn(async move {
            loop {
                let n = sent.fetch_add(1, Ordering::SeqCst) + 1;
                let packet = SoundPacket { seq: n as u16, stream: 0, captured_us: n, opus: b"opus" };
                conn.send_datagram(packet.encode().into()).unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
    }

    /// The number of the next packet of `from`'s sound, if one comes within `wait` milliseconds.
    async fn hears(&self, from: SessionId, wait: u64) -> Option<u64> {
        let packet = tokio::time::timeout(Duration::from_millis(wait), self.conn.read_datagram()).await.ok()?.unwrap();
        let (session, seq, payload) = fireside_proto::voice::decode_relayed(&packet).unwrap();
        assert_eq!(session, from);
        Some(SoundPacket::from_payload(seq, payload).unwrap().captured_us)
    }
}

/// Over the network: the sound of what they share stops with it, and they can't start another. They
/// may still watch other people's, with sound.
#[tokio::test]
async fn the_sound_of_a_share_stops_with_it() {
    let s = server().await;
    s.ctx.config.write().unwrap().min_security_level = 0;
    let [ash, misty] = ["ash", "misty"].map(|name| fireside_identity::Identity::generate(name).unwrap());
    let uid = ash.uid().to_string();
    let (mut ash, mut misty) = (Online::in_call(&s, &ash).await, Online::in_call(&s, &misty).await);
    ash.share_to(&s, &mut misty).await;
    let sent = Arc::<AtomicU64>::default();
    let sending = ash.sound(sent.clone());
    for _ in 0..3 {
        misty.hears(ash.session, 5000).await.expect("their sound");
    }
    {
        let _guard = s.ctx.role_lock.lock().await;
        s.ctx.db.set_timeout(&uid, HOUR, "", None, now()).await.unwrap();
        s.ctx.sync_timeouts(now()).await.unwrap();
    }
    let last = sent.load(Ordering::SeqCst);
    ash.say(ClientMsg::StartVideo { stream: 0, request: SHARE }).await;
    while let Some(n) = misty.hears(ash.session, 400).await {
        assert!(n <= last, "{n} was sent after it had started, at {last}");
    }
    assert!(sent.load(Ordering::SeqCst) > last + 5, "they went on sending");
    assert!(streams_of(&s.ctx, ash.session).is_empty());
    sending.abort();

    misty.share_to(&s, &mut ash).await;
    let sending = misty.sound(Default::default());
    ash.hears(misty.session, 5000).await.expect("they can listen");
    sending.abort();
}

/// It ends by itself on the server's clock, whether or not anyone's connected, and everyone who
/// was told it started is told.
#[tokio::test]
async fn it_ends_by_itself() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    let general = channel(&s.ctx, ChannelKind::Text);
    let start = now();
    done(&mut brock, time_out("ash", HOUR, "calm down")).await;
    let due = s.ctx.db.active_timeouts().await.unwrap()["ash"].until;
    assert!((start..=now()).contains(&(due - i64::from(HOUR))));
    ash.received();
    s.ctx.sync_timeouts(due - 1).await.unwrap();
    assert_eq!(refused(&mut ash, say(general, "early")).await.len(), 1);
    brock.received();

    s.ctx.sync_timeouts(due).await.unwrap();
    assert_eq!(own(&mut ash), [None]);
    done(&mut ash, say(general, "back")).await;
    let msgs = brock.received();
    assert!(msgs.iter().any(|m| matches!(m, ServerMsg::TimeoutEnded { uid } if uid == "ash")));
    let entries = logged(&msgs);
    let ended = (AuditKind::TimeoutEnded, "ash".into(), SERVER.into(), String::new(), "3600 > 0".into());
    assert_eq!(entries.iter().map(line).collect::<Vec<_>>(), [ended]);
    assert_eq!((entries[0].at, entries[0].by.id.as_str(), entries[0].target.id.as_str()), (due, "", "ash"));
    // Once.
    s.ctx.sync_timeouts(due + 10).await.unwrap();
    assert_eq!(own(&mut ash), []);
    assert_eq!(kinds(&s.ctx).await, [AuditKind::TimeoutEnded, AuditKind::TimedOut]);
    assert_eq!(logged(&brock.received()), []);

    // Nobody there.
    done(&mut brock, time_out("ash", HOUR, "")).await;
    ash.disconnect();
    brock.disconnect();
    s.ctx.sync_timeouts(now() + 2 * i64::from(HOUR)).await.unwrap();
    assert!(!s.ctx.timeouts.is("ash") && s.ctx.db.active_timeouts().await.unwrap().is_empty());
}

#[tokio::test]
async fn it_outlasts_a_restart_and_ends_while_the_server_is_off() {
    let mut s = server().await;
    let (mut brock, ash) = mod_and_ash(&s).await;
    done(&mut brock, time_out("ash", HOUR, "calm down")).await;
    drop((brock, ash));
    s.restart().await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let general = channel(&s.ctx, ChannelKind::Text);
    assert_eq!(refused(&mut ash, say(general, "hi")).await.len(), 1);
    assert!(s.ctx.hub.user(ash.session()).unwrap().voice.server_mute);

    // Off for a while, in which its time ran out.
    let due = now() - 100;
    sqlx::query("UPDATE timeouts SET until = ?").bind(due).execute(&s.ctx.db.pool).await.unwrap();
    s.restart().await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    done(&mut ash, say(general, "back")).await;
    assert!(!s.ctx.hub.user(ash.session()).unwrap().voice.server_mute);
    let entries = log(&s.ctx).await;
    assert_eq!((entries[0].kind, entries[0].at), (AuditKind::TimeoutEnded, due), "when its time was up");
}

/// A new length replaces the old one, whichever is longer. Only the last one's end counts.
#[tokio::test]
async fn another_takes_its_place() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    done(&mut brock, time_out("ash", 2 * HOUR, "first")).await;
    done(&mut brock, time_out("ash", 60, "second")).await;
    done(&mut brock, time_out("ash", HOUR, "")).await;
    let told = own(&mut ash);
    let expected = [(2 * HOUR, "first"), (60, "second"), (HOUR, "")].map(|(s, r)| Some((s, r.to_owned())));
    assert_eq!(told, expected);
    let due = s.ctx.db.active_timeouts().await.unwrap()["ash"].until;
    s.ctx.sync_timeouts(due - 60).await.unwrap();
    assert!(s.ctx.timeouts.is("ash"), "the one-minute one doesn't end it");
    s.ctx.sync_timeouts(due).await.unwrap();
    assert!(!s.ctx.timeouts.is("ash"));
    // Each says what it replaced, and how much of that was left.
    let lines: Vec<Line> = log(&s.ctx).await.iter().rev().map(line).collect();
    let line = |kind, by: &str, why: &str, long: &str| (kind, "ash".into(), by.into(), why.into(), long.into());
    let near = |was: u32, is: u32, left: u32| (0..5).map(move |ago| format!("{was} > {is}, {} left > 0", left - ago));
    assert_eq!(lines[0], line(AuditKind::TimedOut, "brock", "first", "0 > 7200"));
    assert!(near(7200, 60, 7200).any(|l| lines[1] == line(AuditKind::TimedOut, "brock", "second", &l)), "{lines:?}");
    assert!(near(60, 3600, 60).any(|l| lines[2] == line(AuditKind::TimedOut, "brock", "", &l)), "{lines:?}");
    assert_eq!(lines[3..], [line(AuditKind::TimeoutEnded, SERVER, "", "3600 > 0")]);
}

/// Lifted, or replaced, just as its time is up: it ended by itself, and what's done then is told
/// so or starts afresh. Never both, never neither.
#[tokio::test]
async fn an_expiry_at_the_same_moment_counts_once() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    let overdue = async || {
        sqlx::query("UPDATE timeouts SET until = ?").bind(now()).execute(&s.ctx.db.pool).await.unwrap();
    };
    done(&mut brock, time_out("ash", HOUR, "")).await;
    overdue().await;
    assert_eq!(refused(&mut brock, lift("ash")).await, ["They aren't timed out any more."]);
    assert_eq!(own(&mut ash).last(), Some(&None));
    assert_eq!(kinds(&s.ctx).await, [AuditKind::TimeoutEnded, AuditKind::TimedOut]);

    done(&mut brock, time_out("ash", HOUR, "")).await;
    overdue().await;
    done(&mut brock, time_out("ash", 60, "again")).await;
    assert_eq!(own(&mut ash).last(), Some(&Some((60, "again".into()))));
    use AuditKind::{TimedOut, TimeoutEnded};
    assert_eq!(kinds(&s.ctx).await, [TimedOut, TimeoutEnded, TimedOut, TimeoutEnded, TimedOut]);
}

/// The host's timeout holds from the next thing they do as a moderator, though the server only
/// looks every few seconds: they don't get one last thing in.
#[tokio::test]
async fn a_moderator_the_host_just_timed_out_can_do_nothing_more() {
    let s = server().await;
    let powers = [Permissions::TIMEOUT_MEMBERS, Permissions::KICK_MEMBERS, Permissions::BAN_MEMBERS];
    let mods = powers.into_iter().fold(Permissions::MANAGE_CATEGORIES, |all, p| all | p);
    let mods = role(&s.ctx, "Mods", mods).await;
    let mut brock = Device::with_roles(&s.ctx, "brock", &[mods]).await;
    let ash = Device::connect(&s.ctx, "ash", false).await;
    Device::connect(&s.ctx, "gary", false).await.disconnect();
    done(&mut brock, ban("gary")).await;
    let host = async || {
        s.ctx.db.lift_timeout("brock", None, now()).await.unwrap();
        s.ctx.sync_timeouts(now()).await.unwrap();
        assert!(!s.ctx.timeouts.is("brock"));
        s.ctx.db.set_timeout("brock", HOUR, "", None, now()).await.unwrap();
    };
    let stopped = |why: &str| assert!(why.starts_with("You're timed out"), "{why}");
    for action in [
        time_out("ash", HOUR, ""),
        lift("ash"),
        ban("ash"),
        unban("gary"),
        ClientMsg::Admin(AdminAction::Kick { session: ash.session(), reason: String::new() }),
        ClientMsg::Admin(AdminAction::CreateCategory { name: "Last words".into() }),
    ] {
        host().await;
        let why = refused(&mut brock, action).await;
        assert_eq!(why.len(), 1);
        stopped(&why[0]);
    }
    // As IRC does it.
    let (ctx, by) = (&s.ctx, brock.session());
    host().await;
    stopped(&ctx.time_out(by, "ash", HOUR, "").await.unwrap().unwrap_err());
    host().await;
    stopped(&ctx.lift_timeout(by, "ash").await.unwrap().unwrap_err());
    host().await;
    stopped(&ctx.lift_ban(by, "gary").await.unwrap().unwrap_err());
    for ban in [false, true] {
        host().await;
        stopped(&ctx.remove_member(by, "ash", "", ban).await.unwrap().unwrap_err());
    }
    assert!(s.ctx.hub.user(ash.session()).is_some());
    assert!(s.ctx.db.categories().await.unwrap().iter().all(|c| c.name != "Last words"));
    let theirs = log(&s.ctx).await;
    let theirs: Vec<_> = theirs.iter().filter(|e| e.by.id == "brock").map(|e| (e.kind, e.target.id.as_str())).collect();
    assert_eq!(theirs, [(AuditKind::Ban, "gary")]);
}

/// Several moderators and the clock at once: every timeout that started has exactly one end in the
/// audit log or was replaced, and what's stored, what's enforced and what's shown agree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn moderators_and_the_clock_race_cleanly() {
    let s = server().await;
    let (mut brock, ash) = mod_and_ash(&s).await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    for i in 0..40 {
        done(&mut brock, time_out("ash", HOUR, "")).await;
        sqlx::query("UPDATE timeouts SET until = ?").bind(now()).execute(&s.ctx.db.pool).await.unwrap();
        let clock = async {
            let _guard = s.ctx.role_lock.lock().await;
            s.ctx.sync_timeouts(now()).await.unwrap();
        };
        let other = if i % 2 == 0 { lift("ash") } else { time_out("ash", 60, "") };
        tokio::join!(clock, brock.send(other), admin.send(lift("ash")));
        let stored = s.ctx.db.active_timeouts().await.unwrap().contains_key("ash");
        assert_eq!(s.ctx.timeouts.is("ash"), stored);
        assert_eq!(s.ctx.hub.user(ash.session()).unwrap().voice.server_mute, stored);
        if stored {
            done(&mut admin, lift("ash")).await;
        }
        let (mut on, mut before) = (false, None);
        for kind in kinds(&s.ctx).await.into_iter().rev() {
            match kind {
                AuditKind::TimedOut => on = true,
                _ => assert!(std::mem::take(&mut on) || before.is_none(), "ended twice"),
            }
            before = Some(kind);
        }
        assert!(!on);
    }
}

/// What they were just sending is posted before it starts, or not at all: it waits for that.
#[tokio::test]
async fn it_waits_for_what_is_on_its_way() {
    let s = server().await;
    let (mut brock, _ash) = mod_and_ash(&s).await;
    let sending = s.ctx.timeouts.gate("ash").await;
    let mut starting = Box::pin(brock.send(time_out("ash", HOUR, "")));
    assert!(tokio::time::timeout(Duration::from_millis(300), &mut starting).await.is_err(), "it didn't wait");
    assert!(!s.ctx.timeouts.is("ash") && s.ctx.db.active_timeouts().await.unwrap().is_empty());
    drop(sending);
    starting.await;
    assert!(s.ctx.timeouts.is("ash"));
}

/// From the moment they're told, nothing more of theirs arrives, however much was on its way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_posted_once_it_has_started() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let s = server().await;
    let (mut brock, _) = mod_and_ash(&s).await;
    let general = channel(&s.ctx, ChannelKind::Text);
    let mut misty = Device::connect(&s.ctx, "misty", false).await;
    misty.send(say(general, "react to this")).await;
    let message = s.ctx.db.history(general).await.unwrap()[0].id;
    for round in 0..15 {
        let over = Arc::new(AtomicBool::new(false));
        let devices: Vec<_> = (0..3)
            .map(|n| {
                let (ctx, over) = (s.ctx.clone(), over.clone());
                tokio::spawn(async move {
                    let mut ash = Device::connect(&ctx, "ash", false).await;
                    for i in 0.. {
                        let msg = match n {
                            0 => say(general, "spam"),
                            _ => ClientMsg::React { channel: general, message, emoji: "👍".into(), add: i % 2 == 0 },
                        };
                        ash.send(msg).await;
                        ash.received();
                        if over.load(Relaxed) {
                            return ash.disconnect();
                        }
                    }
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(5 + round)).await;
        done(&mut brock, time_out("ash", HOUR, "")).await;
        let state = async || {
            let texts = s.ctx.db.history(general).await.unwrap().len();
            (texts, s.ctx.db.message(general, message).await.unwrap().unwrap().reactions)
        };
        let then = state().await;
        misty.received();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(state().await, then, "round {round}");
        let heard = misty.received();
        assert!(!heard.iter().any(|m| matches!(m, ServerMsg::Text(_) | ServerMsg::Reacted { .. })), "{heard:?}");
        over.store(true, Relaxed);
        for device in devices {
            device.await.unwrap();
        }
        done(&mut brock, lift("ash")).await;
    }
}

/// A stream they start at that very moment doesn't outlast it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_stream_starts_while_it_starts() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    ash.send(ClientMsg::JoinVoice { channel: channel(&s.ctx, ChannelKind::Voice) }).await;
    for round in 0..60 {
        let (ctx, session, over) = (s.ctx.clone(), ash.session(), Arc::new(AtomicBool::new(false)));
        let busy = std::thread::spawn({
            let over = over.clone();
            move || {
                while !over.load(Relaxed) {
                    let _ = ctx.video.start_unlinked(&ctx, (session, 0), SHARE);
                }
            }
        });
        while s.ctx.video.streams().is_empty() {
            tokio::task::yield_now().await;
        }
        done(&mut brock, time_out("ash", HOUR, "")).await;
        assert!(s.ctx.video.streams().is_empty(), "round {round}");
        over.store(true, Relaxed);
        busy.join().unwrap();
        assert!(s.ctx.video.streams().is_empty(), "round {round}");
        done(&mut brock, lift("ash")).await;
        ash.received();
        brock.received();
    }
}

/// An upload that has started stops with it, and what was uploaded already can't be sent.
#[tokio::test]
async fn an_upload_on_its_way_stops() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    let general = channel(&s.ctx, ChannelKind::Text);
    let start = |n: u8, size: usize| ClientMsg::StartUpload {
        id: AttachmentId([n; 16]),
        target: UploadTarget::Channel(general),
        name: "a".into(),
        media_type: "x/y".into(),
        size: size as u64,
        preview_of: None,
    };
    let chunk = |n: u8, size: usize| ClientMsg::UploadChunk { id: AttachmentId([n; 16]), data: vec![1; size] };
    ash.send(start(1, 3)).await;
    ash.send(chunk(1, 3)).await;
    ash.send(start(2, CHUNK + 1)).await;
    done(&mut brock, time_out("ash", HOUR, "")).await;
    ash.received();
    // At once, not only when all of it has come.
    ash.send(chunk(2, CHUNK)).await;
    assert!(matches!(ash.received().as_slice(), [ServerMsg::UploadRefused { .. }]));
    let ClientMsg::SendText { channel, body, pings, role_pings, reply_to, .. } = say(general, "look") else { panic!() };
    let with_file =
        ClientMsg::SendText { channel, body, pings, role_pings, reply_to, attachments: vec![AttachmentId([1; 16])] };
    assert_eq!(refused(&mut ash, with_file).await.len(), 1);
    assert!(s.ctx.db.history(general).await.unwrap().is_empty());
}

/// A timeout made while they're signing in waits until they're in, and then has them.
#[tokio::test]
async fn one_during_sign_in_has_them_too() {
    let s = server().await;
    s.ctx.config.write().unwrap().min_security_level = 0;
    let identity = fireside_identity::Identity::generate("ash").unwrap();
    let uid = identity.uid().to_string();
    let guard = s.ctx.role_lock.lock().await;
    let (_conn, _send, mut recv) = crate::owner::tests::knock(&s, &identity, None).await;
    let soon = Duration::from_secs(10);
    let known = async {
        while s.ctx.db.member(&uid).await.unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(soon, known).await.expect("they knocked");
    // The host does it, and the server notices while they wait for the lock.
    assert!(s.ctx.db.set_timeout(&uid, HOUR, "calm down", None, now()).await.unwrap().is_some());
    s.ctx.sync_timeouts(now()).await.unwrap();
    drop(guard);
    assert_eq!(told_signing_in(&mut recv).await.reason, "calm down");
    let sessions = s.ctx.hub.sessions_of(&uid);
    assert!(sessions.len() == 1 && s.ctx.hub.user(sessions[0].session).unwrap().voice.server_mute);
}

/// What someone who's timed out is told as they come in.
async fn told_signing_in(recv: &mut quinn::RecvStream) -> OwnTimeout {
    let told = async {
        loop {
            match fireside_proto::read_frame::<_, ServerMsg>(recv).await.unwrap() {
                ServerMsg::TimedOut(own) => return own.unwrap(),
                ServerMsg::Rejected(why) => panic!("{why:?}"),
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), told).await.expect("they're told as they come in")
}

/// Signing in with another name doesn't show it to anyone until it's over.
#[tokio::test]
async fn signing_in_again_keeps_the_name_they_had() {
    let s = server().await;
    s.ctx.config.write().unwrap().min_security_level = 0;
    let identity = fireside_identity::Identity::generate("ash").unwrap();
    let uid = identity.uid().to_string();
    // Under their UID, as in every test.
    Device::connect(&s.ctx, &uid, false).await.disconnect();
    for timed_out in [true, false] {
        if timed_out {
            assert!(s.ctx.db.set_timeout(&uid, HOUR, "calm down", None, now()).await.unwrap().is_some());
        } else {
            assert!(s.ctx.db.lift_timeout(&uid, None, now()).await.unwrap().is_some());
        }
        s.ctx.sync_timeouts(now()).await.unwrap();
        let (conn, _send, mut recv) = crate::owner::tests::knock(&s, &identity, None).await;
        if timed_out {
            told_signing_in(&mut recv).await;
        }
        let shown = async {
            loop {
                if let [session, ..] = s.ctx.hub.sessions_of(&uid).as_slice() {
                    return s.ctx.hub.user(session.session).unwrap().nickname;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let shown = tokio::time::timeout(Duration::from_secs(10), shown).await.expect("they're in");
        let name = if timed_out { uid.as_str() } else { "newcomer" };
        assert_eq!((shown.as_str(), s.ctx.db.member(&uid).await.unwrap().unwrap().nickname.as_str()), (name, name));
        drop(conn);
        for session in s.ctx.hub.sessions_of(&uid) {
            s.ctx.hub.remove(session.session);
        }
    }
}

/// Someone banned or kicked is still timed out if they come back.
#[tokio::test]
async fn a_kick_or_a_ban_leaves_it_running() {
    let s = server().await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let ash = Device::connect(&s.ctx, "ash", false).await;
    let general = channel(&s.ctx, ChannelKind::Text);
    done(&mut admin, time_out("ash", HOUR, "")).await;
    done(&mut admin, ClientMsg::Admin(AdminAction::Kick { session: ash.session(), reason: String::new() })).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    assert_eq!(refused(&mut ash, say(general, "hi")).await.len(), 1);
    done(&mut admin, ban("ash")).await;
    assert_eq!(refused(&mut admin, time_out("ash", 60, "")).await, ["ash is banned."]);
    done(&mut admin, unban("ash")).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    assert_eq!(refused(&mut ash, say(general, "hi")).await.len(), 1, "the rest of it");
    // Or it runs out while they're banned.
    done(&mut admin, ban("ash")).await;
    s.ctx.sync_timeouts(now() + 2 * i64::from(HOUR)).await.unwrap();
    done(&mut admin, unban("ash")).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    done(&mut ash, say(general, "hi")).await;
    use AuditKind::{Ban, Kick, TimedOut, TimeoutEnded, Unban};
    assert_eq!(kinds(&s.ctx).await, [Unban, TimeoutEnded, Ban, Unban, Ban, Kick, TimedOut]);
}

/// What they scheduled isn't posted meanwhile, or in a burst after: it stays in their list, marked.
#[tokio::test]
async fn scheduled_messages_that_come_due_stay_unposted() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    let general = channel(&s.ctx, ChannelKind::Text);
    for (body, after) in [("during", 600), ("after", 86_400)] {
        let (pings, role_pings) = (Vec::new(), Vec::new());
        let msg =
            ClientMsg::ScheduleText { channel: general, body: body.into(), pings, role_pings, send_at: now() + after };
        done(&mut ash, msg).await;
    }
    done(&mut brock, time_out("ash", HOUR, "")).await;
    let due = async |body: &str| {
        let sql = "UPDATE scheduled_messages SET send_at = ? WHERE body = ?";
        sqlx::query(sql).bind(now()).bind(body).execute(&s.ctx.db.pool).await.unwrap();
        crate::scheduled::post_due(&s.ctx).await.unwrap();
    };
    due("during").await;
    assert!(s.ctx.db.history(general).await.unwrap().is_empty());
    let list = ash.received().into_iter().rev().find_map(|m| match m {
        ServerMsg::ScheduledTexts(list) => Some(list),
        _ => None,
    });
    let failed: Vec<_> = list.unwrap().into_iter().map(|t| (t.body, t.failed)).collect();
    assert_eq!(failed, [("during".into(), Some(ScheduleFailure::TimedOut)), ("after".into(), None)]);
    done(&mut brock, lift("ash")).await;
    due("after").await;
    let posted: Vec<String> = s.ctx.db.history(general).await.unwrap().into_iter().map(|m| m.body).collect();
    assert_eq!(posted, ["after"]);
}

/// The last person who can use Administrator can't be timed out, nor can the others lose it while
/// that person is.
#[tokio::test]
async fn someone_can_always_act_as_administrator() {
    let s = server().await;
    let boss = role(&s.ctx, "Boss", Permissions::TIMEOUT_MEMBERS | Permissions::ASSIGN_ROLES).await;
    s.ctx.db.move_role(boss, 2).await.unwrap();
    s.ctx.reload_roles().await.unwrap();
    let mut boss = Device::with_roles(&s.ctx, "boss", &[boss]).await;
    Device::connect(&s.ctx, "admin", true).await.disconnect();
    let why = refused(&mut boss, time_out("admin", HOUR, "")).await;
    assert!(why.len() == 1 && why[0].starts_with("That would leave nobody"), "{why:?}");
    Device::connect(&s.ctx, "second", true).await.disconnect();
    done(&mut boss, time_out("admin", HOUR, "")).await;
    assert_eq!(refused(&mut boss, time_out("second", HOUR, "")).await.len(), 1);
    let take = AdminAction::SetMemberRole { uid: "second".into(), role: ADMIN_ROLE, granted: false };
    assert_eq!(refused(&mut boss, ClientMsg::Admin(take.clone())).await.len(), 1);
    done(&mut boss, lift("admin")).await;
    done(&mut boss, ClientMsg::Admin(take)).await;
}

/// An administrator whose time is up can act again, also if nothing has noticed yet.
#[tokio::test]
async fn one_that_has_run_out_doesnt_keep_an_administrator_from_counting() {
    let s = server().await;
    let boss = role(&s.ctx, "Boss", Permissions::TIMEOUT_MEMBERS | Permissions::BAN_MEMBERS).await;
    let above = role(&s.ctx, "Above", Permissions::ASSIGN_ROLES).await;
    for (role, place) in [(boss, 2), (above, 3)] {
        s.ctx.db.move_role(role, place).await.unwrap();
    }
    s.ctx.reload_roles().await.unwrap();
    let mut boss = Device::with_roles(&s.ctx, "boss", &[boss, above]).await;
    for name in ["admin", "second"] {
        Device::connect(&s.ctx, name, true).await.disconnect();
    }
    let take = AdminAction::SetMemberRole { uid: "second".into(), role: ADMIN_ROLE, granted: false };
    for action in [time_out("second", HOUR, ""), ban("second"), ClientMsg::Admin(take)] {
        done(&mut boss, time_out("admin", HOUR, "")).await;
        sqlx::query("UPDATE timeouts SET until = ? WHERE uid = 'admin'")
            .bind(now())
            .execute(&s.ctx.db.pool)
            .await
            .unwrap();
        done(&mut boss, action.clone()).await;
        match action {
            ClientMsg::Admin(AdminAction::TimeOut { .. }) => done(&mut boss, lift("second")).await,
            ClientMsg::Admin(AdminAction::BanMember { .. }) => done(&mut boss, unban("second")).await,
            _ => {}
        }
    }
}

/// The host's command line changes the database next to a running server, which notices.
#[tokio::test]
async fn what_the_host_does_is_noticed_and_told() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    Device::connect(&s.ctx, "owner", false).await.disconnect();
    s.ctx.db.set_owner(Some("owner")).await.unwrap();
    brock.received();
    ash.received();
    let general = channel(&s.ctx, ChannelKind::Text);
    // UIDs in tests aren't real ones, so what's behind the command is used directly.
    assert!(s.ctx.db.set_timeout("ash", HOUR, "host says", None, now()).await.unwrap().is_some());
    assert!(s.ctx.db.set_timeout("owner", HOUR, "", None, now()).await.unwrap().is_none(), "not even the host");
    s.ctx.sync_timeouts(now()).await.unwrap();
    assert_eq!(own(&mut ash).len(), 1);
    assert_eq!(refused(&mut ash, say(general, "hi")).await.len(), 1);
    let told = |msgs: Vec<ServerMsg>| -> Vec<Line> { logged(&msgs).iter().map(line).collect() };
    let msgs = brock.received();
    assert!(msgs.iter().any(|m| matches!(m, ServerMsg::TimeoutSet(t) if t.by.is_none())));
    let line = (AuditKind::TimedOut, "ash".into(), HOST.into(), "host says".into(), "0 > 3600".into());
    assert_eq!(told(msgs), [line]);
    // Whoever owns the server can't be timed out, so someone who is can't come to own it.
    let mut owner = Device::connect(&s.ctx, "owner", false).await;
    let transfer = ClientMsg::Admin(AdminAction::TransferOwnership { uid: "ash".into() });
    assert_eq!(refused(&mut owner, transfer).await, ["ash is timed out"]);
    owner.disconnect();

    assert!(s.ctx.db.lift_timeout("ash", None, now()).await.unwrap().is_some());
    s.ctx.sync_timeouts(now()).await.unwrap();
    done(&mut ash, say(general, "hi")).await;
    let lifted = told(brock.received());
    assert_eq!((lifted.len(), lifted[0].0, lifted[0].2.as_str()), (1, AuditKind::TimeoutLifted, HOST));
    let left = lifted[0].4.strip_prefix("3600 > 0, ").and_then(|l| l.strip_suffix(" left > 0"));
    let left: u32 = left.and_then(|l| l.parse().ok()).unwrap_or_else(|| panic!("{lifted:?}"));
    assert!((3500..=3600).contains(&left), "{left}");
    s.ctx.sync_timeouts(now()).await.unwrap();
    assert_eq!(told(brock.received()), [], "once");
}

/// What the host does about one whose time ran out while the server was off, or hasn't got to it:
/// it ended by itself, when it did.
#[tokio::test]
async fn the_hosts_commands_end_what_has_run_out_first() {
    use AuditKind::{TimedOut, TimeoutEnded};
    let s = server().await;
    let uid = fireside_identity::Identity::generate("ash").unwrap().uid().to_string();
    Device::connect(&s.ctx, &uid, false).await.disconnect();
    let (due, db) = (now() - 100, &s.ctx.db);
    let command = async |what: &str| match what {
        "list" => super::command(TimeoutAction::List, db).await,
        "lift" => super::command(TimeoutAction::Lift { uid: uid.clone() }, db).await,
        "set" => {
            let (uid, length, reason) = (uid.clone(), "2h".to_owned(), String::new());
            super::command(TimeoutAction::Set { uid, length, reason }, db).await
        }
        _ => crate::owner::command(crate::owner::OwnerAction::Set { uid: uid.clone(), in_advance: false }, db).await,
    };
    for what in ["list", "lift", "set", "owner set"] {
        let from = db.newest_audit_entry().await.unwrap();
        assert!(db.set_timeout(&uid, HOUR, "", None, due - i64::from(HOUR)).await.unwrap().is_some());
        assert_eq!(command(what).await.is_ok(), what != "lift", "{what}: there's nothing to lift");
        let mut entries = log(&s.ctx).await;
        entries.retain(|e| e.id > from);
        entries.reverse();
        let after = if what == "set" { &[TimedOut][..] } else { &[] };
        let kinds: Vec<_> = entries.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [&[TimedOut, TimeoutEnded], after].concat(), "{what}");
        assert_eq!(entries[1].at, due, "{what}: when its time was up");
        assert_eq!(db.timeouts(None, 9).await.unwrap().len(), after.len(), "{what}");
        db.lift_timeout(&uid, None, now()).await.unwrap();
    }
}

#[test]
fn lengths_are_read_like_people_write_them() {
    for (text, secs) in [
        ("30m", Some(1800)),
        ("2h", Some(7200)),
        ("1H30M", Some(5400)),
        ("3d", Some(3 * 86_400)),
        ("1w", Some(604_800)),
        ("90s", Some(90)),
        ("", None),
        ("0m", None),
        ("30", None),
        ("h", None),
        ("-1h", None),
        ("1y", None),
        ("99999999999h", None),
        ("4000000h4000000h", None),
    ] {
        assert_eq!(parse_length(text), secs, "{text}");
    }
}

/// Older apps can't show any of it: whoever is timed out is told in words, by the one message they
/// all show, and nobody gets what they'd skip as unknown.
#[tokio::test]
async fn older_clients_are_told_in_words() {
    for version in [fireside_proto::VOICE_CHAT_SINCE - 1, fireside_proto::timeouts::SINCE - 1] {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut old = Device::connect(&s.ctx, "old", true).await.speaking(version);
        let mut ash = Device::connect(&s.ctx, "ash", false).await.speaking(version);
        let general = channel(&s.ctx, ChannelKind::Text);
        old.received();
        ash.received();
        done(&mut admin, time_out("ash", 5400, "calm down")).await;
        let told = "You're timed out on this server for 1 hour 30 minutes. You can read and listen, but not take \
                    part. Reason: calm down";
        assert_eq!(errors(&ash.received()), [told]);
        assert_eq!(refused(&mut ash, say(general, "hi")).await.len(), 1);
        done(&mut admin, lift("ash")).await;
        assert_eq!(errors(&ash.received()), [OVER]);
        let heard = old.received();
        let log = logged(&heard);
        let mut heard = heard;
        heard.retain(|m| !matches!(m, ServerMsg::AuditLogged(_)));
        // The audit log is as it was: it says that something happened that they have to update for.
        assert_eq!(log.len(), if version < fireside_proto::audit::SINCE { 0 } else { 2 });
        let heard = format!("{heard:?}");
        assert!(!["Timeout", "TimedOut", "calm down"].iter().any(|w| heard.contains(w)), "{heard}");
    }
}

/// The audit log's own permission is what it takes, not that for timing out.
#[tokio::test]
async fn the_log_is_for_those_who_may_read_it() {
    let s = server().await;
    let timeouts = role(&s.ctx, "Timeouts", Permissions::TIMEOUT_MEMBERS).await;
    let reader = role(&s.ctx, "Readers", Permissions::VIEW_AUDIT_LOG).await;
    let mut brock = Device::with_roles(&s.ctx, "brock", &[timeouts]).await;
    let mut reader = Device::with_roles(&s.ctx, "reader", &[reader]).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    for device in [&mut brock, &mut reader, &mut ash] {
        device.received();
    }
    brock.send(time_out("ash", HOUR, "calm down")).await;
    brock.send(lift("ash")).await;
    s.ctx.db.set_timeout("ash", 60, "", None, now()).await.unwrap();
    s.ctx.sync_timeouts(now()).await.unwrap();
    s.ctx.sync_timeouts(now() + 60).await.unwrap();
    let told = logged(&reader.received());
    let mut stored = log(&s.ctx).await;
    stored.reverse();
    assert_eq!(told, stored, "each once, in order, as it's stored");
    use AuditKind::{TimedOut, TimeoutEnded, TimeoutLifted};
    let all: Vec<_> = told.iter().map(|e| (e.kind, e.by.name.as_str())).collect();
    assert_eq!(all, [(TimedOut, "brock"), (TimeoutLifted, "brock"), (TimedOut, HOST), (TimeoutEnded, SERVER)]);
    assert_eq!((logged(&brock.received()), logged(&ash.received())), (vec![], vec![]));
    // With the kicks and bans.
    reader.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::Members }).await;
    let page = reader.received();
    assert!(matches!(&page[..], [ServerMsg::AuditLog { entries, .. }] if entries.len() == 4), "{page:?}");
    reader.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::Channels }).await;
    assert!(matches!(&reader.received()[..], [ServerMsg::AuditLog { entries, .. }] if entries.is_empty()));
}

/// The host's command and the server come to the same one at once, from two processes: whoever ends
/// it logs it, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_host_and_the_server_end_it_at_once() {
    let s = server().await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    Device::connect(&s.ctx, "ash", false).await.disconnect();
    // Its own connections, as the command has.
    let host = Db::open(&s.path).await.unwrap();
    for round in 0..60 {
        done(&mut admin, time_out("ash", HOUR, "")).await;
        let from = s.ctx.db.newest_audit_entry().await.unwrap();
        let at = if round % 2 == 0 { now() } else { now() + i64::from(HOUR) };
        let server = async {
            let _guard = s.ctx.role_lock.lock().await;
            s.ctx.sync_timeouts(at).await.unwrap();
        };
        let hosts = async {
            host.end_timeouts(at).await.unwrap();
            host.lift_timeout("ash", None, at).await.unwrap()
        };
        let by_admin = admin.send(lift("ash"));
        tokio::join!(server, hosts, by_admin);
        s.ctx.sync_timeouts(at).await.unwrap();
        let mut ends = log(&s.ctx).await;
        ends.retain(|e| e.id > from);
        assert_eq!(ends.len(), 1, "round {round}: {ends:?}");
        assert!(ends[0].kind != AuditKind::TimedOut && !s.ctx.timeouts.is("ash"));
        let told: Vec<_> = logged(&admin.received()).into_iter().filter(|e| e.id > from).collect();
        assert_eq!(told, ends, "round {round}: told of once");
    }
}

/// However many there are at once, everyone hears of each, in the order it happened, and only of
/// those they haven't been told of.
#[tokio::test]
async fn a_great_many_at_once_are_all_told_of() {
    let mut s = server().await;
    let host = async |s: &Server, n: i64| {
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)
             INSERT INTO audit_log (at, by_uid, by_nickname, kind, target_id, target_name, reason, changes)
             SELECT i, '', 'The server''s host', 'timeout', 'a', 'a', '', '[]' FROM n",
        )
        .bind(n)
        .execute(&s.ctx.db.pool)
        .await
        .unwrap();
    };
    // From before it started: they're in the pages people ask for.
    host(&s, 5).await;
    s.restart().await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    s.ctx.sync_timeouts(now()).await.unwrap();
    assert_eq!(logged(&admin.received()), []);
    host(&s, 1201).await;
    // One with somebody behind it, which is told of as it happens.
    admin.send(ClientMsg::Admin(AdminAction::CreateCategory { name: "Play".into() })).await;
    s.ctx.sync_timeouts(now()).await.unwrap();
    s.ctx.sync_timeouts(now()).await.unwrap();
    let ids: Vec<_> = logged(&admin.received()).iter().map(|e| (e.id, e.by.id.is_empty())).collect();
    let hosts: Vec<i64> = ids.iter().filter(|(_, host)| *host).map(|(id, _)| *id).collect();
    assert_eq!(hosts, (6..=1206).collect::<Vec<_>>());
    assert_eq!(ids.iter().filter(|(_, host)| !host).count(), 1);
}

/// What isn't done leaves nothing in the audit log.
#[tokio::test]
async fn nothing_is_logged_that_didnt_happen() {
    let s = server().await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let _second = Device::connect(&s.ctx, "ash", false).await;
    done(&mut admin, time_out("ash", HOUR, "")).await;
    let newest = s.ctx.db.newest_audit_entry().await.unwrap();
    // Neither, when only the change fails.
    for on in ["INSERT", "UPDATE", "DELETE"] {
        let fails = format!("CREATE TRIGGER no_{on} BEFORE {on} ON timeouts BEGIN SELECT RAISE(ABORT, 'no'); END");
        sqlx::query(sqlx::AssertSqlSafe(fails)).execute(&s.ctx.db.pool).await.unwrap();
    }
    let before = s.ctx.db.active_timeouts().await.unwrap();
    assert!(s.ctx.db.set_timeout("ash", 60, "", None, now()).await.is_err());
    assert!(s.ctx.db.lift_timeout("ash", None, now()).await.is_err());
    assert!(s.ctx.db.end_timeouts(now() + 86_400).await.is_err());
    assert_eq!(s.ctx.db.active_timeouts().await.unwrap(), before);
    for on in ["INSERT", "UPDATE", "DELETE"] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP TRIGGER no_{on}"))).execute(&s.ctx.db.pool).await.unwrap();
    }
    s.ctx.db.ban("ash", "").await.unwrap();
    assert!(s.ctx.db.set_timeout("ash", 60, "", None, now()).await.unwrap().is_none());
    assert!(s.ctx.db.lift_timeout("admin", None, now()).await.unwrap().is_none());
    s.ctx.db.end_timeouts(now()).await.unwrap();
    assert_eq!(s.ctx.db.newest_audit_entry().await.unwrap(), newest);
    // If it goes wrong in between, as when the server is killed, there's neither.
    sqlx::query("CREATE TRIGGER gone BEFORE INSERT ON audit_log BEGIN SELECT RAISE(ROLLBACK, 'gone'); END")
        .execute(&s.ctx.db.pool)
        .await
        .unwrap();
    assert!(s.ctx.db.lift_timeout("ash", None, now()).await.is_err());
    assert_eq!(s.ctx.db.active_timeouts().await.unwrap(), before);
}

/// As with everything else that's logged: a timeout starts, is ended and runs out all the same, and
/// nobody hears of an entry there isn't.
#[tokio::test]
async fn a_log_that_cant_be_written_stops_no_timeout() {
    let s = server().await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    sqlx::query("DROP TABLE audit_log").execute(&s.ctx.db.pool).await.unwrap();
    let general = channel(&s.ctx, ChannelKind::Text);
    for end_early in [true, false] {
        admin.send(time_out("ash", HOUR, "")).await;
        assert_eq!(refused(&mut ash, say(general, "sneaky")).await.len(), 1);
        if end_early {
            admin.send(lift("ash")).await;
        } else {
            s.ctx.sync_timeouts(now() + 7200).await.unwrap();
        }
        done(&mut ash, say(general, "back")).await;
    }
    let msgs = admin.received();
    assert_eq!((errors(&msgs), logged(&msgs)), (Vec::new(), Vec::new()));
}

/// `ash` says something AutoMod holds. Returns its id.
async fn held(ash: &mut Device, general: ChannelId, body: &str) -> i64 {
    ash.received();
    ash.send(say(general, body)).await;
    let held = ash.received().into_iter().find_map(|m| if let ServerMsg::MessageHeld(h) = m { Some(h) } else { None });
    held.expect("it's held").message.id
}

/// The list of held messages `device` gets.
async fn waiting(device: &mut Device) -> Vec<i64> {
    device.received();
    device.send(ClientMsg::FetchHeld).await;
    match device.received().pop() {
        Some(ServerMsg::HeldMessages(list)) => list.iter().map(|h: &HeldMessage| h.message.id).collect(),
        other => panic!("{other:?}"),
    }
}

/// What was waiting before stays, for moderators to decide on. Someone who's timed out decides
/// nothing, not about their own either, and a moderator among them hears of nobody else's.
#[tokio::test]
async fn held_messages_wait_for_someone_who_isnt_timed_out() {
    let s = server().await;
    let general = channel(&s.ctx, ChannelKind::Text);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mods = role(&s.ctx, "Mods", Permissions::DELETE_MESSAGES).await;
    let mut brock = Device::with_roles(&s.ctx, "brock", &[mods]).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let mut misty = Device::connect(&s.ctx, "misty", false).await;
    let words = AdminAction::ChangeAutomodWords { add: vec!["bad".into()], remove: Vec::new() };
    done(&mut admin, ClientMsg::Admin(words)).await;
    let (first, second) = (held(&mut ash, general, "bad one").await, held(&mut ash, general, "bad two").await);
    done(&mut admin, time_out("ash", HOUR, "")).await;
    done(&mut admin, time_out("brock", HOUR, "")).await;

    let review = |message, approve| ClientMsg::ReviewHeld { message, approve };
    let known = ["You're timed out for another 1 hour, so you can't do that."];
    for device in [&mut ash, &mut brock] {
        for approve in [true, false] {
            assert_eq!(refused(device, review(first, approve)).await, known);
        }
    }
    assert_eq!(waiting(&mut ash).await, [first, second], "they can still see what's theirs");
    assert_eq!(waiting(&mut brock).await, [0; 0]);
    let third = held(&mut misty, general, "bad three").await;
    done(&mut admin, review(third, false)).await;
    assert_eq!(brock.received(), []);

    // Written before it started, so it may go in. Its author hears, and everyone gets it.
    misty.received();
    ash.received();
    done(&mut admin, review(first, true)).await;
    assert_eq!(texts(&misty.received()), ["bad one"]);
    assert!(ash.received().iter().any(|m| matches!(m, ServerMsg::HeldReviewed(r) if r.message == first)));
    done(&mut admin, review(second, false)).await;
    assert_eq!(waiting(&mut admin).await, [0; 0]);

    // Over, they're back to what they could do.
    done(&mut admin, lift("brock")).await;
    done(&mut admin, lift("ash")).await;
    let fourth = held(&mut ash, general, "bad four").await;
    assert_eq!(waiting(&mut brock).await, [fourth]);
    done(&mut ash, review(fourth, false)).await;
}

/// A scheduled message with a listed word comes due while they're timed out: it stays in their list,
/// marked, and nothing goes to the moderators. One that was held in time can still be approved.
#[tokio::test]
async fn a_scheduled_message_isnt_held_for_someone_timed_out() {
    let s = server().await;
    let general = channel(&s.ctx, ChannelKind::Text);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let words = AdminAction::ChangeAutomodWords { add: vec!["bad".into()], remove: Vec::new() };
    done(&mut admin, ClientMsg::Admin(words)).await;
    let due = async |body: &str| {
        let sql = "UPDATE scheduled_messages SET send_at = ? WHERE body = ?";
        sqlx::query(sql).bind(now()).bind(body).execute(&s.ctx.db.pool).await.unwrap();
        crate::scheduled::post_due(&s.ctx).await.unwrap();
    };
    for body in ["bad before", "bad during"] {
        let (pings, role_pings, send_at) = (Vec::new(), Vec::new(), now() + 600);
        done(&mut ash, ClientMsg::ScheduleText { channel: general, body: body.into(), pings, role_pings, send_at })
            .await;
    }
    due("bad before").await;
    let before = waiting(&mut admin).await;
    assert_eq!(before.len(), 1);
    done(&mut admin, time_out("ash", HOUR, "")).await;
    ash.received();
    due("bad during").await;
    assert_eq!(waiting(&mut admin).await, before);
    let list = ash.received().into_iter().rev().find_map(|m| match m {
        ServerMsg::ScheduledTexts(list) => Some(list),
        _ => None,
    });
    let failed: Vec<_> = list.unwrap().into_iter().map(|t| (t.body, t.failed)).collect();
    assert_eq!(failed, [("bad during".into(), Some(ScheduleFailure::TimedOut))]);
    done(&mut admin, ClientMsg::ReviewHeld { message: before[0], approve: true }).await;
    assert_eq!(s.ctx.db.history(general).await.unwrap().len(), 1);
}

/// The preview of a picture they'd uploaded is refused like any file, from its first piece to its
/// last.
#[tokio::test]
async fn a_picture_s_preview_stops_too() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    let general = channel(&s.ctx, ChannelKind::Text);
    let start = |n: u8, size: u64, of: Option<u8>| ClientMsg::StartUpload {
        id: AttachmentId([n; 16]),
        target: UploadTarget::Channel(general),
        name: "a.png".into(),
        media_type: "image/png".into(),
        size,
        preview_of: of.map(|of| AttachmentId([of; 16])),
    };
    let chunk = |n: u8| ClientMsg::UploadChunk { id: AttachmentId([n; 16]), data: vec![1; 3] };
    for n in [1, 2] {
        ash.send(start(n, 3, None)).await;
        ash.send(chunk(n)).await;
    }
    ash.received();
    ash.send(start(11, 3, Some(1))).await;
    assert!(!format!("{:?}", ash.received()).contains("Refused"));
    done(&mut brock, time_out("ash", HOUR, "")).await;
    for msg in [chunk(11), start(12, 3, Some(2))] {
        ash.received();
        ash.send(msg).await;
        let answer = ash.received();
        let why = "You're timed out for another 1 hour, so you can't do that.";
        assert!(matches!(&answer[..], [ServerMsg::UploadRefused { reason, .. }] if reason == why), "{answer:?}");
    }
    let (previews,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM attachment_previews").fetch_one(&s.ctx.db.pool).await.unwrap();
    assert_eq!(previews, 0);
}

/// However fast they go from call to call, they're muted in each, and what they shared before it
/// started is over in all of them.
#[tokio::test]
async fn switching_channels_quickly_doesnt_get_them_heard() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    let lounge = channel(&s.ctx, ChannelKind::Voice);
    let den = crate::conn::tests::new_channel(&s.ctx, "Den", ChannelKind::Voice).await;
    ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
    s.ctx.video.start_unlinked(&s.ctx, (ash.session(), 0), SHARE).unwrap();
    brock.send(time_out("ash", HOUR, "")).await;
    for channel in [den, lounge, den, den, lounge] {
        ash.send(ClientMsg::JoinVoice { channel }).await;
        ash.send(ClientMsg::StartVideo { stream: 0, request: SHARE }).await;
        let me = s.ctx.hub.user(ash.session()).unwrap();
        assert!(me.voice_channel == Some(channel) && me.voice.server_mute);
        assert!(s.ctx.video.streams().is_empty());
    }
}

/// Only the one who shares is told who's watching. Someone who's timed out can watch, and is told of.
#[tokio::test]
async fn watching_while_timed_out_is_told_to_the_sharer() {
    let s = server().await;
    let (mut brock, mut ash) = mod_and_ash(&s).await;
    let lounge = channel(&s.ctx, ChannelKind::Voice);
    for device in [&mut brock, &mut ash] {
        device.send(ClientMsg::JoinVoice { channel: lounge }).await;
    }
    let key = (brock.session(), 0);
    s.ctx.video.start_unlinked(&s.ctx, key, SHARE).unwrap();
    done(&mut brock, time_out("ash", HOUR, "")).await;
    ash.received();
    s.ctx.video.watch_unlinked(&s.ctx, ash.session(), key).unwrap();
    let viewers = brock.received().into_iter().rev().find_map(|m| match m {
        ServerMsg::VideoStreams(list) => Some(list[0].viewers.clone()),
        _ => None,
    });
    assert_eq!(viewers.unwrap(), [ash.session()]);
    assert_eq!(s.ctx.video.heard_by(&s.ctx, key), [ash.session()]);
    assert_eq!(ash.received(), []);
}

/// Their name, picture and profile stay as people know them, also for a new connection.
#[tokio::test]
async fn pruning_and_signing_in_leave_them_as_they_are() {
    let s = server().await;
    let (mut brock, ash) = mod_and_ash(&s).await;
    ash.disconnect();
    done(&mut brock, time_out("ash", HOUR, "")).await;
    s.ctx.db.upsert_user("ash", &[0; 32], "disguise", 8).await.unwrap();
    assert_eq!(s.ctx.db.known_user("ash").await.unwrap().unwrap().nickname, "ash");
    // Pruned, they'd come back with a clean slate.
    sqlx::query("UPDATE users SET last_seen = 1").execute(&s.ctx.db.pool).await.unwrap();
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    done(&mut admin, ClientMsg::Admin(AdminAction::PruneMembers { days: 30, include_roles: true, dry_run: false }))
        .await;
    assert!(s.ctx.db.member("ash").await.unwrap().is_some());
    done(&mut brock, lift("ash")).await;
    s.ctx.db.upsert_user("ash", &[0; 32], "disguise", 8).await.unwrap();
    assert_eq!(s.ctx.db.known_user("ash").await.unwrap().unwrap().nickname, "disguise");
}
