//! The welcome of a server with thousands of people on it.
//!
//! Everyone online is in it, and it has to fit in one frame ([`MAX_FRAME`]): with about 2,000 people
//! whose profiles are filled in, it doesn't. Those who don't fit follow as
//! [`ServerMsg::UserJoined`], which every client knows. They're queued with the welcome, before
//! anything can change about them.

use fireside_proto::{MAX_FRAME, ServerMsg, SessionId, frame_len};
use serde::Serialize;

/// Anything else a server can have, and this many people at the limits of what a profile holds, fit in
/// a frame.
const ALWAYS_FIT: usize = 100;

/// `welcome` for `session`, then whoever didn't fit in it. Who's in a voice channel goes in it first,
/// so that the channels don't fill up before your eyes, and `session` itself always does.
pub fn in_frames(mut welcome: ServerMsg, session: SessionId) -> Vec<ServerMsg> {
    let ServerMsg::Welcome { users, .. } = &mut welcome else { return vec![welcome] };
    if users.len() <= ALWAYS_FIT {
        return vec![welcome];
    }
    let everyone = std::mem::take(users);
    // The list's length takes a few bytes too.
    let mut room = MAX_FRAME.saturating_sub(size(&welcome) + 8);
    let mut order: Vec<usize> = (0..everyone.len()).collect();
    // Otherwise in the order they came.
    order.sort_by_key(|&n| (everyone[n].session != session, everyone[n].voice_channel.is_none()));
    let mut fits = vec![false; everyone.len()];
    for n in order {
        let Some(left) = room.checked_sub(size(&everyone[n])) else { break };
        (room, fits[n]) = (left, true);
    }
    let (mut first, mut rest) = (Vec::new(), Vec::new());
    for (user, fits) in everyone.into_iter().zip(fits) {
        if fits { first.push(user) } else { rest.push(ServerMsg::UserJoined(user)) }
    }
    let ServerMsg::Welcome { users, .. } = &mut welcome else { unreachable!("it was one above") };
    *users = first;
    rest.insert(0, welcome);
    rest
}

/// Without the four bytes that say how long a frame is.
fn size(part: &impl Serialize) -> usize {
    frame_len(part) - 4
}

#[cfg(test)]
mod tests {
    use fireside_proto::profile::ProfileLink;
    use fireside_proto::{PROTOCOL_VERSION, UserInfo, UserProfile};

    use super::*;

    fn person(session: SessionId, voice: bool, bio: usize) -> UserInfo {
        UserInfo {
            session,
            uid: format!("{session:0>27}"),
            nickname: format!("Person {session}"),
            avatar: Some([200; 32]),
            roles: vec![2, 3],
            first_seen: 1_760_000_000,
            voice_channel: voice.then_some(2),
            voice: Default::default(),
            security_level: 20,
            profile: UserProfile {
                bio: "x".repeat(bio),
                banner: None,
                links: vec![ProfileLink { label: "Me".into(), url: "https://example.com".into() }],
            },
            public_key: [200; 32],
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        }
    }

    fn welcome(users: Vec<UserInfo>) -> ServerMsg {
        ServerMsg::Welcome {
            version: PROTOCOL_VERSION,
            session: users.len() as SessionId,
            server: crate::config::Config::default().server_info(),
            roles: vec![],
            channels: vec![],
            users,
            categories: vec![],
        }
    }

    #[test]
    fn everyone_is_told_of_once_whatever_the_number() {
        for (people, bio) in [(1, 0), (100, 300), (1000, 0), (3000, 0), (3000, 300), (6000, 80)] {
            let users: Vec<_> = (1..=people).map(|n| person(n, n % 50 == 0, bio)).collect();
            let whole = welcome(users.clone());
            let fits = frame_len(&whole) <= MAX_FRAME;
            let mut frames = in_frames(whole.clone(), people).into_iter();
            let first = frames.next().unwrap();
            assert!(frame_len(&first) <= MAX_FRAME + 4, "{people}: {}", frame_len(&first));
            assert_eq!(first == whole, fits, "{people}: one that fits goes as it always has");
            assert!(fits || frame_len(&first) > MAX_FRAME * 99 / 100, "{people}: {}", frame_len(&first));
            let ServerMsg::Welcome { users: told, .. } = first else { panic!() };
            assert!(told.is_sorted_by_key(|u| u.session));
            assert!(told.iter().any(|u| u.session == people), "you're in it yourself");
            assert_eq!(told.iter().filter(|u| u.voice_channel.is_some()).count(), people as usize / 50);
            let after = frames.map(|m| if let ServerMsg::UserJoined(u) = m { u } else { panic!("{m:?}") });
            let mut everyone: Vec<_> = told.into_iter().chain(after).collect();
            everyone.sort_by_key(|u| u.session);
            assert_eq!(everyone, users);
        }
    }
}
