//! The profile card: a popover anchored to whoever was clicked, like Discord's.

use fireside_proto::{ImageHash, NameColor, Permissions, Presence, Role, RoleId, UserInfo, UserProfile, VoiceState};
use rune::{Align, Color, Drag, El, Icon, Phase, ScrollSpec, Tx, col, el, icon, row, spacer, text};

use super::names;
use super::widgets::{self, Kind, button, toggle};
use crate::bans::Action;
use crate::icons;
use crate::profile::{Lookup, OfflineAuthor, ago, short_uid};
use crate::state::{Server, State};
use crate::theme::{self, Palette};

pub const CARD_WIDTH: f32 = 300.0;

static LINK: Icon = Icon {
    name: "fireside-link",
    view: 24.0,
    body: r#"<path fill="currentColor" d="M3.9 12c0-1.71 1.39-3.1 3.1-3.1h4V7H7c-2.76 0-5 2.24-5 5s2.24 5 5 5h4v-1.9H7c-1.71 0-3.1-1.39-3.1-3.1zM8 13h8v-2H8v2zm9-6h-4v1.9h4c1.71 0 3.1 1.39 3.1 3.1s-1.39 3.1-3.1 3.1h-4V17h4c2.76 0 5-2.24 5-5s-2.24-5-5-5z"/>"#,
};

static COPY: Icon = Icon {
    name: "fireside-copy",
    view: 24.0,
    body: r#"<path fill="currentColor" d="M16 1H4c-1.1 0-2 .9-2 2v14h2V3h12V1zm3 4H8c-1.1 0-2 .9-2 2v14c0 1.1.9 2 2 2h11c1.1 0 2-.9 2-2V7c0-1.1-.9-2-2-2zm0 16H8V7h11v14z"/>"#,
};

/// What a card shows. Built from a connected user, from your identity, or from the profile
/// form for the preview in settings.
pub struct CardData<'a> {
    pub nickname: &'a str,
    pub uid: &'a str,
    pub avatar: Option<ImageHash>,
    /// `None` until the server says, for someone offline.
    pub security_level: Option<u8>,
    pub profile: &'a UserProfile,
    /// Roles they hold on the current server (`@everyone` aside).
    pub roles: &'a [RoleId],
    /// Voice channel name and state, while in voice.
    pub voice: Option<(String, VoiceState)>,
    pub speaking: bool,
    /// A line under the UID, e.g. "Offline · last seen 3 days ago".
    pub status: Option<String>,
    /// Their status dot, and what it says. `None` for someone offline.
    pub presence: Option<(Presence, &'static str)>,
}

impl<'a> CardData<'a> {
    pub fn of_user(s: &State, server: &Server, u: &'a UserInfo) -> Self {
        let speaking =
            if server.session == Some(u.session) { s.local_speaking } else { server.speaking.contains(&u.session) };
        Self {
            nickname: &u.nickname,
            uid: &u.uid,
            avatar: u.avatar,
            security_level: Some(u.security_level),
            profile: &u.profile,
            roles: &u.roles,
            voice: u.voice_channel.and_then(|id| server.channel(id)).map(|c| (c.name.clone(), u.voice)),
            speaking,
            status: None,
            presence: Some((u.shown_presence(), widgets::presence_words(u))),
        }
    }

    pub fn of_me(s: &'a State) -> Self {
        Self {
            nickname: &s.me.nickname,
            uid: &s.me.uid,
            avatar: s.me.avatar,
            security_level: Some(s.me.security_level),
            profile: &s.me.profile,
            roles: &[],
            voice: None,
            speaking: s.local_speaking,
            status: None,
            presence: s.my_info().map(|u| (u.shown_presence(), widgets::presence_words(u))),
        }
    }

