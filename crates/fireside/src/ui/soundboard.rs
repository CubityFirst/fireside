//! The soundboard: short sounds a server keeps (see `fireside_proto::sound`). In a voice channel
//! you play them to everyone there from the voice panel's dialog, and pick one as your entry
//! sound, which plays instead of the join chime when you join a voice channel on that server.
//! People with the Manage soundboard permission add, rename and remove them in server settings.

use fireside_core::Command;
use fireside_proto::perms::{MANAGE_SOUNDBOARD_SINCE, PermissionInfo};
use fireside_proto::sound::{self as limits, SOUNDBOARD_SINCE, Sound, SoundId};
use fireside_proto::{AdminAction, ChannelId, ClientMsg, Permissions};
use rune::{Color, El, ScrollSpec, TextEdit, Tx, col, el, icon, row, text};

use super::settings::card;
use super::widgets::{Kind, button, icon_button, input, panel, panel_header, panel_over_everything};
use crate::icons;
use crate::state::{Server, State};
use crate::theme::{self, Palette};

#[derive(Default)]
pub struct Soundboard {
    /// The dialog is open, for this voice channel (server bookmark id and channel). It closes
    /// itself when you leave it.
    pub open: Option<(u64, ChannelId)>,
    /// Server settings: the sound being renamed.
    pub renaming: Option<(SoundId, TextEdit)>,
}

fn sounds(server: &Server) -> &[Sound] {
    server.info.as_ref().map_or(&[], |i| i.sounds.as_slice())
}

/// A name for an uploaded file: its stem, cut to fit.
fn name_from_file(stem: &str) -> String {
    let name: String = stem.replace(['_', '-'], " ").trim().chars().take(limits::MAX_NAME_CHARS).collect();
    limits::clean_name(&name).unwrap_or_else(|| "sound".into())
}

/// Why you can't play sounds in your voice channel right now, if you can't.
fn cant_play(s: &State, server: &Server) -> Option<&'static str> {
    let me = server.me()?;
    if server.timed_out() {
        Some("You're timed out, so you can't play sounds or change your entry sound.")
    } else if !server.may_speak(me) {
        Some("You don't have permission to speak here, so you can't play sounds.")
    } else if me.voice.server_mute {
        Some("A moderator has muted you, so you can't play sounds.")
    } else if me.voice.deafened() || s.settings.self_deaf {
        Some("Undeafen to play sounds.")
    } else {
        None
    }
}

impl Server {
    /// May you add, rename and remove sounds here? An older server's Manage emoji covers that.
    pub fn can_manage_sounds(&self) -> bool {
        let need = if self.supports(MANAGE_SOUNDBOARD_SINCE) {
            Permissions::MANAGE_SOUNDBOARD
        } else {
            Permissions::MANAGE_EMOJI
        };
        self.supports(SOUNDBOARD_SINCE) && self.can(need)
    }

    /// How roles describe `MANAGE_EMOJI` when it covers sounds too: on a server with a soundboard
    /// from before [`MANAGE_SOUNDBOARD_SINCE`].
    pub fn older_emoji_permission(&self) -> Option<&'static PermissionInfo> {
        const OLDER: &PermissionInfo = &PermissionInfo {
            perm: Permissions::MANAGE_EMOJI,
            key: "manage_emoji",
            label: "Manage emoji and sounds",
            description: "Add, rename and delete the server's custom emoji and soundboard sounds. This server is an \
                          older version, so they can't be given separately.",
            parent: Some(Permissions::SERVER_MANAGEMENT),
            is_parent: false,
        };
        (self.supports(SOUNDBOARD_SINCE) && !self.supports(MANAGE_SOUNDBOARD_SINCE)).then_some(OLDER)
    }
}

impl State {
    pub fn open_soundboard(&mut self) {
        self.soundboard.open = self
            .voice_server()
            .filter(|sv| sv.supports(SOUNDBOARD_SINCE))
            .and_then(|sv| Some((sv.bookmark.id, sv.my_voice_channel()?)));
    }

    pub fn close_soundboard(&mut self) {
        self.soundboard.open = None;
    }

    /// Plays a sound to everyone in your voice channel.
    fn play_sound(&mut self, sound: SoundId) {
        let Some(server) = self.voice_server().map(|sv| sv.bookmark.id) else { return };
        self.command(Command::Send { server, msg: ClientMsg::PlaySound { sound } });
    }

