//! Webhooks over real HTTP to the site, and commands answered by a small app on this machine.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use fireside_proto::integration::{AppSetup, CommandInfo};
use fireside_proto::{AdminAction, ClientMsg, MAX_TEXT_LEN, Overwrite, Reply, RoleId, SearchQuery};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use super::*;
use crate::conn::tests::{Device, Logged, Server, general, server, slow_mode};

// ---------------------------------------------------------------------------------------------
// Helpers

/// Serves the site on a free port, and returns it.
fn serve(s: &Server) -> u16 {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    s.ctx
        .update_config(|c| {
            c.web.enabled = true;
            c.web.domain = "localhost".into();
            c.web.http_bind = SocketAddr::from(([127, 0, 0, 1], port));
        })
        .unwrap();
    let certs = crate::web::certs::WebCerts::start("localhost").unwrap();
    crate::web::site::spawn(&certs, s.ctx.clone(), String::new()).unwrap();
    port
}

/// Sends a whole request and returns the status, the headers and the body.
async fn http(port: u16, head: &str, body: &[u8]) -> (u16, String, String) {
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let head = format!("{head}\r\nHost: localhost\r\nConnection: close\r\n");
    tcp.write_all(format!("{head}Content-Length: {}\r\n\r\n", body.len()).as_bytes()).await.unwrap();
    // It may answer and hang up before reading all of this.
    let _ = tcp.write_all(body).await;
    let mut reply = Vec::new();
    let _ = tcp.read_to_end(&mut reply).await;
    let reply = String::from_utf8(reply).unwrap();
    let (head, body) = reply.split_once("\r\n\r\n").expect("a reply");
    (head.split(' ').nth(1).unwrap().parse().unwrap(), head.to_lowercase(), body.to_owned())
}

const JSON: &str = "Content-Type: application/json";

/// POSTs `text` to a webhook's URL, and returns the status.
async fn say(port: u16, url: &str, text: &str) -> u16 {
    let body = serde_json::json!({ "text": text }).to_string();
    http(port, &format!("POST {} HTTP/1.1\r\n{JSON}", path(url)), body.as_bytes()).await.0
}

fn path(url: &str) -> &str {
    &url[url.find("/api/").expect("a webhook URL")..]
}

/// A text channel only people with `role` can see.
async fn hidden_channel(ctx: &Ctx, role: RoleId) -> ChannelId {
    let id = ctx.db.create_channel("ops", ChannelKind::Text, None).await.unwrap();
    let view = Permissions::VIEW_CHANNELS;
    for o in [
        Overwrite { role: fireside_proto::EVERYONE_ROLE, allow: Permissions::NONE, deny: view },
        Overwrite { role, allow: view, deny: Permissions::NONE },
    ] {
        ctx.db.set_overwrite(id, o).await.unwrap();
    }
    ctx.channels_changed(None).await.unwrap();
    id
}

/// A role that may set up webhooks.
async fn manager_role(ctx: &Ctx) -> RoleId {
    let role = ctx.db.create_role("Bots", None, Permissions::MANAGE_WEBHOOKS, false, false).await.unwrap();
    ctx.reload_roles().await.unwrap();
    role
}

async fn set_role(admin: &mut Device, uid: &str, role: RoleId, granted: bool) {
    admin.send(ClientMsg::Admin(AdminAction::SetMemberRole { uid: uid.into(), role, granted })).await;
}

fn integration(action: IntegrationAction) -> ClientMsg {
    ClientMsg::Admin(AdminAction::Integration { id: 5, action })
}

fn create(channel: ChannelId, name: &str) -> ClientMsg {
    integration(IntegrationAction::CreateWebhook { channel, name: name.into(), avatar: None })
}

fn secrets(msgs: &[ServerMsg]) -> Vec<(SecretFor, String)> {
    msgs.iter()
        .filter_map(|m| match m {
            ServerMsg::IntegrationDone { secret: Some((of, secret)), .. } => Some((*of, secret.0.clone())),
            _ => None,
        })
        .collect()
}

fn errors(msgs: &[ServerMsg]) -> Vec<String> {
    msgs.iter()
        .filter_map(|m| match m {
            ServerMsg::Error { message } => Some(message.clone()),
            ServerMsg::IntegrationDone { error, .. } => error.clone(),
            _ => None,
        })
        .collect()
}

fn texts(msgs: &[ServerMsg]) -> Vec<TextMessage> {
    msgs.iter()
        .filter_map(|m| match m {
            ServerMsg::Text(m) => Some(m.clone()),
            _ => None,
        })
        .collect()
}

fn listed(msgs: &[ServerMsg]) -> Listing {
    let last = msgs.iter().rev().find_map(|m| match m {
        ServerMsg::Integrations(list) => Some(list.clone()),
        _ => None,
    });
    last.expect("the list")
}

/// Makes a webhook and returns its id and URL.
async fn made(d: &mut Device, channel: ChannelId, name: &str) -> (WebhookId, String) {
    d.received();
    d.send(create(channel, name)).await;
    let msgs = d.received();
    match secrets(&msgs).pop() {
        Some((SecretFor::Webhook(id), url)) => (id, url),
        _ => panic!("no webhook: {:?}", errors(&msgs)),
    }
}

/// Everything the device hears until `done`, for what happens off to one side.
async fn until(d: &mut Device, done: impl Fn(&ServerMsg) -> bool) -> Vec<ServerMsg> {
    let mut msgs = Vec::new();
    for _ in 0..1000 {
        msgs.extend(d.received());
        if msgs.iter().any(&done) {
            return msgs;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never came: {msgs:?}");
}

// ---------------------------------------------------------------------------------------------
// Webhooks

#[tokio::test]
async fn a_webhook_posts_until_its_url_is_replaced_or_it_is_deleted() {
    let s = server().await;
    let port = serve(&s);
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut other_admin = Device::connect(&s.ctx, "birch", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;

    let (id, url) = made(&mut admin, general, " CI bot ").await;
    assert!(url.starts_with(&format!("http://localhost:{port}/api/webhooks/{id}/")), "{url}");
    let secret = url.rsplit('/').next().unwrap();
    assert_eq!(secret.len(), 43, "32 random bytes");
    // Nobody else is told, not even by the list, and only its hash is stored.
    other_admin.send(ClientMsg::FetchIntegrations).await;
    let msgs = other_admin.received();
    assert!(!format!("{msgs:?}").contains(secret) && secrets(&msgs).is_empty());
    let list = listed(&msgs);
    assert_eq!((list.webhooks[0].name.as_str(), list.webhooks[0].last_used), ("CI bot", None));
    assert!(list.webhooks_available);
    let stored = s.ctx.db.webhook_secret_hash(id).await.unwrap().unwrap();
    assert_eq!(stored, Sha256::digest(secret).to_vec());

    ash.received();
    assert_eq!(say(port, &url, "  build 41 passed  ").await, 200);
    let got = texts(&ash.received());
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].channel, got[0].body.as_str()), (general, "build 41 passed"));
    assert_eq!(got[0].author_nickname, "CI bot");
    assert_eq!(author_kind(&got[0].author_uid), Some(AuthorKind::Webhook));
    admin.send(ClientMsg::FetchIntegrations).await;
    assert!(listed(&admin.received()).webhooks[0].last_used.is_some());

    // A new name keeps the URL; a new URL stops the old one at once.
    admin
        .send(integration(IntegrationAction::UpdateWebhook { webhook: id, name: "Builds".into(), avatar: None }))
        .await;
    assert!(secrets(&admin.received()).is_empty());
    assert_eq!(say(port, &url, "two").await, 200);
    assert_eq!(texts(&ash.received())[0].author_nickname, "Builds");
    admin.send(integration(IntegrationAction::RegenerateWebhook { webhook: id })).await;
    let (_, fresh) = secrets(&admin.received()).pop().unwrap();
    assert_eq!(say(port, &url, "three").await, 404);
    assert_eq!(say(port, &fresh, "four").await, 200);

    admin.send(integration(IntegrationAction::DeleteWebhook { webhook: id })).await;
    assert!(listed(&admin.received()).webhooks.is_empty());
    assert_eq!(say(port, &fresh, "five").await, 404);
    assert_eq!(texts(&ash.received()).iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), ["four"]);
    // Another webhook never gets its id, so never its old messages either.
    assert!(made(&mut admin, general, "Next").await.0 > id);
}