    /// Someone who isn't connected, from what the server remembers (`lookup`) or, until it
    /// answers, from their message.
    pub fn of_offline(author: &'a OfflineAuthor, lookup: Option<&'a Lookup>, now: i64) -> Self {
        static EMPTY: UserProfile = UserProfile { bio: String::new(), banner: None, links: Vec::new() };
        let base = Self {
            nickname: &author.nickname,
            uid: &author.uid,
            avatar: None,
            security_level: None,
            profile: &EMPTY,
            roles: &[],
            voice: None,
            speaking: false,
            status: None,
            presence: None,
        };
        match lookup {
            Some(Lookup::Found(k)) => Self {
                nickname: &k.nickname,
                avatar: k.avatar,
                security_level: Some(k.security_level),
                profile: &k.profile,
                roles: &k.roles,
                status: Some(format!("Offline · last seen {}", ago(now - k.last_seen))),
                ..base
            },
            Some(Lookup::Unknown) => {
                Self { status: Some("Offline · this server doesn't remember them".into()), ..base }
            }
            Some(Lookup::Pending) | None => Self { status: Some("Offline · looking them up…".into()), ..base },
        }
    }
}

fn unix_now() -> i64 {
    web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The open card, mounted at the window root so nothing clips it.
pub fn overlay(s: &State, p: &Palette) -> Option<El> {
    if !s.card_is_live() {
        return None;
    }
    let card = s.profile_card.as_ref()?;
    let server = s.current()?;
    // Someone offline who has since come back gets their live card.
    let user = match &card.offline {
        Some(author) => server.person(&author.uid),
        None => card.uid.as_ref().and_then(|uid| server.person(uid)),
    };
    let offline = card.offline.as_ref().filter(|_| user.is_none());
    let data = match (user, offline) {
        (Some(u), _) => CardData::of_user(s, server, u),
        (None, Some(author)) => {
            CardData::of_offline(author, s.known_users.get(&(server.bookmark.id, author.uid.clone())), unix_now())
        }
        (None, None) => CardData::of_me(s),
    };
    // Any of your devices.
    let is_me = offline.is_none() && user.is_none_or(|u| server.is_me(u));
    let mut body = card_body(s, &data, card.copied, p);
    let actions = match user {
        _ if is_me => Some(col().w_full().px(16.0).py(12.0).gap(12.0).child(presence_picker(s, p)).child(
            button("profile-card/edit", "Edit profile", Kind::Secondary, p).w_full().on_press(
                |s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    s.edit_profile_from_card()
                },
            ),
        )),
        Some(u) => Some(actions(s, server, &u.uid, Some(u), p)),
        None => offline.map(|author| actions(s, server, &author.uid, None, p)),
    };
    if let Some(actions) = actions {
        body = body.child(el().w_full().h(1.0).fill(p.separator)).child(actions);
    }
    let label = format!("{}'s profile", data.nickname);
    Some(
        col()
            .key("profile-card")
            .role("dialog")
            .label(label)
            .w(CARD_WIDTH)
            .fill(p.sidebar)
            .radius(12.0)
            .border(1.0, p.separator)
            .shadow(8.0, 28.0, Color::BLACK.alpha(0.5))
            .clip_rounded(12.0)
            .child(col().w_full().shrink().min_h(0.0).scroll(ScrollSpec::default()).child(body))
            .anchored_fit(card.anchor.clone(), card.side, Align::Start, 8.0)
            .modal_tx(true, |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.close_profile_card()
            }),
    )
}

/// Your status, picked on your own card. Each server you're connected to gets it.
fn presence_picker(s: &State, p: &Palette) -> El {
    let mut list = col().key("profile-card/presence").role("radiogroup").label("Status").w_full().gap(2.0);
    list = list.child(heading("Status", p).pb(4.0));
    let Some(current) = s.my_info().map(|u| u.presence) else {
        return list.child(
            text("Connect to an up-to-date server to set your status.")
                .font(theme::LABEL)
                .color(p.faint)
                .w_full()
                .wrap(),
        );
    };
    for presence in Presence::ALL {
        let picked = presence == current;
        let hint = match presence {
            Presence::Online => None,
            Presence::Away => Some("Also shown after 10 idle minutes"),
            Presence::DoNotDisturb => Some("No mention sounds or flashing"),
            Presence::Invisible => Some("Look offline, and still see everything"),
        };
        let mut words = col().grow(1.0).shrink().child(
            text(presence.label()).font(theme::LABEL).color(if picked { p.text } else { p.muted }).single_line(),
        );
        if let Some(hint) = hint {
            words = words.child(text(hint).font(theme::SECTION).color(p.faint).single_line().truncate_fade());
        }
        let bezel = if picked { p.selected } else { p.sidebar };
        let mut item = row()
            .key(format!("profile-card/presence-{}", presence.key()))
            .role("radio")
            .label(presence.label())
            .checked(picked)
            .w_full()
            .min_h(34.0)
            .px(8.0)
            .py(4.0)
            .gap(10.0)
            .center_y()
            .radius(6.0)
            .fill(if picked { p.selected } else { Color::TRANSPARENT })
            .hover_fill(if picked { p.selected } else { p.hover })
            .child(el().size(16.0, 16.0).center().child(widgets::presence_dot(presence, 10.0, bezel, p)))
            .child(words);
        if picked {
            item = item.child(icon(&icons::CHECK, 16.0).color(p.text));
        }
        list = list.child(item.on_press(move |s: &mut State| s.set_presence(presence)));
    }
    list
}

