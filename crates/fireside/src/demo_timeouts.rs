//! Headless scenes of timeouts, with made-up people (see `SCENES`).

use fireside_proto::ServerMsg;
use fireside_proto::bans::{BannedBy, MAX_REASON_CHARS};
use fireside_proto::timeouts::{OwnTimeout, Timeout};
use rune::TextEdit;

use crate::bans::Action;
use crate::state::{ServerTab, State};
use crate::{MEMBER, demo_roles, demo_says, demo_uid, members_offline, set_roles};

const LONG_NAME: &str = "Elderberry Wintersong of the Northern Reaches";

fn long_reason() -> String {
    let long = "Posted **the same link** in every channel after being asked to stop twice, then pinged @everyone. ";
    long.repeat(4).chars().take(MAX_REASON_CHARS).collect()
}

fn person(nick: &str) -> BannedBy {
    BannedBy { uid: demo_uid(nick), nickname: nick.into() }
}

fn held(nick: &str, secs: u32, left_secs: u32, reason: &str, by: Option<&str>) -> Timeout {
    Timeout {
        uid: demo_uid(nick),
        nickname: nick.into(),
        avatar: None,
        roles: vec![MEMBER],
        secs,
        left_secs,
        reason: reason.into(),
        by: by.map(person),
    }
}

/// A few people timed out, one of them in a call and one not connected.
pub fn some_timed_out(s: &mut State) {
    members_offline(s);
    let timeouts = vec![
        held("Juniper", 3600, 41 * 60, "Take a breather. This isn't the channel for that argument.", Some("ember")),
        held("Bramble", 86_400, 15 * 3600, "", Some("Wren")),
        held("Rook", 7 * 86_400, 6 * 86_400 + 3000, "Spam", None),
        held(LONG_NAME, 28 * 86_400, 27 * 86_400, &long_reason(), Some(LONG_NAME)),
    ];
    demo_says(s, ServerMsg::Timeouts { after: None, timeouts, next: None });
    if let Some(juniper) = s.servers[0].users.iter_mut().find(|u| u.session == 2) {
        juniper.voice.server_mute = true;
    }
}

pub fn dialog(s: &mut State) {
    members_offline(s);
    s.open_moderation(Action::TimeOut, &demo_uid("Juniper"));
    s.moderation_reason = TextEdit::new("Take a breather and come back tomorrow");
}

/// A length of your own, longer than there may be, for someone with a long name.
pub fn dialog_other(s: &mut State) {
    members_offline(s);
    s.open_moderation(Action::TimeOut, &demo_uid(LONG_NAME));
    s.moderation_length.preset = None;
    s.moderation_length.amount = TextEdit::new("40");
    s.moderation_length.unit = crate::timeouts::Unit::Days;
}

pub fn dialog_change(s: &mut State) {
    some_timed_out(s);
    s.open_moderation(Action::TimeOut, &demo_uid(LONG_NAME));
}

pub fn dialog_end(s: &mut State) {
    some_timed_out(s);
    s.open_moderation(Action::LiftTimeout, &demo_uid("Juniper"));
}

pub fn card(s: &mut State) {
    some_timed_out(s);
    s.open_profile_card(Some(2), "member-2".into(), rune::Side::Left);
}

pub fn members_tab(s: &mut State) {
    some_timed_out(s);
    s.open_server_settings(ServerTab::Members);
    demo_says(s, ServerMsg::Members(crate::demo_members()));
}

fn you(s: &mut State, left_secs: u32, reason: String) {
    set_roles(s, demo_roles(), &[MEMBER]);
    if let Some(me) = s.servers[0].users.iter_mut().find(|u| u.session == 1) {
        me.voice.server_mute = true;
    }
    demo_says(s, ServerMsg::TimedOut(Some(OwnTimeout { left_secs, reason })));
}

/// Your message box while you're timed out, in a call too.
pub fn timed_out(s: &mut State) {
    members_offline(s);
    you(s, 41 * 60, "Take a breather. This isn't the channel for that argument.".into());
}

pub fn timed_out_long(s: &mut State) {
    members_offline(s);
    you(s, 27 * 86_400 + 5 * 3600, long_reason());
}

/// A message of yours that was waiting for a moderator before: it still is, and you can't take it back.
pub fn timed_out_held(s: &mut State) {
    crate::automod_author(s);
    you(s, 41 * 60, String::new());
}

/// The call you're in, listening.
#[cfg(not(target_arch = "wasm32"))]
pub fn timed_out_call(s: &mut State) {
    crate::call_grid(s);
    s.video.cameras.clear();
    s.video.sharing = None;
    s.servers[0].protocol = fireside_proto::PROTOCOL_VERSION;
    you(s, 41 * 60, String::new());
}