    /// Your entry sound on the server you're in voice on, or `None` for the join chime.
    fn set_entry_sound(&mut self, sound: Option<SoundId>) {
        let Some(server) = self.voice_server().map(|sv| sv.bookmark.id) else { return };
        self.command(Command::Send { server, msg: ClientMsg::SetEntrySound { sound } });
    }

    pub fn pick_sound(&mut self, tx: &mut Tx) {
        let Some(server) = self.current().map(|sv| sv.bookmark.id) else { return };
        let mut options = rune::FileDialogOptions::new().filter("Audio", fireside_core::sound::EXTENSIONS);
        options.title = "Choose a sound".into();
        self.pick_file(tx, options, move |s, picked| {
            let picked = match picked {
                Ok(picked) => picked,
                Err(why) => {
                    s.error = Some(why);
                    return;
                }
            };
            match fireside_core::sound::from_file(picked.bytes) {
                Ok(clip) => s.admin_on(server, AdminAction::AddSound { name: name_from_file(&picked.stem), clip }),
                Err(why) => s.error = Some(why),
            }
        });
    }

    pub fn start_sound_rename(&mut self, sound: &Sound, tx: &mut Tx) {
        let mut edit = TextEdit::new(&sound.name);
        edit.set_selection(0, sound.name.len());
        self.soundboard.renaming = Some((sound.id, edit));
        tx.focus_when_shown(RENAME, false);
    }

    /// Saves the rename being typed.
    pub fn finish_sound_rename(&mut self) {
        let Some((id, edit)) = self.soundboard.renaming.take() else { return };
        let Some(name) = limits::clean_name(&edit.text) else {
            self.error = Some("Sound names are 1 to 32 characters.".into());
            self.soundboard.renaming = Some((id, edit));
            return;
        };
        let unchanged = self.current().is_some_and(|sv| sounds(sv).iter().any(|x| x.id == id && x.name == name));
        if !unchanged {
            self.admin(AdminAction::RenameSound { sound: id, name });
        }
    }
}

const RENAME: &str = "server/sound-rename";

// ---------------------------------------------------------------------------------------------
// Voice panel

/// The voice panel's soundboard button, on servers that have soundboards.
pub fn voice_button(s: &State, p: &Palette) -> Option<El> {
    s.voice_server().filter(|sv| sv.supports(SOUNDBOARD_SINCE))?;
    Some(icon_button("me/soundboard", &icons::MUSIC_NOTE, "Soundboard", p.muted, p).on_press(
        |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.open_soundboard()
        },
    ))
}

const DIALOG_W: f32 = 480.0;
/// The narrowest a sound tile gets: three to a row in the full-width dialog, fewer in a narrow one.
const MIN_TILE_W: f32 = 130.0;

/// The soundboard dialog over everything, while it's open.
pub fn overlay(s: &State, p: &Palette) -> Option<El> {
    let (server, channel) = s.soundboard.open?;
    let server = s.voice_server().filter(|sv| sv.bookmark.id == server)?;
    let channel = server.my_voice_channel().filter(|id| *id == channel).and_then(|id| server.channel(id))?;
    let list = sounds(server);
    let entry = server.me().and_then(|u| u.entry_sound).filter(|id| list.iter().any(|x| x.id == *id));
    let blocked = cant_play(s, server);

    let subtitle = text(format!("Everyone in {} hears what you play.", channel.name)).truncate_fade();
    let header = panel_header("soundboard", "Soundboard", subtitle, State::close_soundboard, p);

    let mut grid = el().w_full().auto_fill_columns(MIN_TILE_W).gap(8.0);
    for sound in list {
        grid = grid.child(tile(sound, entry == Some(sound.id), blocked.is_some(), server.timed_out(), p));
    }
    let body = if list.is_empty() {
        let hint = if server.can_manage_sounds() {
            "This server has no sounds yet. Add some in Server settings → Soundboard."
        } else if server.supports(MANAGE_SOUNDBOARD_SINCE) {
            "This server has no sounds yet. Someone who can manage the soundboard can add some."
        } else {
            "This server has no sounds yet. Someone who can manage emoji and sounds can add some."
        };
        text(hint).key("soundboard/empty").font(theme::BODY).color(p.faint).w_full().wrap()
    } else {
        col().key("soundboard/grid").w_full().max_h(360.0).shrink().scroll(ScrollSpec::default()).child(grid)
    };

    let entry_words = match entry.and_then(|id| list.iter().find(|x| x.id == id)) {
        Some(sound) => {
            format!("Your entry sound here is “{}”. Press its star again to go back to the chime.", sound.name)
        }
        None => "Star a sound to play it instead of the chime when you join voice here.".to_owned(),
    };
    let mut dialog =
        panel("soundboard", "Soundboard", DIALOG_W, State::close_soundboard, p).max_w_full().max_h_full().child(header);
    if let Some(why) = blocked {
        dialog = dialog.child(text(why).font(theme::LABEL).color(p.warn).w_full().wrap());
    }
    let footer = text(entry_words).key("soundboard/footer").font(theme::LABEL).color(p.faint).w_full().wrap_anywhere();
    dialog = dialog.child(body).children((!server.timed_out()).then_some(footer));
    Some(panel_over_everything("soundboard", dialog).padding(16.0))
}