fn banner_color(data: &CardData, p: &Palette) -> Color {
    match data.profile.banner {
        Some([r, g, b]) => Color::srgb_u8(r, g, b),
        // The same hue as the initials avatar, muted, so cards without a colour still differ.
        None => {
            let hue = data.uid.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) % 360;
            rune::oklch(0.40, 0.05, hue as f32).mix(p.surface, 0.3)
        }
    }
}

fn heading(label: &str, p: &Palette) -> El {
    text(label.to_uppercase()).font(theme::SECTION).color(p.muted)
}

fn badge(label: &str, color: Option<NameColor>, p: &Palette) -> El {
    el().px(5.0)
        .h(16.0)
        .radius(4.0)
        .center()
        .fill(p.surface)
        .child(names::colored(text(label.to_uppercase()).font(theme::SECTION), color, p.muted).single_line())
}

/// Banner, picture, name, UID, bio, links and voice: everything but the actions. Shared with
/// the preview in Settings → Profile.
pub fn card_body(s: &State, data: &CardData, copied: bool, p: &Palette) -> El {
    let picture = widgets::picture(s, data.avatar, data.nickname, data.uid, 80.0, data.speaking, p);
    let ring = el().size(88.0, 88.0).radius(44.0).fill(p.sidebar).center().child(widgets::with_presence(
        picture,
        80.0,
        data.presence,
        p.sidebar,
        p,
    ));
    let top = el()
        .w_full()
        .h(100.0)
        .child(el().w_full().h(60.0).fill(banner_color(data, p)))
        .child(ring.absolute(14.0, 12.0));

    let mut name = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(text(data.nickname.to_owned()).font(theme::HEADING).color(p.text).single_line().shrink());
    // Their highest roles, in each role's colour.
    if let Some(server) = s.current() {
        let mut held: Vec<&Role> = data.roles.iter().filter_map(|id| server.role(*id)).collect();
        held.sort_by_key(|r| std::cmp::Reverse(r.position));
        for role in held.into_iter().take(3) {
            name = name.child(badge(&role.name, role.name_color(), p));
        }
    }

    let uid = data.uid.to_owned();
    let copy = row()
        .key("profile-card/copy-uid")
        .role("button")
        .label("Copy identity UID")
        .help(format!("UID {}. Press to copy.", data.uid))
        .h(24.0)
        .px(6.0)
        .gap(6.0)
        .center_y()
        .radius(6.0)
        .hover_fill(p.hover)
        .child(text(short_uid(data.uid)).font(theme::MONO).color(p.muted).single_line())
        .child(if copied {
            text("Copied").font(theme::SECTION).color(p.live).single_line()
        } else {
            icon(&COPY, 14.0).color(p.faint)
        })
        .on_press(move |s: &mut State, tx: &mut Tx| {
            tx.copy(uid.clone());
            s.card_copied_uid();
        });
    let mut ids = row().w_full().gap(6.0).center_y().ml(-6.0).child(copy).child(spacer());
    if let Some(level) = data.security_level {
        ids = ids.child(
            el().h(24.0)
                .px(8.0)
                .center()
                .radius(6.0)
                .fill(p.surface)
                .help("Identity security level. Each level doubles the work it took to make this identity.")
                .child(text(format!("Level {level}")).font(theme::SECTION).color(p.muted).single_line()),
        );
    }
    let mut who = col().w_full().gap(4.0).child(name).child(ids);
    if let Some(status) = &data.status {
        who = who.child(text(status.clone()).font(theme::LABEL).color(p.faint).w_full().wrap());
    }

    let mut content = col().w_full().px(16.0).pb(16.0).gap(14.0).child(who);

    if !data.profile.bio.is_empty() {
        content =
            content.child(col().w_full().gap(6.0).child(heading("About me", p)).child(
                text(data.profile.bio.clone()).font(theme::BODY).color(p.text).w_full().wrap().selectable(true),
            ));
    }

    // Only links that still pass the protocol's checks; the host is shown so nobody is fooled
    // by a label.
    let links: Vec<_> = data.profile.links.iter().filter_map(|l| l.host().map(|h| (l, h))).collect();
    if !links.is_empty() {
        let mut list = col().w_full().gap(2.0).child(heading("Links", p).pb(4.0));
        for (i, (link, host)) in links.into_iter().enumerate() {
            let label = if link.label.is_empty() { host.clone() } else { link.label.clone() };
            let url = link.url.clone();
            // The host wraps rather than truncating, so a long one can't hide its real domain.
            let lines = if link.label.is_empty() {
                col().grow(1.0).shrink().child(text(host.clone()).font(theme::LABEL).color(p.text).w_full().wrap())
            } else {
                col()
                    .grow(1.0)
                    .shrink()
                    .child(text(label.clone()).font(theme::LABEL).color(p.text).single_line().truncate_fade())
                    .child(text(host.clone()).font(theme::SECTION).color(p.faint).w_full().wrap())
            };
            list = list.child(
                row()
                    .key(format!("profile-card/link-{i}"))
                    .role("link")
                    .label(format!("{label} ({host})"))
                    .help(link.url.clone())
                    .w_full()
                    .min_h(36.0)
                    .px(8.0)
                    .py(4.0)
                    .gap(10.0)
                    .center_y()
                    .radius(6.0)
                    .fill(p.surface)
                    .hover_fill(p.raised)
                    .child(icon(&LINK, 18.0).color(p.accent))
                    .child(lines)
                    .on_press(move |_: &mut State, tx: &mut Tx| {
                        if fireside_proto::profile::link_host(&url).is_some() {
                            widgets::open_url(tx, &url);
                        }
                    }),
            );
        }
        content = content.child(list);
    }

    if let Some((channel, voice)) = &data.voice {
        let mut status = Vec::new();
        if voice.server_deaf {
            status.push("deafened by the server");
        } else if voice.self_deaf {
            status.push("deafened");
        }
        if voice.server_mute {
            status.push("muted by the server");
        } else if voice.self_mute && !voice.deafened() {
            status.push("muted");
        }
        let mut line = row()
            .w_full()
            .gap(8.0)
            .center_y()
            .child(icon(&icons::SPEAKER, 16.0).color(if data.speaking { p.live } else { p.muted }))
            .child(text(channel.clone()).font(theme::LABEL).color(p.text).single_line().shrink());
        if !status.is_empty() {
            let color = if voice.server_mute || voice.server_deaf { p.danger } else { p.faint };
            line = line.child(text(format!("· {}", status.join(", "))).font(theme::LABEL).color(color).single_line());
        }
        content = content.child(col().w_full().gap(6.0).child(heading("In voice", p)).child(line));
    }

    col().w_full().child(top).child(content)
}