#[tokio::test]
async fn webhooks_outlast_a_restart_but_not_their_channel() {
    let mut s = server().await;
    let general = general(&s.ctx);
    let gone = s.ctx.db.create_channel("gone", ChannelKind::Text, None).await.unwrap();
    s.ctx.channels_changed(None).await.unwrap();
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    s.ctx.update_config(|c| c.web.domain = "chat.example.com".into()).unwrap();
    let (_, kept) = made(&mut admin, general, "Kept").await;
    assert!(kept.starts_with("https://chat.example.com/api/webhooks/"), "{kept}");
    let (_, lost) = made(&mut admin, gone, "Lost").await;

    s.restart().await;
    let port = serve(&s);
    // Its owner hasn't been back since.
    assert_eq!(say(port, &kept, "hi").await, 200);
    assert_eq!(say(port, &lost, "hi").await, 200);

    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    admin.send(ClientMsg::Admin(AdminAction::DeleteChannel { channel: gone })).await;
    assert_eq!(say(port, &lost, "hi").await, 404);
    assert_eq!(say(port, &kept, "hi").await, 200);
    admin.received();
    admin.send(ClientMsg::FetchIntegrations).await;
    let names: Vec<String> = listed(&admin.received()).webhooks.into_iter().map(|w| w.name).collect();
    assert_eq!(names, ["Kept"]);
}

#[tokio::test]
async fn setting_up_webhooks_takes_the_permission_and_sight_of_the_channel() {
    let s = server().await;
    let general = general(&s.ctx);
    let bots = manager_role(&s.ctx).await;
    let ops = hidden_channel(&s.ctx, bots).await;
    let voice = s.ctx.channels().iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;
    let secret = s.ctx.db.create_channel("admins", ChannelKind::Text, None).await.unwrap();
    let hide =
        Overwrite { role: fireside_proto::EVERYONE_ROLE, allow: Permissions::NONE, deny: Permissions::VIEW_CHANNELS };
    s.ctx.db.set_overwrite(secret, hide).await.unwrap();
    s.ctx.channels_changed(None).await.unwrap();

    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let mut misty = Device::with_roles(&s.ctx, "misty", &[bots]).await;

    // Without the permission: nothing, not even the list.
    ash.received();
    ash.send(create(general, "Mine")).await;
    ash.send(ClientMsg::FetchIntegrations).await;
    let msgs = ash.received();
    assert_eq!(errors(&msgs).len(), 2);
    assert!(secrets(&msgs).is_empty() && !msgs.iter().any(|m| matches!(m, ServerMsg::Integrations(_))));

    // With it, only in text channels they can see.
    made(&mut misty, ops, "Pager").await;
    let (theirs, _) = made(&mut admin, secret, "Audit").await;
    for channel in [secret, voice, 9999] {
        misty.received();
        misty.send(create(channel, "Nosy")).await;
        let msgs = misty.received();
        assert!(secrets(&msgs).is_empty());
        assert_eq!(errors(&msgs), ["that isn't a text channel you can see"]);
        let names: Vec<String> = listed(&msgs).webhooks.into_iter().map(|w| w.name).collect();
        assert_eq!(names, ["Pager"], "the hidden channel's isn't listed");
    }
    // Nor can they touch one there by guessing its id.
    for action in [
        IntegrationAction::RegenerateWebhook { webhook: theirs },
        IntegrationAction::DeleteWebhook { webhook: theirs },
        IntegrationAction::UpdateWebhook { webhook: theirs, name: "Mine".into(), avatar: None },
    ] {
        misty.send(integration(action)).await;
        let msgs = misty.received();
        assert_eq!(errors(&msgs), ["that webhook is gone"]);
        assert!(secrets(&msgs).is_empty());
    }
    assert!(s.ctx.db.webhook(theirs).await.unwrap().is_some());
}

#[tokio::test]
async fn a_webhook_is_paused_while_its_owner_couldnt_make_it() {
    let s = server().await;
    let port = serve(&s);
    let general = general(&s.ctx);
    let bots = manager_role(&s.ctx).await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut misty = Device::with_roles(&s.ctx, "misty", &[bots]).await;
    let (id, url) = made(&mut misty, general, "CI bot").await;
    // Being offline is no reason to stop.
    misty.disconnect();
    assert_eq!(say(port, &url, "one").await, 200);

    set_role(&mut admin, "misty", bots, false).await;
    let body = br#"{"text":"two"}"#;
    let (status, _, why) = http(port, &format!("POST {} HTTP/1.1\r\n{JSON}", path(&url)), body).await;
    assert_eq!(status, 403);
    assert!(why.contains("no longer has the Manage webhooks permission"), "{why}");
    admin.received();
    admin.send(ClientMsg::FetchIntegrations).await;
    assert!(listed(&admin.received()).webhooks[0].paused.is_some());
    // Back when they are.
    set_role(&mut admin, "misty", bots, true).await;
    assert_eq!(say(port, &url, "three").await, 200);

    // The same if the channel is hidden from them.
    let hide =
        Overwrite { role: fireside_proto::EVERYONE_ROLE, allow: Permissions::NONE, deny: Permissions::VIEW_CHANNELS };
    s.ctx.db.set_overwrite(general, hide).await.unwrap();
    s.ctx.channels_changed(None).await.unwrap();
    assert_eq!(say(port, &url, "four").await, 403);
    // Someone else takes it on by giving it a new URL, and the old one is no use to anyone.
    admin.received();
    admin.send(integration(IntegrationAction::RegenerateWebhook { webhook: id })).await;
    let msgs = admin.received();
    let (_, fresh) = secrets(&msgs).pop().unwrap();
    assert_eq!((listed(&msgs).webhooks[0].owner_uid.as_str(), &listed(&msgs).webhooks[0].paused), ("admin", &None));
    assert_eq!(say(port, &fresh, "five").await, 200);
    assert_eq!(say(port, &url, "six").await, 404);

    sqlx::query("DELETE FROM users WHERE uid = 'admin'").execute(&s.ctx.db.pool).await.unwrap();
    assert_eq!(say(port, &fresh, "seven").await, 403);
}

#[tokio::test]
async fn a_webhooks_picture_is_uploaded_first_and_everyone_who_sees_it_learns_of_it() {
    let s = server().await;
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    // A GIF of one pixel.
    let picture = b"GIF89a\x01\0\x01\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x01\0\0;".to_vec();
    let hash = fireside_proto::image::validate(&picture).unwrap();
    admin.received();
    let action = IntegrationAction::CreateWebhook { channel: general, name: "CI".into(), avatar: Some(hash) };
    admin.send(integration(action)).await;
    let msgs = admin.received();
    assert!(msgs.iter().any(|m| matches!(m, ServerMsg::NeedImage { hash: h } if *h == hash)), "{msgs:?}");
    assert!(secrets(&msgs).is_empty());
    ash.received();
    admin.send(ClientMsg::UploadImage { bytes: picture.clone() }).await;
    let msgs = admin.received();
    let [(SecretFor::Webhook(id), _)] = secrets(&msgs)[..] else { panic!("no webhook: {msgs:?}") };
    assert_eq!(listed(&msgs).webhooks[0].avatar, Some(hash));
    let told = ash.received().into_iter().find_map(|m| match m {
        ServerMsg::Available(a) => Some(a.avatars),
        _ => None,
    });
    assert_eq!(told, Some(vec![(AuthorKind::Webhook.uid(id), hash)]));
    ash.send(ClientMsg::FetchImage { hash }).await;
    let got = ash.received();
    assert!(matches!(&got[..], [ServerMsg::Image { hash: h, bytes }] if *h == hash && *bytes == picture), "{got:?}");
}