/// One sound in the dialog: press to play it, star it to make it your entry sound.
fn tile(sound: &Sound, is_entry: bool, blocked: bool, timed_out: bool, p: &Palette) -> El {
    let id = sound.id;
    let play = row()
        .key(format!("soundboard/play-{id}"))
        .role("button")
        .label(format!("Play {}", sound.name))
        .help(format!("Play “{}” to everyone in the channel", sound.name))
        .grow(1.0)
        .shrink()
        .h(40.0)
        .pl(10.0)
        .gap(6.0)
        .center_y()
        .child(icon(&icons::PLAY, 16.0).color(if blocked { p.faint } else { p.accent }))
        .child(text(sound.name.clone()).font(theme::LABEL).color(p.text).truncate_fade().shrink())
        .disabled(blocked)
        .on_press(move |s: &mut State| s.play_sound(id));
    let (glyph, color, help) = if is_entry {
        (&icons::STAR, p.warn, "Your entry sound. Press to go back to the join chime.")
    } else {
        (&icons::STAR_OUTLINE, p.faint, "Play this instead of the join chime when you join voice here")
    };
    let mut star = icon_button(&format!("soundboard/entry-{id}"), glyph, help, color, p);
    if timed_out {
        star = star.disabled(true).dim(0.4).help("You're timed out, so you can't change your entry sound");
    }
    let star = star.on_press(move |s: &mut State| s.set_entry_sound((!is_entry).then_some(id)));
    row()
        .key(format!("soundboard/sound-{id}"))
        .w_full()
        .h(40.0)
        .pr(4.0)
        .center_y()
        .radius(8.0)
        .fill(p.raised)
        .hover_fill(p.selected)
        .border(1.0, if is_entry { p.warn } else { Color::TRANSPARENT })
        .child(play)
        .child(star)
}

// ---------------------------------------------------------------------------------------------
// Server settings