/// Local mute and volume for everyone; for people ranked below you, each with its permission,
/// server mute, deafen, disconnect and kick while they're `online`, and ban either way. The same
/// things the right-click menu offers.
fn actions(s: &State, server: &Server, uid: &str, online: Option<&UserInfo>, p: &Palette) -> El {
    let local = s.local_user(uid);
    let slider = volume_slider(uid.to_owned(), local.volume, p);
    let mute_uid = uid.to_owned();
    let mut list = col().w_full().px(16.0).py(12.0).gap(4.0).child(
        toggle("profile-card/local-mute", "Mute for me", local.muted, p)
            .on_press(move |s: &mut State| s.toggle_local_mute(&mute_uid)),
    );
    list = list.child(slider);
    // Moderation, for people ranked below you: each control needs its own permission.
    let moderate = [Action::Kick, Action::Ban].into_iter().filter(|what| server.cant_moderate(*what, uid).is_none());
    let moderate: Vec<El> = moderate.map(|what| moderate_button(what, uid, p)).collect();
    let line = || el().w_full().h(1.0).fill(p.separator).my(8.0);
    let mut ruled = false;
    if let Some(u) = online.filter(|u| server.outranks(u)) {
        let (session, voice) = (u.session, u.voice);
        let (mute, deaf) = (server.can(Permissions::MUTE_MEMBERS), server.can(Permissions::DEAFEN_MEMBERS));
        let disconnect = server.can(Permissions::DISCONNECT_MEMBERS) && u.voice_channel.is_some();
        if mute || deaf || disconnect {
            list = list.child(line());
            ruled = true;
        }
        if mute {
            list = list.child(toggle("profile-card/server-mute", "Server mute", voice.server_mute, p).on_press(
                move |s: &mut State| {
                    s.admin(fireside_proto::AdminAction::SetUserVoice {
                        session,
                        server_mute: !voice.server_mute,
                        server_deaf: voice.server_deaf,
                    })
                },
            ));
        }
        if deaf {
            list = list.child(toggle("profile-card/server-deaf", "Server deafen", voice.server_deaf, p).on_press(
                move |s: &mut State| {
                    s.admin(fireside_proto::AdminAction::SetUserVoice {
                        session,
                        server_mute: voice.server_mute,
                        server_deaf: !voice.server_deaf,
                    })
                },
            ));
        }
        if disconnect {
            list = list.child(
                button("profile-card/disconnect-voice", "Disconnect from voice", Kind::Secondary, p)
                    .w_full()
                    .mt(4.0)
                    .on_press(move |s: &mut State| s.admin(fireside_proto::AdminAction::DisconnectVoice { session })),
            );
        }
    }
    if moderate.is_empty() {
        return list;
    }
    if !ruled {
        list = list.child(line());
    }
    list.child(row().w_full().gap(8.0).pt(8.0).children(moderate))
}