/// The answers to changes, in order: which change, and whether it was made.
fn answers(d: &mut Device) -> Vec<(u32, bool)> {
    d.received()
        .iter()
        .filter_map(|m| match m {
            ServerMsg::IntegrationDone { id, error, .. } => Some((*id, error.is_none())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn every_change_is_answered_by_its_own_id() {
    let s = server().await;
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let change = |id, name: &str, avatar| {
        let action = IntegrationAction::CreateWebhook { channel: general, name: name.into(), avatar };
        ClientMsg::Admin(AdminAction::Integration { id, action })
    };
    admin.send(change(1, "CI", None)).await;
    admin.send(ClientMsg::FetchIntegrations).await;
    admin.send(change(2, "admin", None)).await;
    assert_eq!(answers(&mut admin), [(1, true), (2, false)]);
    ash.send(change(3, "Mine", Some([1; 32]))).await;
    assert_eq!(answers(&mut ash), [(3, false)], "refused without asking for the picture");

    // One waiting for a picture that turns out to be no good, or that never comes.
    admin.send(change(4, "Pager", Some([1; 32]))).await;
    assert_eq!(answers(&mut admin), []);
    admin.send(ClientMsg::UploadImage { bytes: b"not a picture".to_vec() }).await;
    assert_eq!(answers(&mut admin), [(4, false)]);
    for id in 10..100 {
        admin.send(change(id, "Pager", Some([1; 32]))).await;
    }
    assert_eq!(answers(&mut admin).first(), Some(&(10, false)));
}

#[tokio::test]
async fn a_message_is_only_ever_posted_once() {
    let s = server().await;
    let port = serve(&s);
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let (_, url) = made(&mut admin, general, "CI").await;
    let broken = "CREATE TRIGGER broken BEFORE UPDATE OF last_used ON webhooks BEGIN SELECT RAISE(ABORT, 'full'); END";
    sqlx::query(broken).execute(&s.ctx.db.pool).await.unwrap();
    assert_eq!(say(port, &url, "build 41 passed").await, 200, "or it would be sent again");
    assert_eq!(texts(&admin.received()).len(), 1);

    // Nor is a command refused because of what's kept about it.
    let (address, _got) = app(|| reply(200, r#"{"text":"4"}"#)).await;
    allow(&s.ctx, &[address]);
    let (id, _) = added(&mut admin, setup(&[general], &format!("http://{address}/"), &["roll"])).await;
    sqlx::query("DROP TABLE last_commands").execute(&s.ctx.db.pool).await.unwrap();
    assert_eq!(ran(&mut admin, run(general, id, "roll", "")).await.1, None);
}

#[tokio::test]
async fn everyone_hears_when_the_last_webhook_goes_with_its_channel() {
    let s = server().await;
    let gone = s.ctx.db.create_channel("gone", ChannelKind::Text, None).await.unwrap();
    s.ctx.channels_changed(None).await.unwrap();
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut other_admin = Device::connect(&s.ctx, "birch", true).await;
    made(&mut admin, gone, "CI").await;
    other_admin.received();
    admin.send(ClientMsg::Admin(AdminAction::DeleteChannel { channel: gone })).await;
    // It's what has them ask for the list again.
    let told = other_admin.received();
    assert!(told.contains(&ServerMsg::Available(Available::default())), "{told:?}");
}

#[tokio::test]
async fn a_webhook_cant_take_a_members_or_a_roles_name() {
    let s = server().await;
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    s.ctx.db.upsert_user("offline", &[0; 32], "Old Rowan", 8).await.unwrap();
    manager_role(&s.ctx).await;
    let long = "x".repeat(MAX_NICKNAME_CHARS + 1);
    for name in
        ["admin", " ADMIN ", "a.d.m.i.n", "old rowan", "OldRowan", "Bots", "everyone", "@here", "", "a\nb", &long]
    {
        admin.received();
        admin.send(create(general, name)).await;
        let msgs = admin.received();
        assert!(secrets(&msgs).is_empty() && errors(&msgs).len() == 1, "{name:?}");
    }
    let (id, _) = made(&mut admin, general, "Rowan's CI").await;
    admin.send(integration(IntegrationAction::UpdateWebhook { webhook: id, name: "admin".into(), avatar: None })).await;
    assert_eq!(errors(&admin.received()).len(), 1);
    assert_eq!(s.ctx.db.webhook(id).await.unwrap().unwrap().name, "Rowan's CI");
}

#[tokio::test]
async fn webhook_messages_ping_nobody() {
    let s = server().await;
    let port = serve(&s);
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    s.ctx.db.create_role("Crew", None, Permissions::NONE, false, true).await.unwrap();
    s.ctx.reload_roles().await.unwrap();
    let (_, url) = made(&mut admin, general, "CI bot").await;
    ash.received();
    assert_eq!(say(port, &url, "@everyone @here @ash @Crew it's down").await, 200);
    let stored = s.ctx.db.history(general).await.unwrap().pop().unwrap();
    for m in [texts(&ash.received()).pop().unwrap(), stored.clone()] {
        assert_eq!(m.body, "@everyone @here @ash @Crew it's down");
        assert!(m.pings.is_empty() && m.mass.is_none() && m.role_pings.is_empty());
    }
    // And answering one has nobody to ping.
    ash.send(ClientMsg::SendText {
        channel: general,
        body: "on it".into(),
        pings: vec![stored.author_uid.clone()],
        role_pings: Vec::new(),
        reply_to: Some(stored.id),
        attachments: Vec::new(),
    })
    .await;
    assert!(texts(&ash.received()).pop().unwrap().pings.is_empty());
}

#[tokio::test]
async fn bad_requests_are_turned_away_and_the_url_isnt_logged() {
    let s = server().await;
    let port = serve(&s);
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let log = Logged::default();
    let _listening = log.listen();
    let (id, url) = made(&mut admin, general, "CI bot").await;
    let path = path(&url);
    s.ctx.update_config(|c| (c.webhooks.per_minute, c.webhooks.server_per_minute) = (600, 600)).unwrap();

    let (status, head, _) = http(port, &format!("GET {path} HTTP/1.1"), b"").await;
    assert_eq!(status, 405);
    assert!(head.contains("allow: post"));
    let post = |path: &str, kind: &str| format!("POST {path} HTTP/1.1\r\nContent-Type: {kind}");
    let hello = br#"{"text":"hello"}"#.as_slice();
    // Every way of not being a webhook looks the same.
    let wrong = format!("/api/webhooks/{id}/{}", "A".repeat(43));
    let nobody = format!("/api/webhooks/9999/{}", path.rsplit('/').next().unwrap());
    let mut answers = Vec::new();
    for p in [&wrong, &nobody, &format!("{path}x"), &format!("{path}/"), "/api/webhooks/", "/api/webhooks/x/y"] {
        let (status, _, body) = http(port, &post(p, "application/json"), hello).await;
        assert_eq!(status, 404, "{p}");
        answers.push(body);
    }
    answers.dedup();
    assert_eq!(answers.len(), 1);

    let big = vec![b' '; webhook::MAX_BODY + 1];
    let long = serde_json::json!({ "text": "x".repeat(MAX_TEXT_LEN + 1) }).to_string();
    for (kind, body, want) in [
        ("text/plain", hello, 415),
        ("application/x-www-form-urlencoded", hello, 415),
        ("application/json", b"".as_slice(), 400),
        ("application/json", b"{", 400),
        ("application/json", b"[]", 400),
        ("application/json", br#"["hello"]"#, 400),
        ("application/json", br#" [{"text":"hello"}]"#, 400),
        ("application/json", br#"{"text":5}"#, 400),
        ("application/json", br#"{"content":"hello"}"#, 400),
        ("application/json", br#"{"text":"  "}"#, 400),
        ("application/json", b"{\"text\":\"\xff\"}", 400),
        ("application/json", long.as_bytes(), 400),
        ("application/json", &big, 413),
        ("application/json; charset=utf-8", hello, 200),
    ] {
        let (status, head, body) = http(port, &post(path, kind), body).await;
        assert_eq!(status, want, "{body}");
        assert!(head.contains("content-type: application/json") && head.contains("cache-control: no-store"));
    }
    // One that doesn't say how big it is until it's too late.
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let head = format!(
        "{}\r\nHost: x\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n",
        post(path, "application/json")
    );
    let _ = tcp.write_all(head.as_bytes()).await;
    for _ in 0..5 {
        let _ = tcp.write_all(format!("1000\r\n{}\r\n", " ".repeat(0x1000)).as_bytes()).await;
    }
    let mut reply = Vec::new();
    let _ = tcp.read_to_end(&mut reply).await;
    assert!(String::from_utf8_lossy(&reply).starts_with("HTTP/1.1 413"), "{}", String::from_utf8_lossy(&reply));

    assert_eq!(s.ctx.db.history(general).await.unwrap().len(), 1, "only the good one was posted");
    let secret = path.rsplit('/').next().unwrap();
    let logged = log.take();
    assert!(logged.iter().any(|l| l.contains("create-webhook")), "it's listening: {logged:?}");
    assert!(!logged.iter().any(|l| l.contains(secret)), "{logged:?}");
}

#[tokio::test]
async fn webhooks_have_a_limit_each_and_one_together() {
    let s = server().await;
    let port = serve(&s);
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    s.ctx.update_config(|c| (c.webhooks.per_minute, c.webhooks.server_per_minute) = (6, 9)).unwrap();
    let (id, one) = made(&mut admin, general, "One").await;
    let (_, two) = made(&mut admin, general, "Two").await;
    // Guessing doesn't use up anyone's share.
    for _ in 0..5 {
        assert_eq!(say(port, &format!("/api/webhooks/{id}/{}", "A".repeat(43)), "x").await, 404);
    }
    assert_eq!([say(port, &one, "1").await, say(port, &one, "2").await], [200, 200]);
    let head = format!("POST {} HTTP/1.1\r\n{JSON}", path(&one));
    let (status, head, _) = http(port, &head, br#"{"text":"3"}"#).await;
    assert_eq!(status, 429);
    let wait: u64 = head.lines().find_map(|l| l.strip_prefix("retry-after: ")).unwrap().parse().unwrap();
    assert!((1..=10).contains(&wait), "{wait}");
    // The other still has its own, until the server's runs out.
    assert_eq!([say(port, &two, "4").await, say(port, &two, "5").await], [200, 429]);
    assert_eq!(s.ctx.db.history(general).await.unwrap().len(), 3);
}

#[test]
fn a_limit_refills() {
    let limits = Limits::default();
    let start = Instant::now();
    let at = |secs: f64| limits.take("x", 30, start + Duration::from_secs_f64(secs));
    assert!((0..10).all(|_| at(0.0).is_ok()));
    assert_eq!(at(0.0), Err(Duration::from_secs(2)));
    assert_eq!((at(2.0), at(2.0).is_err()), (Ok(()), true));
    assert!((0..10).all(|_| at(60.0).is_ok()));
    assert!(at(60.0).is_err(), "it doesn't save up more than a third of a minute's");
    assert!(limits.take("y", 0, start).is_err(), "0 turns it off");
}

#[tokio::test]
async fn webhook_messages_are_ordinary_messages() {
    let s = server().await;
    let port = serve(&s);
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let (_, url) = made(&mut admin, general, "CI bot").await;
    assert_eq!(say(port, &url, "deploy finished").await, 200);
    ash.received();

    ash.send(ClientMsg::FetchHistory { channel: general }).await;
    let query = SearchQuery { text: "deploy".into(), ..Default::default() };
    ash.send(ClientMsg::SearchMessages { id: 1, query, before: None }).await;
    let msgs = until(&mut ash, |m| matches!(m, ServerMsg::SearchResults { .. } | ServerMsg::SearchFailed { .. })).await;
    let mut seen = Vec::new();
    for m in &msgs {
        if let ServerMsg::History { messages, .. } | ServerMsg::SearchResults { messages, .. } = m {
            seen.extend(messages.iter().map(|m| (m.id, m.author_nickname.as_str(), author_kind(&m.author_uid))));
        }
    }
    let id = seen[0].0;
    assert_eq!(seen, [(id, "CI bot", Some(AuthorKind::Webhook)); 2], "in the history and the search");

    admin.send(ClientMsg::SetPinned { channel: general, message: id, pinned: true }).await;
    ash.send(ClientMsg::FetchPins { channel: general }).await;
    let pins = ash.received();
    let pinned = |m: &ServerMsg| matches!(m, ServerMsg::Pins { messages, .. } if messages[0].id == id);
    assert!(pins.iter().any(pinned), "{pins:?}");

    // Not theirs to delete without the permission; a moderator's to delete with it.
    ash.send(ClientMsg::DeleteMessage { channel: general, message: id }).await;
    assert_eq!(errors(&ash.received()).len(), 1);
    admin.send(ClientMsg::DeleteMessage { channel: general, message: id }).await;
    assert!(ash.received().iter().any(|m| matches!(m, ServerMsg::MessageDeleted { message, .. } if *message == id)));
    assert!(s.ctx.db.history(general).await.unwrap().is_empty());
}

/// Someone without Add new reactions can join one that's there, on these as on anyone's.
#[tokio::test]
async fn webhook_and_app_messages_take_reactions_like_any_other() {
    let s = server().await;
    let general = general(&s.ctx);
    let deny =
        Overwrite { role: fireside_proto::EVERYONE_ROLE, allow: Permissions::NONE, deny: Permissions::ADD_REACTIONS };
    s.ctx.db.set_overwrite(general, deny).await.unwrap();
    s.ctx.channels_changed(None).await.unwrap();
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    for (kind, name) in [(AuthorKind::Webhook, "CI bot"), (AuthorKind::App, "Campfire")] {
        let message = post(&s.ctx, general, kind, 1, name, "done").await.unwrap().id;
        let react = |emoji: &str| ClientMsg::React { channel: general, message, emoji: emoji.into(), add: true };
        ash.received();
        ash.send(react("👍")).await;
        assert!(errors(&ash.received())[0].contains("Add new reactions"), "{name}");
        admin.send(react("👍")).await;
        ash.send(react("👍")).await;
        let msgs = ash.received();
        let who = |m: &ServerMsg| match m {
            ServerMsg::Reacted { uid, message: on, added: true, .. } if *on == message => Some(uid.clone()),
            _ => None,
        };
        assert_eq!(msgs.iter().filter_map(who).collect::<Vec<_>>(), ["admin", "ash"], "{name}");
        assert!(errors(&msgs).is_empty());
    }
}

#[test]
fn older_clients_are_told_in_the_name() {
    let message = |uid: &str, name: &str, reply| TextMessage {
        id: 1,
        channel: 1,
        author_uid: uid.into(),
        author_nickname: name.into(),
        body: "hi".into(),
        sent_at: 0,
        pings: Vec::new(),
        mass: None,
        role_pings: Vec::new(),
        reply,
        edited_at: None,
        pinned: None,
        reactions: Vec::new(),
        attachments: Vec::new(),
    };
    let to_hook = Reply { to: 1, original: Some(fireside_proto::Original::of("webhook.3", "CI bot", "hi")) };
    let messages = || {
        vec![
            message("webhook.3", "CI bot", None),
            message("app.1", "Dice", None),
            message("ash", "Ash", Some(to_hook.clone())),
        ]
    };
    let m = || messages().remove(0);
    let (channel, start, end) = (1, true, true);
    for msg in [
        ServerMsg::History { channel, messages: messages() },
        ServerMsg::HistoryBefore { channel, before: 9, messages: messages(), start },
        ServerMsg::HistoryAround { channel, message: 1, messages: messages(), start, end },
        ServerMsg::SearchResults { id: 1, messages: messages(), next: None },
        ServerMsg::Mentions { id: 1, messages: messages(), next: None },
        ServerMsg::Pins { channel, messages: messages() },
        ServerMsg::Text(m()),
        ServerMsg::MessageEdited(m()),
        ServerMsg::PinChanged(m()),
    ] {
        let text = format!("{:?}", for_older_client(msg).unwrap());
        assert!(text.contains(r#"author_nickname: "CI bot (webhook)""#), "{text}");
        assert!(!text.contains(r#""CI bot""#), "{text}");
        assert!(!text.contains(r#""Dice""#) && !text.contains(r#""Ash ("#), "{text}");
    }
    assert_eq!(for_older_client(ServerMsg::Available(Available::default())), None);
    assert_eq!(for_older_client(ServerMsg::CommandDone { id: 1, posted: false, error: None }), None);
    assert_eq!(for_older_client(ServerMsg::IntegrationDone { id: 1, error: None, secret: None }), None);
}

// ---------------------------------------------------------------------------------------------
// Apps

/// A request the app got.
struct Got {
    head: http::request::Parts,
    body: Bytes,
}

/// An app that gives every request the answer `answer` makes, and passes on what it got.
async fn app(
    answer: impl Fn() -> Response<Full<Bytes>> + Clone + Send + Sync + 'static,
) -> (SocketAddr, mpsc::UnboundedReceiver<Got>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (tx, answer) = (tx.clone(), answer.clone());
            tokio::spawn(answer_on(TokioIo::new(tcp), tx, answer));
        }
    });
    (address, rx)
}

async fn answer_on<I>(io: I, tx: mpsc::UnboundedSender<Got>, answer: impl Fn() -> Response<Full<Bytes>>)
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin,
{
    let handle = |req: Request<Incoming>| {
        let (tx, reply) = (tx.clone(), answer());
        async move {
            let (head, body) = req.into_parts();
            let body = body.collect().await.unwrap().to_bytes();
            let _ = tx.send(Got { head, body });
            Ok::<_, Infallible>(reply)
        }
    };
    let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, service_fn(handle)).await;
}

fn reply(status: u16, body: &str) -> Response<Full<Bytes>> {
    Response::builder().status(status).body(Full::new(Bytes::from(body.to_owned()))).unwrap()
}

fn setup(channels: &[ChannelId], endpoint: &str, commands: &[&str]) -> AppSetup {
    let command = |name: &&str| CommandInfo { name: (*name).into(), description: format!("Does {name}") };
    AppSetup {
        name: "Dice".into(),
        avatar: None,
        endpoint: endpoint.into(),
        channels: channels.to_vec(),
        commands: commands.iter().map(command).collect(),
    }
}

fn save(app: Option<AppId>, setup: AppSetup) -> ClientMsg {
    integration(IntegrationAction::SaveApp { app, setup })
}

/// Adds an app and returns its id and signing secret.
async fn added(d: &mut Device, setup: AppSetup) -> (AppId, String) {
    d.received();
    d.send(save(None, setup)).await;
    let msgs = d.received();
    match secrets(&msgs).pop() {
        Some((SecretFor::App(id), secret)) => (id, secret),
        _ => panic!("no app: {:?}", errors(&msgs)),
    }
}

fn allow(ctx: &Ctx, addresses: &[SocketAddr]) {
    ctx.update_config(|c| {
        c.apps.allow_private = addresses.to_vec();
        (c.apps.per_minute, c.apps.server_per_minute) = (600, 600);
    })
    .unwrap();
}

fn run(channel: ChannelId, app: AppId, command: &str, arguments: &str) -> ClientMsg {
    ClientMsg::RunCommand { id: 7, channel, app, command: command.into(), arguments: arguments.into() }
}

/// Runs a command, and returns what `d` heard up to the end of it, and how it went.
async fn ran(d: &mut Device, msg: ClientMsg) -> (Vec<ServerMsg>, Option<String>) {
    d.received();
    d.send(msg).await;
    let msgs = until(d, |m| matches!(m, ServerMsg::CommandDone { .. })).await;
    let Some(ServerMsg::CommandDone { id: 7, posted, error }) = msgs.last().cloned() else { panic!("{msgs:?}") };
    assert_eq!(posted, !texts(&msgs).is_empty());
    (msgs, error)
}

fn commands(msgs: &[ServerMsg]) -> Vec<(String, Vec<ChannelId>)> {
    let last = msgs.iter().rev().find_map(|m| match m {
        ServerMsg::Available(a) => Some(a.commands.iter().map(|c| (c.name.clone(), c.channels.clone())).collect()),
        _ => None,
    });
    last.expect("what's available")
}

#[tokio::test]
async fn a_command_asks_the_app_and_posts_its_answer() {
    let s = server().await;
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash_*b*", false).await;
    let (address, mut got) = app(|| reply(200, r#"{"text":"@everyone rolled **4**"}"#)).await;
    allow(&s.ctx, &[address]);
    ash.received();
    let (id, secret) =
        added(&mut admin, setup(&[general], &format!("http://{address}/hook?k=v"), &["roll", "flip"])).await;
    assert_eq!(commands(&ash.received()), [("roll".into(), vec![general]), ("flip".into(), vec![general])]);

    // Something said before, which is none of the app's business.
    s.ctx.db.insert_message(general, "admin", "admin", "a private joke", Default::default(), None).await.unwrap();
    let (msgs, error) = ran(&mut ash, run(general, id, "roll", "2d6")).await;
    assert_eq!(error, None);
    let m = texts(&msgs).pop().unwrap();
    assert_eq!(m.body, "> ash\\_\\*b\\* used /roll\n@everyone rolled **4**");
    assert_eq!((m.author_nickname.as_str(), author_kind(&m.author_uid)), ("Dice", Some(AuthorKind::App)));
    assert!(m.pings.is_empty() && m.mass.is_none() && m.role_pings.is_empty());
    assert_eq!(texts(&admin.received()).len(), 1, "everyone in the channel sees it");

    let got = got.recv().await.unwrap();
    assert_eq!((got.head.method.as_str(), got.head.uri.to_string().as_str()), ("POST", "/hook?k=v"));
    let header = |name: &str| got.head.headers[name].to_str().unwrap();
    let timestamp = header("x-fireside-timestamp");
    assert!((crate::db::now() - timestamp.parse::<i64>().unwrap()).abs() < 60);
    assert_eq!(header("x-fireside-signature"), command::signature(&secret, timestamp, &got.body));
    // That and nothing more.
    let mut body: serde_json::Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(body["id"].as_str().unwrap().len(), 32);
    body["id"] = "x".into();
    let expected = serde_json::json!({
        "version": 1,
        "id": "x",
        "command": "roll",
        "arguments": "2d6",
        "user": { "id": "ash_*b*", "name": "ash_*b*" },
        "channel": { "id": general, "name": "general" },
    });
    assert_eq!(body, expected);

    // A new secret signs from then on.
    admin.send(integration(IntegrationAction::RegenerateApp { app: id })).await;
    let (_, fresh) = secrets(&admin.received()).pop().unwrap();
    assert_ne!(fresh, secret);
}

#[test]
fn a_signature_can_be_checked_anywhere() {
    // printf '1700000000.{"a":1}' | openssl dgst -sha256 -hmac key
    let expected = "v1=a438e398bfafc57e4396bb7fc2304422f0f768e965d073ca313cb52e22e6ad03";
    assert_eq!(command::signature("key", "1700000000", br#"{"a":1}"#), expected);
}

#[tokio::test]
async fn commands_work_only_where_they_are_set_up_for_people_who_may_post() {
    let mut s = server().await;
    let general = general(&s.ctx);
    let bots = manager_role(&s.ctx).await;
    let ops = hidden_channel(&s.ctx, bots).await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let mut misty = Device::with_roles(&s.ctx, "misty", &[bots]).await;
    let (address, mut got) = app(|| reply(204, "")).await;
    allow(&s.ctx, &[address]);
    let endpoint = format!("http://{address}/");
    let (id, _) = added(&mut admin, setup(&[ops], &endpoint, &["page"])).await;

    // Those who can't see the channel don't hear of it, and can't run it there or elsewhere.
    assert_eq!(commands(&ash.received()), []);
    assert_eq!(commands(&misty.received()), [("page".into(), vec![ops])]);
    for channel in [ops, general, 9999] {
        assert_eq!(
            ran(&mut ash, run(channel, id, "page", "")).await.1.unwrap(),
            "there's no such command here any more"
        );
    }
    assert!(ran(&mut misty, run(ops, id, "nope", "")).await.1.is_some());
    assert!(ran(&mut misty, run(ops, id, "page", &"x".repeat(1001))).await.1.unwrap().contains("too long"));
    assert!(got.try_recv().is_err(), "none of that reached the app");
    // An empty answer posts nothing.
    let (msgs, error) = ran(&mut misty, run(ops, id, "page", "")).await;
    assert!(error.is_none() && texts(&msgs).is_empty());
    assert!(got.try_recv().is_ok());

    // They hear once they can see it, and no longer once they can't.
    set_role(&mut admin, "ash", bots, true).await;
    assert_eq!(commands(&ash.received()).len(), 1);
    set_role(&mut admin, "ash", bots, false).await;
    assert_eq!(commands(&ash.received()), []);

    // Only those who may post there.
    let mute = Overwrite { role: bots, allow: Permissions::VIEW_CHANNELS, deny: Permissions::SEND_MESSAGES };
    s.ctx.db.set_overwrite(ops, mute).await.unwrap();
    s.ctx.channels_changed(None).await.unwrap();
    assert!(ran(&mut misty, run(ops, id, "page", "")).await.1.unwrap().contains("Send messages"));
    assert!(got.try_recv().is_err());

    // It's all still there after a restart.
    s.restart().await;
    allow(&s.ctx, &[address]);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    assert_eq!(ran(&mut admin, run(ops, id, "page", "")).await.1, None);
    // The operator can turn them off.
    s.ctx.update_config(|c| c.apps.enabled = false).unwrap();
    assert!(ran(&mut admin, run(ops, id, "page", "")).await.1.is_some());
}

/// Voice channels have a chat, which neither webhooks nor apps can use.
#[tokio::test]
async fn voice_channels_take_neither_webhooks_nor_commands() {
    let s = server().await;
    let general = general(&s.ctx);
    let lounge = s.ctx.channels().iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let (address, mut got) = app(|| reply(204, "")).await;
    allow(&s.ctx, &[address]);
    let ok = setup(&[general], &format!("http://{address}/"), &["roll"]);
    let (id, _) = added(&mut admin, ok.clone()).await;
    let both = AppSetup { channels: vec![general, lounge], ..ok };
    for refused in [create(lounge, "Builds"), save(None, both.clone()), save(Some(id), both)] {
        admin.received();
        admin.send(refused).await;
        assert_eq!(errors(&admin.received()), ["that isn't a text channel you can see"]);
    }
    admin.received();
    let (msgs, error) = ran(&mut admin, run(lounge, id, "roll", "")).await;
    assert_eq!(error.as_deref(), Some("there's no such command here any more"));
    assert!(texts(&msgs).is_empty() && got.try_recv().is_err());
    assert_eq!(ran(&mut admin, run(general, id, "roll", "")).await.1, None);
    // People write there as ever, and a slash is only text.
    let text = ClientMsg::SendText {
        channel: lounge,
        body: "/roll".into(),
        pings: Vec::new(),
        role_pings: Vec::new(),
        reply_to: None,
        attachments: Vec::new(),
    };
    admin.send(text).await;
    assert_eq!(texts(&admin.received())[0].body, "/roll");
}

#[tokio::test]
async fn an_app_is_checked_when_its_saved() {
    let s = server().await;
    let general = general(&s.ctx);
    let bots = manager_role(&s.ctx).await;
    let other = s.ctx.db.create_channel("other", ChannelKind::Text, None).await.unwrap();
    let ops = hidden_channel(&s.ctx, 1).await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut misty = Device::with_roles(&s.ctx, "misty", &[bots]).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let ok = || setup(&[general], "https://bot.example.com/", &["roll"]);
    let (id, _) = added(&mut misty, ok()).await;

    let named = |name: &str| AppSetup { name: name.into(), ..setup(&[other], "https://bot.example.com/", &["x"]) };
    let twelve: Vec<String> = (0..12).map(|i| format!("c{i}")).collect();
    let twelve: Vec<&str> = twelve.iter().map(String::as_str).collect();
    for bad in [
        named("misty"),
        named(""),
        AppSetup { commands: Vec::new(), ..named("Other") },
        AppSetup { channels: Vec::new(), ..named("Other") },
        AppSetup { channels: vec![other, ops], ..named("Other") },
        AppSetup { endpoint: "https://127.0.0.1/".into(), ..named("Other") },
        AppSetup { endpoint: "http://bot.example.com/".into(), ..named("Other") },
        setup(&[other], "https://bot.example.com/", &["two words"]),
        setup(&[other], "https://bot.example.com/", &["a", "/A"]),
        setup(&[other], "https://bot.example.com/", &twelve),
        // Taken by the first app in one of them.
        setup(&[other, general], "https://bot.example.com/", &["roll"]),
    ] {
        misty.received();
        misty.send(save(None, bad.clone())).await;
        let msgs = misty.received();
        assert!(errors(&msgs).len() == 1 && secrets(&msgs).is_empty(), "{bad:?}");
    }
    added(&mut misty, setup(&[other], "https://bot.example.com/", &["roll"])).await;

    ash.received();
    ash.send(save(Some(id), ok())).await;
    assert_eq!(errors(&ash.received()).len(), 1);
    // Once it's also somewhere they can't see, it's not theirs to look at or touch.
    admin.send(save(Some(id), AppSetup { channels: vec![general, ops], ..ok() })).await;
    assert!(errors(&admin.received()).is_empty());
    misty.received();
    misty.send(save(Some(id), ok())).await;
    misty.send(integration(IntegrationAction::DeleteApp { app: id })).await;
    misty.send(integration(IntegrationAction::RegenerateApp { app: id })).await;
    let msgs = misty.received();
    assert_eq!(errors(&msgs), ["that app is gone"; 3]);
    assert!(!listed(&msgs).apps.iter().any(|a| a.id == id));
}

#[tokio::test]
async fn what_goes_wrong_with_an_app_is_told_only_to_whoever_asked() {
    let s = server().await;
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let (elsewhere, mut reached) = app(|| reply(200, r#"{"text":"you followed it"}"#)).await;
    let redirect = move || {
        let to = format!("http://{elsewhere}/");
        Response::builder().status(StatusCode::TEMPORARY_REDIRECT).header("location", to).body(Full::default()).unwrap()
    };
    let (redirecting, _r) = app(redirect).await;
    let (failing, _f) = app(|| reply(500, "secret stack trace")).await;
    let (babbling, _b) = app(|| reply(200, "hello")).await;
    let (empty_list, _e) = app(|| reply(200, "[]")).await;
    let (list, _i) = app(|| reply(200, r#" ["hello"]"#)).await;
    let (huge, _h) = app(|| reply(200, &format!(r#"{{"text":"{}"}}"#, "x".repeat(20_000)))).await;
    let (long, _l) = app(|| reply(200, &format!(r#"{{"text":"{}"}}"#, "x".repeat(MAX_TEXT_LEN)))).await;
    // Takes the connection and says nothing.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hanging = silent.local_addr().unwrap();
    allow(&s.ctx, &[elsewhere, redirecting, failing, babbling, empty_list, list, huge, long, hanging]);
    s.ctx.update_config(|c| c.apps.timeout_secs = 1).unwrap();

    let endpoint = |a: SocketAddr| setup(&[general], &format!("http://{a}/"), &["roll"]);
    let (id, _) = added(&mut admin, endpoint(elsewhere)).await;
    for (at, why) in [
        (redirecting, "an error (307)"),
        (failing, "an error (500)"),
        (babbling, "doesn't make sense"),
        (empty_list, "doesn't make sense"),
        (list, "doesn't make sense"),
        (huge, "too big"),
        (long, "too long"),
        (hanging, "took too long"),
    ] {
        admin.send(save(Some(id), endpoint(at))).await;
        assert!(errors(&admin.received()).is_empty());
        let (msgs, error) = ran(&mut ash, run(general, id, "roll", "")).await;
        assert!(error.as_ref().unwrap().contains(why), "{error:?}, wanted {why}");
        assert!(!format!("{msgs:?}").contains("stack trace"));
        assert!(texts(&msgs).is_empty());
        assert!(admin.received().is_empty(), "nobody else hears");
    }
    assert!(reached.try_recv().is_err(), "the redirect wasn't followed");
    assert!(s.ctx.db.history(general).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_server_wont_call_its_own_network_unless_told_to() {
    let s = server().await;
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let (address, mut got) = app(|| reply(200, r#"{"text":"hi"}"#)).await;
    let port = address.port();
    // A name is only looked up when it's called, and this one leads here.
    let (id, _) = added(&mut admin, setup(&[general], &format!("https://localhost:{port}/"), &["roll"])).await;
    let (_, error) = ran(&mut admin, run(general, id, "roll", "")).await;
    assert!(error.unwrap().contains("isn't on the public internet"));

    // Allowed, and then not any more: what counts is the address when it's called.
    allow(&s.ctx, &[address]);
    admin.send(save(Some(id), setup(&[general], &format!("http://{address}/"), &["roll"]))).await;
    assert_eq!(ran(&mut admin, run(general, id, "roll", "")).await.1, None);
    assert!(got.recv().await.is_some());
    allow(&s.ctx, &[SocketAddr::from(([127, 0, 0, 1], port ^ 1))]);
    let (_, error) = ran(&mut admin, run(general, id, "roll", "")).await;
    assert!(error.unwrap().contains("isn't on the public internet"));
    assert!(got.try_recv().is_err());
}

#[tokio::test]
async fn an_https_app_needs_a_certificate_that_checks_out() {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let der = cert.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let tls = rustls::ServerConfig::builder_with_provider(crate::tls::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key.into())
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, mut got) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            if let Ok(stream) = acceptor.accept(tcp).await {
                tokio::spawn(answer_on(TokioIo::new(stream), tx.clone(), || reply(200, r#"{"text":"hi"}"#)));
            }
        }
    });

    for trusted in [false, true] {
        let s = server().await;
        let general = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        allow(&s.ctx, &[address]);
        if trusted {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(der.clone()).unwrap();
            s.ctx.integrations.tls.set(request::tls(roots)).unwrap();
        }
        let endpoint = format!("https://localhost:{}/", address.port());
        let (id, _) = added(&mut admin, setup(&[general], &endpoint, &["roll"])).await;
        let (msgs, error) = ran(&mut admin, run(general, id, "roll", "")).await;
        assert_eq!(
            (error.is_none(), texts(&msgs).len(), got.try_recv().is_ok()),
            (trusted, usize::from(trusted), trusted)
        );
    }
}

#[tokio::test]
async fn an_answer_that_comes_after_a_change_isnt_posted() {
    let s = server().await;
    let general = general(&s.ctx);
    let bots = manager_role(&s.ctx).await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut misty = Device::with_roles(&s.ctx, "misty", &[bots]).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    allow(&s.ctx, &[address]);
    let endpoint = format!("http://{address}/");

    for change in 0..3 {
        misty.received();
        let (id, _) =
            added(&mut misty, AppSetup { name: format!("App {change}"), ..setup(&[general], &endpoint, &["roll"]) })
                .await;
        ash.received();
        ash.send(run(general, id, "roll", "")).await;
        let (tcp, _) = listener.accept().await.unwrap();
        // It has the request; now something changes.
        match change {
            0 => misty.send(integration(IntegrationAction::DeleteApp { app: id })).await,
            1 => misty.send(integration(IntegrationAction::RegenerateApp { app: id })).await,
            _ => set_role(&mut admin, "misty", bots, false).await,
        }
        let (tx, _got) = mpsc::unbounded_channel();
        tokio::spawn(answer_on(TokioIo::new(tcp), tx, || reply(200, r#"{"text":"too late"}"#)));
        let msgs = until(&mut ash, |m| matches!(m, ServerMsg::CommandDone { .. })).await;
        assert!(texts(&msgs).is_empty(), "change {change}");
        assert!(matches!(msgs.last(), Some(ServerMsg::CommandDone { error: Some(_), .. })));
        set_role(&mut admin, "misty", bots, true).await;
        misty.send(integration(IntegrationAction::DeleteApp { app: id })).await;
    }
    assert!(s.ctx.db.history(general).await.unwrap().is_empty());
}

#[tokio::test]
async fn commands_are_limited_and_wait_out_slow_mode() {
    let s = server().await;
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let mut misty = Device::connect(&s.ctx, "misty", false).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    allow(&s.ctx, &[address]);
    let (id, _) = added(&mut admin, setup(&[general], &format!("http://{address}/"), &["roll"])).await;

    // It hangs, so there's only so much waiting for it.
    ash.received();
    for _ in 0..5 {
        ash.send(run(general, id, "roll", "")).await;
    }
    let msgs = ash.received();
    let done: Vec<_> = msgs.iter().filter(|m| matches!(m, ServerMsg::CommandDone { .. })).collect();
    assert!(matches!(done[..], [ServerMsg::CommandDone { error: Some(why), .. }] if why.contains("busy")), "{msgs:?}");
    drop(listener);

    // Each person has their own limit.
    s.ctx.update_config(|c| c.apps.per_minute = 3).unwrap();
    until(&mut ash, |m| matches!(m, ServerMsg::CommandDone { .. })).await;
    assert!(!ran(&mut misty, run(general, id, "roll", "")).await.1.unwrap().contains("a lot of"));
    assert!(ran(&mut misty, run(general, id, "roll", "")).await.1.unwrap().contains("a lot of commands"));

    s.ctx.update_config(|c| c.apps.per_minute = 600).unwrap();
    admin.send(slow_mode(&s.ctx, general, 60)).await;
    let mut rook = Device::connect(&s.ctx, "rook", false).await;
    assert!(!ran(&mut rook, run(general, id, "roll", "")).await.1.unwrap().contains("too soon"));
    assert!(ran(&mut rook, run(general, id, "roll", "")).await.1.unwrap().contains("too soon"));
}

#[tokio::test]
async fn slow_mode_remembers_commands_and_messages_across_a_restart() {
    let mut s = server().await;
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let (address, _got) = app(|| reply(200, r#"{"text":"4"}"#)).await;
    allow(&s.ctx, &[address]);
    let (id, _) = added(&mut admin, setup(&[general], &format!("http://{address}/"), &["roll"])).await;
    admin.send(slow_mode(&s.ctx, general, 3600)).await;
    let message = || ClientMsg::SendText {
        channel: general,
        body: "hi".into(),
        pings: Vec::new(),
        role_pings: Vec::new(),
        reply_to: None,
        attachments: Vec::new(),
    };
    let too_soon =
        |msgs: &[ServerMsg]| texts(msgs).is_empty() && msgs.iter().any(|m| matches!(m, ServerMsg::TextTooSoon { .. }));

    // Ash runs a command, misty posts. Long before, each did the other, which mustn't count for
    // more than what came last.
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let mut misty = Device::connect(&s.ctx, "misty", false).await;
    s.ctx.db.insert_message(general, "ash", "ash", "old", Default::default(), None).await.unwrap();
    sqlx::query("UPDATE messages SET sent_at = 1").execute(&s.ctx.db.pool).await.unwrap();
    assert_eq!(ran(&mut ash, run(general, id, "roll", "")).await.1, None);
    misty.send(message()).await;
    sqlx::query("INSERT INTO last_commands (channel_id, uid, at) VALUES (?, 'misty', 1)")
        .bind(general)
        .execute(&s.ctx.db.pool)
        .await
        .unwrap();

    s.restart().await;
    allow(&s.ctx, &[address]);
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let mut misty = Device::connect(&s.ctx, "misty", false).await;
    ash.send(message()).await;
    let msgs = ash.received();
    assert!(too_soon(&msgs), "a command, then a message: {msgs:?}");
    let error = ran(&mut misty, run(general, id, "roll", "")).await.1;
    assert!(error.as_ref().is_some_and(|why| why.contains("too soon")), "a message, then a command: {error:?}");
    let error = ran(&mut ash, run(general, id, "roll", "")).await.1;
    assert!(error.as_ref().is_some_and(|why| why.contains("too soon")), "a command, then another: {error:?}");

    // Someone who's done neither isn't kept waiting, and old times are forgotten.
    let mut rook = Device::connect(&s.ctx, "rook", false).await;
    assert_eq!(ran(&mut rook, run(general, id, "roll", "")).await.1, None);
    let kept: Vec<(String,)> =
        sqlx::query_as("SELECT uid FROM last_commands ORDER BY uid").fetch_all(&s.ctx.db.pool).await.unwrap();
    assert_eq!(kept, [("ash".to_owned(),), ("rook".to_owned(),)]);
}

// ---------------------------------------------------------------------------------------------
// Bans (see `crate::bans`)

fn ban(uid: &str) -> ClientMsg {
    ClientMsg::Admin(AdminAction::BanMember { uid: uid.into(), reason: "spam".into() })
}

fn unban(uid: &str) -> ClientMsg {
    ClientMsg::Admin(AdminAction::Unban { uid: uid.into() })
}

/// Connected or not, and by whichever of the two ways the app bans, someone banned takes what they
/// answer for along, and it's back when the ban is lifted. Whoever has the settings open is told to
/// look again both times.
#[tokio::test]
async fn a_ban_pauses_what_someone_answers_for_until_its_lifted() {
    let s = server().await;
    let port = serve(&s);
    let general = general(&s.ctx);
    let bots = manager_role(&s.ctx).await;
    let (address, _got) = app(|| reply(200, r#"{"text":"9"}"#)).await;
    allow(&s.ctx, &[address]);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut birch = Device::with_roles(&s.ctx, "birch", &[bots]).await;
    let mut misty = Device::with_roles(&s.ctx, "misty", &[bots]).await;
    let (_, url) = made(&mut misty, general, "CI bot").await;
    let (dice, _) = added(&mut misty, setup(&[general], &format!("http://{address}/"), &["roll"])).await;
    let (_, kept) = made(&mut birch, general, "Weather").await;

    let told = |msgs: Vec<ServerMsg>| msgs.iter().filter(|m| matches!(m, ServerMsg::Available(_))).count();
    for connected in [true, false] {
        admin.received();
        birch.received();
        if connected {
            let ban = AdminAction::Ban { session: misty.session(), reason: String::new() };
            admin.send(ClientMsg::Admin(ban)).await;
        } else {
            admin.send(ban("misty")).await;
        }
        assert!(s.ctx.db.ban_reason("misty").await.unwrap().is_some(), "{:?}", errors(&admin.received()));
        assert_eq!(told(birch.received()), 1);
        birch.send(ClientMsg::FetchIntegrations).await;
        let list = listed(&birch.received());
        let why = |uid: &str| {
            let hooks = list.webhooks.iter().map(|w| (&w.owner_uid, &w.paused));
            let all = hooks.chain(list.apps.iter().map(|a| (&a.owner_uid, &a.paused)));
            all.filter(|(owner, _)| *owner == uid).map(|(_, why)| why.clone()).collect::<Vec<_>>()
        };
        assert_eq!(why("misty"), vec![Some("its owner is banned".to_owned()); 2]);
        assert_eq!(why("birch"), [None]);
        assert_eq!((say(port, &url, "one").await, say(port, &kept, "two").await), (403, 200));
        let (_, error) = ran(&mut birch, run(general, dice, "roll", "")).await;
        assert_eq!(error.as_deref(), Some("Dice is paused: its owner is banned"));

        birch.received();
        admin.send(unban("misty")).await;
        assert_eq!(told(birch.received()), 1);
        birch.send(ClientMsg::FetchIntegrations).await;
        let list = listed(&birch.received());
        assert!(list.webhooks.iter().all(|w| w.paused.is_none()) && list.apps[0].paused.is_none());
        assert_eq!(say(port, &url, "three").await, 200);
        assert_eq!(ran(&mut birch, run(general, dice, "roll", "")).await.1, None);
    }

    // Nobody has to look again over someone who answers for none.
    Device::connect(&s.ctx, "ash", false).await.disconnect();
    birch.received();
    admin.send(ban("ash")).await;
    assert_eq!(told(birch.received()), 0);
}

/// An app may still be thinking when whoever ran its command, or whoever answers for it, is banned.
/// What it says then isn't posted.
#[tokio::test]
async fn a_ban_while_an_app_is_thinking_keeps_its_answer_out() {
    let s = server().await;
    let general = general(&s.ctx);
    let bots = manager_role(&s.ctx).await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut misty = Device::with_roles(&s.ctx, "misty", &[bots]).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    allow(&s.ctx, &[address]);
    let (dice, _) = added(&mut misty, setup(&[general], &format!("http://{address}/"), &["roll"])).await;

    for whose in ["ash", "misty"] {
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        ash.send(run(general, dice, "roll", "")).await;
        let (tcp, _) = listener.accept().await.unwrap();
        admin.received();
        admin.send(ban(whose)).await;
        assert!(s.ctx.db.ban_reason(whose).await.unwrap().is_some());
        let (tx, _got) = mpsc::unbounded_channel();
        tokio::spawn(answer_on(TokioIo::new(tcp), tx, || reply(200, r#"{"text":"too late"}"#)));
        let msgs = until(&mut ash, |m| matches!(m, ServerMsg::CommandDone { .. })).await;
        assert!(matches!(msgs.last(), Some(ServerMsg::CommandDone { posted: false, error: Some(_), .. })), "{whose}");
        assert!(texts(&admin.received()).is_empty(), "{whose}");
        // Nor can someone who's out run another before their connection closes.
        if whose == "ash" {
            ash.send(run(general, dice, "roll", "")).await;
            assert_eq!(ash.received(), []);
        }
        admin.send(unban(whose)).await;
    }
    assert!(s.ctx.db.history(general).await.unwrap().is_empty());
}

/// A message that was let through is stored before the ban is made, or not at all: the ban waits
/// for it, and so does whoever made it before they're told it's done.
#[tokio::test]
async fn a_ban_waits_for_whats_being_posted() {
    let s = server().await;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let _ash = Device::connect(&s.ctx, "ash", false).await;
    let posting = s.ctx.integrations.hold().await;
    let mut banning = Box::pin(admin.send(ban("ash")));
    assert!(tokio::time::timeout(Duration::from_millis(500), &mut banning).await.is_err(), "it didn't wait");
    assert_eq!(s.ctx.db.ban_reason("ash").await.unwrap(), None);
    drop(posting);
    banning.await;
    assert_eq!(s.ctx.db.ban_reason("ash").await.unwrap().as_deref(), Some("spam"));
}

/// A timeout pauses the same things in the same way. Someone else's app can't be used to speak
/// either, not even with an answer that was on its way.
#[tokio::test]
async fn a_timeout_pauses_what_someone_answers_for_until_its_over() {
    let time_out =
        |uid: &str| ClientMsg::Admin(AdminAction::TimeOut { uid: uid.into(), secs: 3600, reason: "calm down".into() });
    let lift = |uid: &str| ClientMsg::Admin(AdminAction::LiftTimeout { uid: uid.into() });
    let s = server().await;
    let port = serve(&s);
    let general = general(&s.ctx);
    let bots = manager_role(&s.ctx).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    allow(&s.ctx, &[address]);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut birch = Device::with_roles(&s.ctx, "birch", &[bots]).await;
    let mut misty = Device::with_roles(&s.ctx, "misty", &[bots]).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let (_, url) = made(&mut misty, general, "CI bot").await;
    let (dice, _) = added(&mut misty, setup(&[general], &format!("http://{address}/"), &["roll"])).await;
    let told = |msgs: Vec<ServerMsg>| msgs.iter().filter(|m| matches!(m, ServerMsg::Available(_))).count();

    birch.received();
    admin.send(time_out("misty")).await;
    assert_eq!(told(birch.received()), 1);
    birch.send(ClientMsg::FetchIntegrations).await;
    let list = listed(&birch.received());
    let why = Some("its owner is timed out".to_owned());
    assert!(list.webhooks[0].paused == why && list.apps[0].paused == why, "{list:?}");
    assert!(!format!("{list:?}").contains("calm down"));
    assert_eq!(say(port, &url, "one").await, 403);
    let (_, error) = ran(&mut birch, run(general, dice, "roll", "")).await;
    assert_eq!(error.as_deref(), Some("Dice is paused: its owner is timed out"));
    birch.received();
    // By itself, as well as when it's lifted.
    s.ctx.sync_timeouts(crate::db::now() + 7200).await.unwrap();
    assert_eq!(told(birch.received()), 1);
    assert_eq!(say(port, &url, "two").await, 200);

    for whose in ["ash", "misty"] {
        ash.received();
        ash.send(run(general, dice, "roll", "")).await;
        let (tcp, _) = listener.accept().await.unwrap();
        admin.send(time_out(whose)).await;
        admin.received();
        let (tx, _got) = mpsc::unbounded_channel();
        tokio::spawn(answer_on(TokioIo::new(tcp), tx, || reply(200, r#"{"text":"too late"}"#)));
        let msgs = until(&mut ash, |m| matches!(m, ServerMsg::CommandDone { .. })).await;
        assert!(matches!(msgs.last(), Some(ServerMsg::CommandDone { posted: false, error: Some(_), .. })), "{whose}");
        assert!(texts(&admin.received()).is_empty(), "{whose}");
        admin.send(lift(whose)).await;
    }
    assert_eq!(s.ctx.db.history(general).await.unwrap().len(), 1, "only the webhook's");
}

/// They aren't people: naming one bans nobody, least of all whoever set it up.
#[tokio::test]
async fn a_webhook_cant_be_banned() {
    let s = server().await;
    let general = general(&s.ctx);
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut misty = Device::with_roles(&s.ctx, "misty", &[manager_role(&s.ctx).await]).await;
    let (id, _) = made(&mut misty, general, "CI bot").await;
    for uid in [AuthorKind::Webhook.uid(id), AuthorKind::App.uid(id)] {
        admin.received();
        admin.send(ban(&uid)).await;
        assert_eq!(errors(&admin.received()), ["Nobody with that UID has been here."]);
    }
    assert!(s.ctx.db.bans(None, 10).await.unwrap().is_empty() && s.ctx.hub.user(misty.session()).is_some());
}

/// What a program posts isn't searched for the names of channels: someone who can have a program
/// repeat a name would learn from "unknown channel" that there's one they can't see. Links by id
/// say nothing of the kind.
#[tokio::test]
async fn webhooks_and_apps_link_to_channels_only_by_id() {
    let s = server().await;
    let port = serve(&s);
    let general = general(&s.ctx);
    let bots = manager_role(&s.ctx).await;
    let ops = hidden_channel(&s.ctx, bots).await;
    let before = fireside_proto::channel_link::SINCE - 1;
    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let mut old_ash = Device::connect(&s.ctx, "ash", false).await.speaking(before);
    let mut old_admin = Device::connect(&s.ctx, "admin", true).await.speaking(before);

    let said = format!("#general #ops #nope #!{general} #!{ops} #!999");
    let (_, url) = made(&mut admin, general, "CI bot").await;
    assert_eq!(say(port, &url, &said).await, 200);
    let body = serde_json::json!({ "text": said }).to_string();
    let (address, mut got) = app(move || reply(200, &body)).await;
    allow(&s.ctx, &[address]);
    let (id, _) = added(&mut admin, setup(&[general], &format!("http://{address}/"), &["echo"])).await;
    let (msgs, error) = ran(&mut ash, run(general, id, "echo", &said)).await;
    assert_eq!(error, None);

    // The app gets what was typed, and both post what they said.
    let request: serde_json::Value = serde_json::from_slice(&got.recv().await.unwrap().body).unwrap();
    assert_eq!(request["arguments"], said.as_str());
    assert_eq!(texts(&msgs).pop().unwrap().body, format!("> ash used /echo\n{said}"));
    let stored = s.ctx.db.history(general).await.unwrap();
    assert!(stored.len() == 2 && stored.iter().all(|m| m.body.ends_with(&said)), "{stored:?}");

    // An older app gets names for the links, by what its person can see.
    let unseen = "#general #ops #nope #general unknown channel unknown channel";
    let seen = "#general #ops #nope #general #ops unknown channel";
    for (device, reads) in [(&mut old_ash, unseen), (&mut old_admin, seen)] {
        let got = texts(&device.received());
        assert!(got.len() == 2 && got.iter().all(|m| m.body.ends_with(reads)), "{got:?}");
        assert_eq!(got[0].author_nickname, "CI bot");
    }
}