/// Server settings → Soundboard (needs Manage soundboard).
pub fn settings(s: &State, p: &Palette) -> El {
    let Some(server) = s.current() else { return col() };
    let list = sounds(server);
    let full = list.len() >= limits::MAX_SOUNDS;
    let header = row()
        .w_full()
        .gap(16.0)
        .center_y()
        .child(
            col().grow(1.0).shrink().gap(6.0).child(text("Upload sounds").font(theme::TITLE).color(p.text)).child(
                text(format!(
                    "Everyone in a voice channel can play them, and pick one as their entry sound. MP3, WAV, \
                     Ogg Vorbis or FLAC; only the first 5 seconds are kept. {} of {} used.",
                    list.len(),
                    limits::MAX_SOUNDS
                ))
                .font(theme::LABEL)
                .color(p.faint)
                .wrap(),
            ),
        )
        .child(
            button("server/sound-upload", "Upload sound", Kind::Primary, p)
                .disabled(full)
                .on_press(|s: &mut State, tx: &mut Tx| s.pick_sound(tx)),
        );

    let mut rows = col().w_full().gap(2.0);
    if list.is_empty() {
        rows = rows.child(text("No sounds yet.").font(theme::BODY).color(p.faint).py(8.0));
    }
    for sound in list {
        let id = sound.id;
        let renaming = s.soundboard.renaming.as_ref().filter(|(r, _)| *r == id);
        let label = match renaming {
            Some((_, edit)) => input(edit, RENAME, "Sound name", "name", p)
                .single_line()
                .w(240.0)
                .on_edit(|s: &mut State| &mut s.soundboard.renaming.as_mut().expect("renaming").1)
                .on_submit(|s: &mut State, _: &mut Tx| s.finish_sound_rename())
                .on_escape(|s: &mut State, _: &mut Tx| s.soundboard.renaming = None),
            None => text(sound.name.clone()).font(theme::BODY).color(p.text).single_line(),
        };
        let (clip, editing) = (sound.clip, sound.clone());
        rows = rows.child(
            row()
                .key(format!("server/sound-{id}"))
                .w_full()
                .h(48.0)
                .px(8.0)
                .gap(14.0)
                .center_y()
                .radius(8.0)
                .hover_fill(p.hover)
                .child(
                    icon_button(
                        &format!("server/sound-{id}/preview"),
                        &icons::PLAY,
                        "Listen (only you hear it)",
                        p.accent,
                        p,
                    )
                    .on_press(move |s: &mut State| s.command(Command::PreviewSound(clip))),
                )
                .child(el().grow(1.0).shrink().child(label))
                .child(icon_button(&format!("server/sound-{id}/rename"), &icons::EDIT, "Rename", p.muted, p).on_press(
                    move |s: &mut State, tx: &mut Tx| {
                        if s.soundboard.renaming.as_ref().is_some_and(|(r, _)| *r == editing.id) {
                            s.finish_sound_rename();
                        } else {
                            s.start_sound_rename(&editing, tx);
                        }
                    },
                ))
                .child(
                    icon_button(&format!("server/sound-{id}/delete"), &icons::TRASH, "Delete", p.danger, p)
                        .on_press(move |s: &mut State| s.admin(AdminAction::DeleteSound { sound: id })),
                ),
        );
    }
    card(p).child(header).child(el().w_full().h(1.0).fill(p.separator)).child(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_uploads_after_the_file() {
        assert_eq!(name_from_file("air_horn-final"), "air horn final");
        assert_eq!(name_from_file("  "), "sound");
        assert_eq!(name_from_file(&"x".repeat(80)).chars().count(), limits::MAX_NAME_CHARS);
    }

    use fireside_proto::{Role, ServerMsg};
    use rune::{Env, Runtime};

    /// A quarter of a second of a tone, as a WAV file.
    fn wav() -> Vec<u8> {
        let samples = (0..12_000).flat_map(|i| (((i as f32 * 0.06).sin() * 8_000.0) as i16).to_le_bytes());
        let data: Vec<u8> = samples.collect();
        let mut file = b"RIFF".to_vec();
        file.extend((36 + data.len() as u32).to_le_bytes());
        file.extend(b"WAVEfmt ");
        file.extend(16u32.to_le_bytes());
        file.extend([1, 0, 1, 0]);
        file.extend(48_000u32.to_le_bytes());
        file.extend(96_000u32.to_le_bytes());
        file.extend([2, 0, 16, 0]);
        file.extend(b"data");
        file.extend((data.len() as u32).to_le_bytes());
        file.extend(data);
        file
    }

    #[test]
    fn a_sound_goes_to_the_server_it_was_picked_for() {
        use crate::test_support::{come_back, with_app};
        use fireside_core::Command;

        let mut s = crate::offline_state();
        crate::demo(&mut s);
        let asked = s.current().unwrap().bookmark.id;
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        let app = with_app(&mut rt);
        rt.update(|s, tx| s.pick_sound(tx));
        let file = rune::FileHandle::from_bytes("air horn.wav", wav());
        rt.resolve_file_dialog_handles(Some(vec![file])).unwrap();
        rt.frame(0.0);
        rt.update(|s, _| s.select(1));
        assert_ne!(rt.state.current().unwrap().bookmark.id, asked);
        let mut added = || {
            std::iter::from_fn(|| commands.try_recv().ok()).find_map(|c| match c {
                Command::Send { server, msg: ClientMsg::Admin(AdminAction::AddSound { name, .. }) } => {
                    Some((server, name))
                }
                _ => None,
            })
        };
        assert_eq!(added(), None, "it's read elsewhere, as it may be on a slow drive");
        come_back(&mut rt, &app);
        assert_eq!((added(), &rt.state.error), (Some((asked, "air horn".to_owned())), &None));
    }

    use crate::state::{Page, ServerTab};
    use crate::{ADMIN, MEMBER, keeper};

    /// Both, on a server from before they were split.
    const OLDER: u32 = MANAGE_SOUNDBOARD_SINCE - 1;

    fn run(s: State) -> Runtime<State> {
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    /// Which of the Emoji and Soundboard tabs server settings lists.
    fn tabs(rt: &Runtime<State>) -> (bool, bool) {
        let has = |tab: &str| rt.find(&format!("server-settings/tab-{tab}")).is_some();
        (has("Emoji"), has("Soundboard"))
    }

    #[test]
    fn tabs_and_hints_follow_each_permission() {
        use Permissions as P;
        const ADD: &str = "Add some in Server settings";
        const ASK: &str = "Someone who can manage the soundboard can add some";
        const ASK_OLDER: &str = "Someone who can manage emoji and sounds can add some";
        let new = MANAGE_SOUNDBOARD_SINCE;
        for (protocol, perms, mine, want, hint) in [
            (new, P::NONE, MEMBER, (false, false), ASK),
            (new, P::MANAGE_EMOJI, MEMBER, (true, false), ASK),
            (new, P::MANAGE_SOUNDBOARD, MEMBER, (false, true), ADD),
            (new, P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD, MEMBER, (true, true), ADD),
            (new, P::SERVER_MANAGEMENT, MEMBER, (true, true), ADD),
            (new, P::NONE, ADMIN, (true, true), ADD),
            // There Manage emoji is for both, and the new one means nothing.
            (OLDER, P::NONE, MEMBER, (false, false), ASK_OLDER),
            (OLDER, P::MANAGE_EMOJI, MEMBER, (true, true), ADD),
            (OLDER, P::MANAGE_SOUNDBOARD, MEMBER, (false, false), ASK_OLDER),
            (OLDER, P::SERVER_MANAGEMENT, MEMBER, (true, true), ADD),
            (OLDER, P::NONE, ADMIN, (true, true), ADD),
            (SOUNDBOARD_SINCE - 1, P::MANAGE_EMOJI, MEMBER, (true, false), ""),
        ] {
            let what = format!("{perms:?} as role {mine} on {protocol}");
            let mut s = crate::offline_state();
            keeper(&mut s, perms, mine);
            s.servers[0].protocol = protocol;
            s.servers[0].info.as_mut().unwrap().sounds.clear();
            s.open_server_settings(ServerTab::Local);
            let mut rt = run(s);
            assert_eq!(tabs(&rt), want, "{what}");

            rt.state.close_settings();
            rt.state.open_soundboard();
            rt.invalidate();
            rt.frame(0.0);
            let said = format!("{:?}", rt.accessibility_tree());
            for text in [ADD, ASK, ASK_OLDER] {
                assert_eq!(said.contains(text), text == hint, "{what}: {text}");
            }
        }
    }

    #[test]
    fn a_rename_left_open_isnt_for_another_server() {
        let mut s = crate::offline_state();
        keeper(&mut s, Permissions::MANAGE_EMOJI | Permissions::MANAGE_SOUNDBOARD, MEMBER);
        s.open_server_settings(ServerTab::Soundboard);
        let sound = sounds_of(&s)[0].clone();
        s.start_sound_rename(&sound, &mut Tx::default());
        s.start_emoji_rename("campfire", &mut Tx::default());
        s.close_settings();
        s.select(1);
        s.open_server_settings(ServerTab::Soundboard);
        assert!(s.soundboard.renaming.is_none() && s.emoji_admin.renaming.is_none());
    }

    /// Server settings open on the first thing you can do there.
    #[test]
    fn settings_open_on_the_only_thing_you_manage() {
        use Permissions as P;
        for (perms, tab) in [
            (P::MANAGE_EMOJI, ServerTab::Emoji),
            (P::MANAGE_SOUNDBOARD, ServerTab::Soundboard),
            (P::MANAGE_SOUNDBOARD | P::MANAGE_ROLES, ServerTab::Roles),
            (P::MANAGE_WEBHOOKS, ServerTab::Integrations),
            (P::NONE, ServerTab::Local),
        ] {
            let mut s = crate::offline_state();
            keeper(&mut s, perms, MEMBER);
            assert_eq!(s.servers[0].default_settings_tab(), tab);
        }
    }

    #[test]
    fn losing_a_permission_puts_its_open_page_away() {
        use Permissions as P;
        let (emoji, sounds) = ("server/emoji-upload", "server/sound-upload");
        for (tab, mine, other, page, other_tab) in [
            (ServerTab::Soundboard, P::MANAGE_SOUNDBOARD, P::MANAGE_EMOJI, sounds, (true, false)),
            (ServerTab::Emoji, P::MANAGE_EMOJI, P::MANAGE_SOUNDBOARD, emoji, (false, true)),
        ] {
            let mut s = crate::offline_state();
            keeper(&mut s, mine | other, MEMBER);
            s.open_server_settings(tab);
            let sound = sounds_of(&s)[0].clone();
            let mut rt = run(s);
            if tab == ServerTab::Soundboard {
                rt.click(&format!("server/sound-{}/rename", sound.id));
                rt.frame(0.0);
                assert!(rt.find(RENAME).is_some());
            }
            let give = |rt: &mut Runtime<State>, perms| {
                let mut roles: Vec<Role> = rt.state.servers[0].roles.clone();
                roles.iter_mut().find(|r| r.id == MEMBER).unwrap().permissions = perms;
                let event = fireside_core::ServerEvent::Message(ServerMsg::RolesUpdated(roles));
                rt.state.apply(fireside_core::Event::Server { server: 1, event });
                rt.invalidate();
                rt.frame(0.0);
            };
            let title = |rt: &Runtime<State>, title: &str| rt.find(&format!("settings/page-{title}")).is_some();
            assert!(rt.find(page).is_some() && !title(&rt, "This device"));

            // The other one going changes nothing here.
            give(&mut rt, mine);
            assert!(rt.find(page).is_some());
            // This one going leaves none of its controls, and says where you are now.
            give(&mut rt, other);
            assert!(rt.find(emoji).is_none() && rt.find(sounds).is_none() && rt.find(RENAME).is_none());
            assert!(title(&rt, "This device"));
            assert_eq!(tabs(&rt), other_tab);
            assert_eq!(rt.state.servers[0].shown_tab(tab), ServerTab::Local);
            // Back again, so is the page.
            give(&mut rt, mine);
            assert!(rt.find(page).is_some());
            assert_eq!(rt.state.page, Page::ServerSettings(tab));
        }
    }

    fn sounds_of(s: &State) -> &[Sound] {
        sounds(&s.servers[0])
    }

    /// The Roles tab names and saves what the server on screen has.
    #[test]
    fn roles_offer_the_permissions_this_server_has() {
        use Permissions as P;
        let (emoji, soundboard) = ("roles/perm-manage_emoji", "roles/perm-manage_soundboard");
        let open = |protocol| {
            let mut s = crate::offline_state();
            keeper(&mut s, P::NONE, ADMIN);
            s.servers[0].protocol = protocol;
            s.open_server_settings(ServerTab::Roles);
            s.select_role(MEMBER);
            let (core, rx) = fireside_core::CoreHandle::detached();
            s.core = Some(core);
            let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 2400.0), Env::new(true, 1.0));
            rt.frame(0.0);
            (rt, rx)
        };
        for (protocol, label, others, both) in [
            (MANAGE_SOUNDBOARD_SINCE, "Manage emojis", ["Manage emoji and sounds", "older version, so they"], true),
            (OLDER, "Manage emoji and sounds", ["Manage emojis", "Manage soundboard"], false),
            // No sounds there at all.
            (SOUNDBOARD_SINCE - 1, "Manage emojis", ["Manage emoji and sounds", "Manage soundboard"], false),
        ] {
            let (mut rt, mut rx) = open(protocol);
            let said = format!("{:?}", rt.accessibility_tree());
            assert!(said.contains(label), "{protocol}: {label}");
            for other in others {
                assert!(!said.contains(other), "{protocol}: {other}");
            }
            assert_eq!(rt.find(soundboard).is_some(), both, "{protocol}");

            let mut saves = |rt: &mut Runtime<State>, key: &str| {
                rt.click(key);
                rt.frame(0.0);
                rt.click("roles/save");
                rt.frame(0.0);
                let mut saved = None;
                while let Ok(Command::Send { msg, .. }) = rx.try_recv() {
                    // The server takes it, and answers what's asked after it.
                    let answer = match msg {
                        ClientMsg::Admin(AdminAction::UpdateRole { permissions, .. }) => {
                            saved = Some(permissions);
                            let mut roles = rt.state.servers[0].roles.clone();
                            roles.iter_mut().find(|r| r.id == MEMBER).unwrap().permissions = permissions;
                            ServerMsg::RolesUpdated(roles)
                        }
                        ClientMsg::FetchUser { uid } => ServerMsg::UserUnknown { uid },
                        _ => continue,
                    };
                    rt.update(|s, _| {
                        s.apply(fireside_core::Event::Server {
                            server: 1,
                            event: fireside_core::ServerEvent::Message(answer),
                        })
                    });
                    rt.frame(0.0);
                }
                saved
            };
            assert_eq!(saves(&mut rt, emoji), Some(P::MANAGE_EMOJI), "{protocol}");
            if both {
                assert_eq!(saves(&mut rt, soundboard), Some(P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD));
                assert_eq!(saves(&mut rt, emoji), Some(P::MANAGE_SOUNDBOARD));
            }
        }
    }

    /// A role open in the editor while its server updates: saving it afterwards keeps what the
    /// update gave it.
    #[test]
    fn a_role_left_open_follows_the_server_updating() {
        use Permissions as P;
        let mut s = crate::offline_state();
        keeper(&mut s, P::MANAGE_EMOJI, ADMIN);
        s.servers[0].protocol = OLDER;
        s.open_server_settings(ServerTab::Roles);
        s.select_role(MEMBER);
        let sv = &s.servers[0];
        let (info, channels, users) = (sv.info.clone().unwrap(), sv.channels.clone(), sv.users.clone());
        let mut roles = sv.roles.clone();
        let both = P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD;
        roles.iter_mut().find(|r| r.id == MEMBER).unwrap().permissions = both;
        let event = fireside_core::ServerEvent::Connected {
            version: MANAGE_SOUNDBOARD_SINCE,
            session: 1,
            info,
            roles,
            channels,
            users,
            categories: Vec::new(),
        };
        s.apply(fireside_core::Event::Server { server: 1, event });
        assert_eq!(s.role_mut().permissions, both);
    }

    /// The dialog's content stays inside its padding, and the dialog inside the window.
    #[test]
    fn dialog_content_keeps_its_insets() {
        let scenes: [fn(&mut State); 4] =
            [crate::soundboard_empty, crate::soundboard_empty_member, crate::soundboard_long, crate::soundboard_full];
        let sizes = [(1240.0, 700.0, 3), (400.0, 700.0, 2), (940.0, 560.0, 3), (320.0, 400.0, 1)];
        for (n, scene) in scenes.into_iter().enumerate() {
            for (window_w, window_h, columns) in sizes {
                let mut s = crate::offline_state();
                scene(&mut s);
                let view = |s: &State, _: &mut rune::Cx<State>| {
                    el().w_full().h_full().child(overlay(s, &theme::palette()).expect("open"))
                };
                let mut rt = rune::Runtime::new(s, view, (window_w, window_h), rune::Env::new(true, 1.0));
                rt.frame(0.0);
                let rect = |key: &str| rt.presented(key).unwrap_or_else(|| panic!("scene {n}: no {key}")).0;

                let [x, y, w, h] = rect("soundboard");
                assert!(x >= 16.0 && x + w <= window_w - 16.0, "scene {n} at {window_w}: dialog {x} + {w}");
                assert!(y >= 16.0 && y + h <= window_h - 16.0, "scene {n} at {window_h} high: dialog {y} + {h}");
                let body = if n < 2 { "soundboard/empty" } else { "soundboard/grid" };
                for key in [body, "soundboard/close", "soundboard/footer"] {
                    let [cx, cy, cw, ch] = rect(key);
                    let inside = cx >= x + 24.0 && cx + cw <= x + w - 24.0;
                    assert!(inside, "scene {n} at {window_w}: {key} {cx} + {cw} in {x} + {w}");
                    let inside = cy >= y + 24.0 && cy + ch <= y + h - 24.0;
                    assert!(inside, "scene {n} at {window_h} high: {key} {cy} + {ch} in {y} + {h}");
                }
                if n >= 2 {
                    // At least two rows of tiles show, clear of the footer.
                    let [_, gy, _, gh] = rect("soundboard/grid");
                    assert!(gh >= 88.0, "scene {n} at {window_w}x{window_h}: grid {gh} high");
                    assert!(gy + gh <= rect("soundboard/footer")[1], "scene {n} at {window_h} high: grid over footer");
                    let top = rect("soundboard/sound-1")[1];
                    let in_first_row = (1..=8).filter(|i| rect(&format!("soundboard/sound-{i}"))[1] == top).count();
                    assert_eq!(in_first_row, columns);
                }
            }
        }
    }
}