fn moderate_button(what: Action, uid: &str, p: &Palette) -> El {
    let (key, label) = match what {
        Action::Kick => ("profile-card/kick", "Kick…"),
        _ => ("profile-card/ban", "Ban…"),
    };
    let uid = uid.to_owned();
    button(key, label, Kind::Danger, p)
        .grow(1.0)
        .on_press(move |s: &mut State, tx: &mut Tx| s.ask_moderation(what, &uid, tx))
}

/// Playback volume for one person, 0 to 200%.
fn volume_slider(uid: String, volume: f32, p: &Palette) -> El {
    let fraction = (volume / 2.0).clamp(0.0, 1.0);
    let track = row()
        .w_full()
        .h(4.0)
        .center_y()
        .child(el().grow(fraction).h(4.0).radius(2.0).fill(p.accent))
        .child(el().size(14.0, 14.0).radius(7.0).fill(p.text))
        .child(el().grow(1.0 - fraction).h(4.0).radius(2.0).fill(p.raised));
    col()
        .w_full()
        .gap(2.0)
        .child(
            row()
                .w_full()
                .h(28.0)
                .center_y()
                .child(text("Volume").font(theme::BODY).color(p.text))
                .child(spacer())
                .child(text(format!("{:.0}%", volume * 100.0)).font(theme::LABEL).color(p.muted)),
        )
        .child(
            row()
                .key("profile-card/volume")
                .role("slider")
                .label("Volume")
                .w_full()
                .h(24.0)
                .center_y()
                .child(track)
                .on_drag(move |s: &mut State, d: &mut Drag, _: &mut Tx| {
                    s.drag_local_volume(&uid, 2.0 * (d.x / d.w.max(1.0)).clamp(0.0, 1.0), d.phase == Phase::Up);
                }),
        )
}
