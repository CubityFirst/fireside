//! The server's owner on this client: who it is, what being it unlocks, and handing it on. The
//! server decides for real (see [`fireside_proto::perms`]); these only pick which controls show.
//! Servers before [`fireside_proto::perms::OWNER_SINCE`] never name an owner, so nothing here
//! shows on them.

use fireside_proto::{Member, PERMISSIONS, Permissions, Role};

use crate::channel_admin::DialogKind;
use crate::state::{RoleEditor, Server, ServerTab, State, Status};

/// The member menu's entry for handing the server on.
pub const TRANSFER: &str = "transfer-ownership";

impl Server {
    /// Is `uid` the server's owner? The check for anything that goes by ownership.
    pub fn is_owner(&self, uid: &str) -> bool {
        self.owner.as_deref() == Some(uid)
    }

    /// Are you the server's owner?
    pub fn is_mine(&self) -> bool {
        self.me().is_some_and(|me| self.is_owner(&me.uid))
    }

    /// May you change `role`'s name, look and permissions?
    pub fn may_edit_role(&self, role: &Role) -> bool {
        self.hierarchy().may_edit_role(role, self.is_mine())
    }

    /// May you add `perms` to a role you may edit?
    pub fn may_add_permissions(&self, perms: Permissions) -> bool {
        self.hierarchy().may_add_permissions(perms, self.is_mine())
    }

    /// Why the server would refuse `draft`'s unsaved changes from you, if it would: what you may do
    /// can change while you're making them.
    pub fn refuses(&self, draft: &RoleEditor) -> Option<String> {
        // Also while reconnecting: what's sent then may go nowhere, and nothing says so.
        if self.status != Status::Online {
            return Some("You're not connected to this server right now. You can save once you are.".to_owned());
        }
        if !self.role(draft.id).is_some_and(|r| self.may_edit_role(r)) {
            return Some("You can't change this role any more, so these changes can't be saved.".to_owned());
        }
        if draft.icon != draft.base.icon && draft.icon.is_some_and(|i| self.icon_image(i).is_none()) {
            return Some("The emoji you picked as the icon was deleted. Pick another or remove it to save.".to_owned());
        }
        let added = draft.permissions.difference(draft.base.permissions);
        let lacking: Vec<&str> = PERMISSIONS
            .iter()
            .filter(|i| added.contains(i.perm) && !self.may_add_permissions(i.perm))
            .map(|i| self.describe_permission(i).label)
            .collect();
        (!lacking.is_empty()).then(|| {
            format!("You can't give roles these permissions any more: {}. Turn them off to save.", lacking.join(", "))
        })
    }

    /// The member you'd make the owner, if `uid` is someone you can hand the server to.
    pub fn new_owner(&self, uid: &str) -> Option<&Member> {
        // Banned people aren't in the list.
        self.members.iter().flatten().find(|m| m.uid == uid).filter(|_| self.is_mine() && !self.is_owner(uid))
    }
}

impl State {
    /// After the server at `index` says who owns it. Unsaved changes to a role stay, and the role
    /// editor says if they can't be saved now; without Manage roles there's no editor to say it.
    pub fn owner_changed(&mut self, index: usize) {
        let editor = self.servers[index].can_open_tab(ServerTab::Roles);
        let Some(form) = self.settings_form(index) else { return };
        let draft = form.role.as_ref().filter(|r| !editor && r.dirty());
        form.lost_edits = draft.map(|r| {
            let role = &r.base.name;
            format!("You don't own this server any more, so your unsaved changes to the {role} role can't be saved.")
        });
    }

    /// Closes the dialog for handing on the server at `index` once it isn't yours or whoever would
    /// get it isn't a member, so it doesn't come back by itself if they do. Reconnecting counts:
    /// whose it is then comes later. A member list that isn't here yet says nothing.
    pub fn close_lost_transfer(&mut self, index: usize) {
        let server = &self.servers[index];
        if self.channel_dialog.open != Some((server.bookmark.id, DialogKind::TransferOwnership)) {
            return;
        }
        let gone = server.members.is_some() && server.new_owner(&self.channel_dialog.new_owner).is_none();
        if gone || !server.is_mine() {
            self.close_channel_dialog();
        }
    }

    /// Asks before handing the server to `uid`.
    pub fn confirm_transfer(&mut self, uid: &str) {
        if self.current().is_some_and(|s| s.new_owner(uid).is_some()) {
            self.open_channel_dialog(DialogKind::TransferOwnership);
            self.channel_dialog.new_owner = uid.to_owned();
        }
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::{Command, Event, ServerEvent};
    use fireside_proto::perms::OWNER_SINCE;
    use fireside_proto::{AdminAction, ClientMsg, PROTOCOL_VERSION, RoleId, ServerMsg};
    use rune::{Env, Runtime};

    use super::*;

    const ME: &str = "ember-uid-0000000000000000000";
    const HAZEL: &str = "Hazel-uid-0000000000000000000";

    fn window(scene: impl FnOnce(&mut State)) -> (Runtime<State>, impl FnMut() -> Vec<Command>) {
        let mut s = crate::offline_state();
        scene(&mut s);
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let rt = Runtime::new(s, crate::ui::view, (1240.0, 3000.0), Env::new(true, 1.0));
        (rt, move || std::iter::from_fn(|| commands.try_recv().ok()).collect())
    }

    fn owner_is(rt: &mut Runtime<State>, uid: Option<&str>) {
        let msg = ServerMsg::ServerOwner { uid: uid.map(str::to_owned) };
        rt.update(|s, _| s.apply(Event::Server { server: 1, event: ServerEvent::Message(msg) }));
        rt.frame(1.0);
    }

    fn click(rt: &mut Runtime<State>, key: &str) {
        rt.frame(1.0);
        assert!(rt.find(key).is_some(), "{key} is shown");
        rt.click(key);
        rt.frame(1.0);
    }

    fn admin_actions(commands: Vec<Command>) -> Vec<AdminAction> {
        commands
            .into_iter()
            .filter_map(|c| match c {
                Command::Send { msg: ClientMsg::Admin(action), .. } => Some(action),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn only_the_owner_gets_an_unlocked_top_role() {
        // Holding the top role, then nothing at all.
        for scene in [crate::roles_top as fn(&mut State), crate::roles_top_plain] {
            let (mut rt, mut sent) = window(scene);
            owner_is(&mut rt, Some(HAZEL));
            click_does_nothing(&mut rt);
            owner_is(&mut rt, Some(ME));
            rt.update(|s, _| {
                s.open_server_settings(ServerTab::Roles);
                s.select_role(1);
            });
            rt.frame(1.0);
            // Every switch the server would take from the owner works, and only those.
            let server = rt.state.current().unwrap();
            assert!(PERMISSIONS.iter().all(|i| server.may_add_permissions(i.perm)));
            assert!(rt.find("roles/delete").is_none() && rt.find("roles/move-down").is_none(), "those go by rank");
            click(&mut rt, "roles/perm-administrator");
            click(&mut rt, "roles/perm-ban_members");
            click(&mut rt, "roles/save");
            let actions = admin_actions(sent());
            let [AdminAction::UpdateRole { role: 1, permissions, .. }] = actions.as_slice() else {
                panic!("{actions:?}")
            };
            assert_eq!(*permissions, Permissions::BAN_MEMBERS);

            // Handed on, it locks again at once, unsaved edits and all.
            click(&mut rt, "roles/perm-kick_members");
            assert!(rt.find("roles/save-bar").is_some());
            owner_is(&mut rt, Some(HAZEL));
            click_does_nothing(&mut rt);
            rt.update(|s, _| s.save_role());
            assert_eq!(admin_actions(sent()), []);
        }
    }

    fn draft(rt: &Runtime<State>) -> &RoleEditor {
        rt.state.server_form.as_ref().and_then(|f| f.role.as_ref()).unwrap()
    }

    /// Is a role save still on its way to the first server?
    fn saving(rt: &Runtime<State>) -> bool {
        rt.state.servers[0].role_save.is_some()
    }

    fn notice(rt: &Runtime<State>) -> Option<&str> {
        rt.state.server_form.as_ref().and_then(|f| f.notice.as_deref())
    }

    fn lost_edits(rt: &Runtime<State>) -> Option<&str> {
        rt.state.server_form.as_ref().and_then(|f| f.lost_edits.as_deref())
    }

    /// The server's roles, with `change` made to `id`: as someone else would.
    fn changed(rt: &Runtime<State>, id: RoleId, change: impl FnOnce(&mut Role)) -> Vec<Role> {
        let mut roles = rt.state.servers[0].roles.clone();
        change(roles.iter_mut().find(|r| r.id == id).unwrap());
        roles
    }

    fn roles_are(rt: &mut Runtime<State>, roles: Vec<Role>) {
        let event = ServerEvent::Message(ServerMsg::RolesUpdated(roles));
        rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
        rt.frame(1.0);
    }

    /// Loses the connection and gets it back, with `roles` on the server by then. Who owns it
    /// comes after, if anyone does.
    fn reconnect(rt: &mut Runtime<State>, version: u32, roles: Vec<Role>) {
        let lost = ServerEvent::Disconnected { reason: "timed out".into() };
        let connected = connected(rt, version, roles);
        for event in [lost, connected] {
            rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
            rt.frame(1.0);
        }
    }

    /// What the first server says on connecting.
    fn connected(rt: &Runtime<State>, version: u32, roles: Vec<Role>) -> ServerEvent {
        let s = &rt.state.servers[0];
        ServerEvent::Connected {
            version,
            session: s.session.unwrap(),
            info: s.info.clone().unwrap(),
            roles,
            channels: s.channels.clone(),
            users: s.users.clone(),
            categories: s.categories.clone(),
        }
    }

    /// The one role update sent.
    fn saved(commands: Vec<Command>) -> Role {
        let mut actions = admin_actions(commands);
        assert_eq!(actions.len(), 1, "{actions:?}");
        let Some(AdminAction::UpdateRole { role: id, name, color, permissions, hoist, mentionable, icon, color_end }) =
            actions.pop()
        else {
            panic!("not a role update")
        };
        Role { id, name, color, permissions, position: 0, hoist, mentionable, icon, color_end }
    }

    /// Saves the open role with the button: what was sent, and what ends it, for [`over`]: the
    /// question an older server is asked, or the role.
    fn save(rt: &mut Runtime<State>, sent: &mut impl FnMut() -> Vec<Command>) -> (Role, String) {
        sent();
        click(rt, "roles/save");
        let mut commands = sent();
        let asks = !rt.state.current().unwrap().supports(fireside_proto::role_icon::SINCE);
        let question = commands.pop_if(|_| asks).map(|c| match c {
            Command::Send { msg: ClientMsg::FetchUser { uid }, .. } => uid,
            _ => panic!("nothing asked after the save"),
        });
        let role = saved(commands);
        let end = question.unwrap_or_else(|| role.id.to_string());
        (role, end)
    }

    /// The server says a save is over.
    fn over(rt: &mut Runtime<State>, end: &str) {
        let event = ServerEvent::Message(match end.parse() {
            Ok(role) => ServerMsg::RoleUpdateDone { role },
            Err(_) => ServerMsg::UserUnknown { uid: end.to_owned() },
        });
        rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
        rt.frame(1.0);
        assert!(rt.state.known_users.is_empty());
    }

    /// Changes the open role once more and saves it, which only works with no save on its way.
    fn save_works(rt: &mut Runtime<State>, sent: &mut impl FnMut() -> Vec<Command>) {
        rt.update(|s, _| s.toggle_role_permission(Permissions::KICK_MEMBERS));
        let unsupported = rt.state.servers[0].unsupported_permissions();
        let permissions = draft(rt).permissions.difference(unsupported);
        assert_eq!(save(rt, sent).0.permissions, permissions);
    }

    #[test]
    fn permissions_an_older_server_lacks_are_left_alone() {
        // Everything the oldest servers know: a permission added since has to say when.
        let server = |protocol: u32| {
            let mut s = crate::offline_state();
            crate::roles_top(&mut s);
            s.servers[0].protocol = protocol;
            s.servers[0].unsupported_permissions()
        };
        let oldest = Permissions(0x0007_0707_0F1F_0F3F);
        assert_eq!(Permissions::ALL.difference(server(fireside_proto::MIN_PROTOCOL_VERSION)), oldest);
        assert_eq!(server(PROTOCOL_VERSION), Permissions::NONE);

        let new = [
            (Permissions::VIEW_CHANNELS, "roles/perm-view_channels"),
            (Permissions::PIN_MESSAGES, "roles/perm-pin_messages"),
            (Permissions::ADD_REACTIONS, "roles/perm-add_reactions"),
            (Permissions::ATTACH_FILES, "roles/perm-attach_files"),
            (Permissions::MANAGE_SOUNDBOARD, "roles/perm-manage_soundboard"),
            (Permissions::MANAGE_WEBHOOKS, "roles/perm-manage_webhooks"),
        ];
        // From a version after this one, and from before the server was put back to 23.
        let unknown = Permissions(1 << 60);
        for id in [3, fireside_proto::EVERYONE_ROLE] {
            let (mut rt, mut sent) = window(crate::roles_top);
            rt.update(|s, _| s.select_role(id));
            rt.frame(1.0);
            assert!(new.iter().all(|(_, key)| rt.find(key).is_some()));
            let theirs = changed(&rt, id, |r| {
                r.permissions = unknown | Permissions::VIEW_CHANNELS | Permissions::SPEAK;
            });
            reconnect(&mut rt, 23, theirs);
            for (perm, key) in new {
                assert!(rt.find(key).is_none(), "{key}");
                rt.update(|s, _| s.toggle_role_permission(perm));
            }
            assert!(!draft(&rt).dirty());

            // The server keeps what it doesn't know, so what it has isn't what it was sent.
            click(&mut rt, "roles/perm-ban_members");
            let (role, end) = save(&mut rt, &mut sent);
            assert_eq!(role.permissions, unknown | Permissions::SPEAK | Permissions::BAN_MEMBERS);
            let accepted = changed(&rt, id, |r| r.permissions |= Permissions::BAN_MEMBERS);
            roles_are(&mut rt, accepted);
            over(&mut rt, &end);
            assert!(!draft(&rt).dirty());
            let theirs = changed(&rt, id, |r| r.permissions |= Permissions::MUTE_MEMBERS);
            roles_are(&mut rt, theirs);
            assert!(!draft(&rt).dirty() && draft(&rt).permissions.has(Permissions::MUTE_MEMBERS));
            assert!(draft(&rt).permissions.has(unknown | Permissions::VIEW_CHANNELS));
            save_works(&mut rt, &mut sent);
        }
    }

    #[test]
    fn unsaved_changes_an_older_server_cant_take_are_settled_on_connecting() {
        for on_its_way in [false, true] {
            let (mut rt, mut sent) = window(crate::roles_top);
            rt.update(|s, _| {
                s.select_role(3);
                s.toggle_role_permission(Permissions::VIEW_CHANNELS);
                s.toggle_role_permission(Permissions::BAN_MEMBERS);
            });
            if on_its_way {
                save(&mut rt, &mut sent);
            }
            let before = rt.state.servers[0].roles.clone();
            reconnect(&mut rt, 23, before);
            let has = rt.state.servers[0].role(3).unwrap().permissions;
            assert_eq!(draft(&rt).permissions.0 ^ has.0, Permissions::BAN_MEMBERS.0, "still unsaved, and only that");
            let (role, end) = save(&mut rt, &mut sent);
            assert!(!role.permissions.has(Permissions::VIEW_CHANNELS));
            let accepted = changed(&rt, 3, |r| r.permissions = role.permissions);
            roles_are(&mut rt, accepted);
            over(&mut rt, &end);
            assert!(!draft(&rt).dirty());
            save_works(&mut rt, &mut sent);
        }
    }

    #[test]
    fn a_second_save_waits_for_the_first() {
        // The first is accepted, or refused.
        for accepted in [true, false] {
            let (mut rt, mut sent) = window(crate::roles_top_owner);
            rt.update(|s, _| {
                s.select_role(3);
                s.toggle_role_permission(Permissions::BAN_MEMBERS);
            });
            let (first, end) = save(&mut rt, &mut sent);
            // Undone, and something else changed, before the answer.
            click(&mut rt, "roles/perm-ban_members");
            click(&mut rt, "roles/mentionable");
            let mentionable = draft(&rt).mentionable;
            assert!(draft(&rt).dirty());
            let disabled = |rt: &Runtime<State>| rt.find_all_by_role("button", "Save changes")[0].disabled;
            assert!(disabled(&rt));
            rt.update(|s, _| s.save_role());
            assert!(sent().is_empty(), "nothing while the first is on its way");

            if accepted {
                let roles = changed(&rt, 3, |r| r.permissions = first.permissions);
                roles_are(&mut rt, roles);
            } else {
                refusal(&mut rt, "no");
            }
            over(&mut rt, &end);
            assert!(!disabled(&rt));
            // Both changes are still there and unsaved, less an undo of what never was.
            let d = draft(&rt);
            assert!(!d.permissions.has(Permissions::BAN_MEMBERS) && d.mentionable == mentionable && d.dirty());
            assert_eq!(d.flipped(Permissions::BAN_MEMBERS), accepted);

            // The second is refused: that loses nothing either.
            let (second, end) = save(&mut rt, &mut sent);
            assert!(!second.permissions.has(Permissions::BAN_MEMBERS) && second.mentionable == mentionable);
            refusal(&mut rt, "no");
            over(&mut rt, &end);
            let d = draft(&rt);
            assert!(!d.permissions.has(Permissions::BAN_MEMBERS) && d.mentionable == mentionable && d.dirty());
            assert_eq!(d.flipped(Permissions::BAN_MEMBERS), accepted);
            save_works(&mut rt, &mut sent);
        }
    }

    type Reopen = fn(&mut State);

    /// Every way to leave the editor of role 3 and come back to it.
    const REOPEN: [(&str, Reopen); 4] = [
        ("clicked again", |s| s.select_role(3)),
        ("another role and back", |s| {
            s.select_role(2);
            s.select_role(3);
        }),
        ("settings closed and reopened", |s| {
            s.close_settings();
            s.open_server_settings(ServerTab::Roles);
            s.select_role(3);
        }),
        ("another server's settings and back", |s| {
            s.select(1);
            s.open_server_settings(ServerTab::Roles);
            s.select(0);
            s.open_server_settings(ServerTab::Roles);
            s.select_role(3);
        }),
    ];

    /// Role 3 has Ban members, and its editor is open on the first of two servers.
    fn with_ban_members(s: &mut State) {
        crate::roles_top_owner(s);
        s.servers[0].roles.iter_mut().find(|r| r.id == 3).unwrap().permissions = Permissions::BAN_MEMBERS;
        let first = &s.servers[0];
        let mut other = Server::new(first.bookmark.clone());
        other.bookmark.id = 2;
        (other.status, other.protocol, other.session) = (first.status.clone(), first.protocol, first.session);
        (other.users, other.roles, other.owner) = (first.users.clone(), first.roles.clone(), first.owner.clone());
        s.servers.truncate(1);
        s.servers.push(other);
        s.select_role(3);
    }

    #[test]
    fn a_save_on_its_way_outlasts_the_editor() {
        for (how, reopen) in REOPEN {
            for accepted in [true, false] {
                let (mut rt, mut sent) = window(with_ban_members);
                click(&mut rt, "roles/perm-ban_members");
                let (first, end) = save(&mut rt, &mut sent);
                assert_eq!(first.permissions, Permissions::NONE);
                rt.update(|s, _| reopen(s));
                rt.frame(1.0);
                // What was sent shows as saved, and nothing else goes out yet.
                assert!(!draft(&rt).dirty() && draft(&rt).permissions == Permissions::NONE, "{how}");
                sent();
                rt.update(|s, _| {
                    s.set_role_color(Some(0x112233));
                    s.save_role();
                });
                rt.frame(1.0);
                assert!(rt.find_all_by_role("button", "Save changes")[0].disabled, "{how}");
                assert_eq!(admin_actions(sent()), [], "{how}");

                // Someone else's change comes first. A save sends the whole role, so an accepted
                // one undoes it.
                let theirs = changed(&rt, 3, |r| r.hoist = !first.hoist);
                roles_are(&mut rt, theirs);
                rt.update(|s, _| {
                    reopen(s);
                    s.set_role_color(Some(0x112233));
                });
                if accepted {
                    let roles = changed(&rt, 3, |r| *r = Role { position: r.position, ..first.clone() });
                    roles_are(&mut rt, roles);
                } else {
                    refusal(&mut rt, "no");
                }
                over(&mut rt, &end);
                let d = draft(&rt);
                assert_eq!(d.flipped(Permissions::BAN_MEMBERS), !accepted, "{how}");
                assert_eq!((d.permissions, d.hoist), (Permissions::NONE, first.hoist != !accepted), "{how}");
                let (second, _) = save(&mut rt, &mut sent);
                assert_eq!((second.color, second.permissions), (Some(0x112233), Permissions::NONE), "{how}");
            }
        }
    }

    #[test]
    fn a_save_ends_with_another_role_open() {
        type End = fn(&mut Runtime<State>, &str);
        let ends: [(&str, End); 4] = [
            ("refused", |rt, end| {
                refusal(rt, "no");
                over(rt, end);
                assert_eq!(notice(rt), Some("no"));
                rt.update(|s, _| s.select_role(3));
                assert!(
                    !draft(rt).dirty() && draft(rt).permissions == Permissions::BAN_MEMBERS,
                    "as the server has it"
                );
            }),
            ("deleted", |rt, end| {
                let mut roles = rt.state.servers[0].roles.clone();
                roles.retain(|r| r.id != 3);
                roles_are(rt, roles);
                assert!(!saving(rt), "nothing's left to wait for");
                refusal(rt, "no such role");
                over(rt, end);
            }),
            ("reconnected", |rt, _| {
                let roles = rt.state.servers[0].roles.clone();
                reconnect(rt, PROTOCOL_VERSION, roles);
                owner_is(rt, Some(ME));
            }),
            ("identity switched", |rt, _| {
                let event = connected(rt, PROTOCOL_VERSION, rt.state.servers[0].roles.clone());
                rt.update(|s, _| s.apply(Event::IdentitySwitched));
                assert!(rt.state.server_form.is_none(), "the edits were the last one's");
                rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
                owner_is(rt, Some(ME));
                rt.update(|s, _| s.open_server_settings(ServerTab::Roles));
                rt.frame(1.0);
                assert!(!draft(rt).dirty());
            }),
        ];
        for (how, end) in ends {
            let (mut rt, mut sent) = window(with_ban_members);
            click(&mut rt, "roles/perm-ban_members");
            let (_, question) = save(&mut rt, &mut sent);
            rt.update(|s, _| {
                s.select_role(2);
                s.set_role_color(Some(0x112233));
                s.save_role();
            });
            assert_eq!(admin_actions(sent()), [], "one at a time, whichever role");
            assert!(saving(&rt), "{how}");
            let before = draft(&rt).permissions;
            end(&mut rt, &question);
            assert!(!saving(&rt), "{how}");
            if draft(&rt).id == 2 {
                let d = draft(&rt);
                assert!(d.parsed_color() == Some(Some(0x112233)) && d.permissions == before && d.dirty(), "{how}");
            }
            save_works(&mut rt, &mut sent);
        }
    }

    #[test]
    fn a_role_deleted_while_its_save_is_on_its_way_ends_it() {
        for (_, reopen) in REOPEN {
            let (mut rt, mut sent) = window(with_ban_members);
            click(&mut rt, "roles/perm-ban_members");
            let (_, end) = save(&mut rt, &mut sent);
            rt.update(|s, _| reopen(s));
            let mut roles = rt.state.servers[0].roles.clone();
            roles.retain(|r| r.id != 3);
            roles_are(&mut rt, roles);
            assert!(!saving(&rt) && draft(&rt).id != 3 && !draft(&rt).dirty());
            save_works(&mut rt, &mut sent);
            refusal(&mut rt, "no such role");
            over(&mut rt, &end);
            assert!(saving(&rt), "that was about the first");
        }
    }

    #[test]
    fn a_save_on_one_server_means_nothing_on_another() {
        let (mut rt, mut sent) = window(with_ban_members);
        click(&mut rt, "roles/perm-ban_members");
        let (_, end) = save(&mut rt, &mut sent);
        rt.update(|s, _| {
            s.select(1);
            s.open_server_settings(ServerTab::Roles);
            s.select_role(3);
        });
        rt.frame(1.0);
        // The same role id, and none of the first server's save.
        assert_eq!(draft(&rt).permissions, Permissions::BAN_MEMBERS);
        rt.update(|s, _| s.toggle_role_mentionable());
        let (role, _) = save(&mut rt, &mut sent);
        assert_eq!(role.permissions, Permissions::BAN_MEMBERS);
        // Each ends by its own answer, and only that.
        over(&mut rt, &end);
        assert!(!saving(&rt) && rt.state.servers[1].role_save.is_some());
        assert!(!draft(&rt).dirty() && draft(&rt).permissions == Permissions::BAN_MEMBERS);
        // Taking the server off the list takes its save along.
        rt.update(|s, _| s.remove_server(2));
        assert!(rt.state.servers.iter().all(|s| s.role_save.is_none()));
    }

    #[test]
    fn a_role_just_created_opens_while_another_is_being_saved() {
        let (mut rt, mut sent) = window(with_ban_members);
        rt.update(|s, _| s.create_role());
        click(&mut rt, "roles/perm-ban_members");
        let (first, end) = save(&mut rt, &mut sent);
        let mut roles = rt.state.servers[0].roles.clone();
        roles.push(Role { id: 9, name: "new role".into(), permissions: Permissions::NONE, ..roles[3].clone() });
        roles_are(&mut rt, roles);
        assert!(saving(&rt) && draft(&rt).id == 9 && !draft(&rt).dirty());
        let accepted = changed(&rt, 3, |r| r.permissions = first.permissions);
        roles_are(&mut rt, accepted);
        over(&mut rt, &end);
        assert!(draft(&rt).id == 9 && !draft(&rt).dirty());
        save_works(&mut rt, &mut sent);
    }

    #[test]
    fn saving_works_again_however_a_save_ends() {
        type End = fn(&mut Runtime<State>, &Role, &str);
        // Each with whether the edit is unsaved again.
        let ends: [(&str, bool, End); 9] = [
            ("accepted", false, |rt, role, end| {
                let roles = changed(rt, 1, |r| r.permissions = role.permissions);
                roles_are(rt, roles);
                over(rt, end);
            }),
            ("accepted, less what was changed", true, |rt, _, end| {
                let roles = rt.state.servers[0].roles.clone();
                roles_are(rt, roles);
                over(rt, end);
            }),
            ("accepted, and more changed since", false, |rt, role, end| {
                let roles = changed(rt, 1, |r| {
                    r.permissions = role.permissions;
                    r.name = "Theirs".into();
                });
                roles_are(rt, roles);
                over(rt, end);
                assert_eq!(draft(rt).name.text, "Theirs");
            }),
            ("refused", true, |rt, _, end| {
                refusal(rt, "no");
                over(rt, end);
            }),
            ("said nothing about", true, |rt, _, end| over(rt, end)),
            ("connection lost on the way there", true, |rt, _, _| {
                let roles = rt.state.servers[0].roles.clone();
                reconnect(rt, rt.state.servers[0].protocol, roles);
                owner_is(rt, Some(ME));
            }),
            ("connection lost on the way back", false, |rt, role, _| {
                let roles = changed(rt, 1, |r| r.permissions = role.permissions);
                reconnect(rt, rt.state.servers[0].protocol, roles);
                owner_is(rt, Some(ME));
            }),
            ("role not yours to edit any more", true, |rt, _, end| {
                owner_is(rt, Some(HAZEL));
                refusal(rt, "no");
                over(rt, end);
                owner_is(rt, Some(ME));
            }),
            ("role deleted", false, |rt, _, end| {
                let mut roles = rt.state.servers[0].roles.clone();
                roles.retain(|r| r.id != 1);
                roles_are(rt, roles);
                assert_ne!(draft(rt).id, 1);
                over(rt, end);
            }),
        ];
        // From a server that says when a save is over, and from one that has to be asked.
        for (how, unsaved, end) in ends {
            for protocol in [PROTOCOL_VERSION, fireside_proto::role_icon::SINCE - 1] {
                let how = format!("{how}, {protocol}");
                let (mut rt, mut sent) = window(crate::roles_top_owner_plain);
                rt.update(|s, _| {
                    s.servers[0].protocol = protocol;
                    s.reset_role();
                    s.toggle_role_permission(Permissions::BAN_MEMBERS);
                });
                let (role, question) = save(&mut rt, &mut sent);
                // Somebody else's lookup or another role's save doesn't end it.
                for msg in [ServerMsg::UserUnknown { uid: HAZEL.into() }, ServerMsg::RoleUpdateDone { role: 2 }] {
                    let event = ServerEvent::Message(msg);
                    rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
                }
                assert!(saving(&rt), "{how}");
                end(&mut rt, &role, &question);
                assert!(!saving(&rt), "{how}");
                assert_eq!(draft(&rt).dirty(), unsaved, "{how}");
                save_works(&mut rt, &mut sent);
                // An answer to the first question doesn't end the next. Done comes once a save.
                if protocol != PROTOCOL_VERSION {
                    over(&mut rt, &question);
                    assert!(saving(&rt), "{how}");
                }
            }
        }
    }

    /// Reconnecting by hand doesn't end the old session first, so it looks usable until the new
    /// one is there.
    #[test]
    fn a_role_cant_be_saved_while_reconnecting() {
        let (mut rt, mut sent) = window(crate::roles_top);
        rt.update(|s, _| {
            s.select_role(3);
            s.toggle_role_permission(Permissions::BAN_MEMBERS);
            s.set_role_color(Some(0x112233));
        });
        let edited = draft(&rt).permissions;
        rt.update(|s, _| s.reconnect_current());
        rt.frame(1.0);
        assert!(rt.state.servers[0].session.is_some(), "the old session's still there");
        assert!(rt.find_all_by_role("button", "Save changes")[0].disabled);
        assert!(rt.state.servers[0].refuses(draft(&rt)).unwrap().contains("not connected"));
        rt.update(|s, _| s.save_role());
        assert!(!sent().iter().any(|c| matches!(c, Command::Send { .. })) && !saving(&rt));
        assert!(draft(&rt).dirty() && draft(&rt).permissions == edited);

        // Then it's all still there, and the same save goes out.
        let event = connected(&rt, PROTOCOL_VERSION, rt.state.servers[0].roles.clone());
        rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
        assert!(draft(&rt).dirty() && draft(&rt).permissions == edited);
        let (role, _) = save(&mut rt, &mut sent);
        assert_eq!((role.color, role.permissions), (Some(0x112233), edited));
    }

    #[test]
    fn a_role_changed_while_you_were_away_isnt_put_back() {
        let (mut rt, mut sent) = window(crate::roles_top_owner);
        rt.update(|s, _| s.select_role(3));
        assert!(!draft(&rt).dirty());
        let newer = changed(&rt, 3, |r| r.permissions = Permissions::PIN_MESSAGES);
        reconnect(&mut rt, PROTOCOL_VERSION, newer);
        owner_is(&mut rt, Some(ME));
        assert!(!draft(&rt).dirty());
        sent();
        rt.update(|s, _| {
            s.set_role_color(Some(0x112233));
            s.save_role();
        });
        let role = saved(sent());
        assert_eq!((role.color, role.permissions), (Some(0x112233), Permissions::PIN_MESSAGES));
    }

    #[test]
    fn unsaved_changes_outlast_reconnecting() {
        // Only owning the server opens the Roles tab, and who owns it isn't known at first.
        let (mut rt, mut sent) = window(crate::roles_top_owner_plain);
        for owner in [ME, HAZEL] {
            let roles = rt.state.servers[0].roles.clone();
            reconnect(&mut rt, PROTOCOL_VERSION, roles);
            assert!(draft(&rt).dirty() && draft(&rt).id == 1);
            assert_eq!((notice(&rt), lost_edits(&rt)), (None, None), "nothing's lost yet");
            owner_is(&mut rt, Some(owner));
            assert!(draft(&rt).dirty());
            assert_eq!(lost_edits(&rt).is_some(), owner == HAZEL);
        }

        // Roles made while you were away aren't the one you asked for.
        owner_is(&mut rt, Some(ME));
        rt.update(|s, _| s.create_role());
        let mut roles = rt.state.servers[0].roles.clone();
        roles.push(Role { id: 9, name: "Theirs".into(), ..roles[3].clone() });
        reconnect(&mut rt, PROTOCOL_VERSION, roles);
        assert!(draft(&rt).dirty() && draft(&rt).id == 1);

        // A save lost with the connection is unsaved again; one that got there is saved.
        sent();
        for arrived in [false, true] {
            owner_is(&mut rt, Some(ME));
            rt.update(|s, _| s.save_role());
            assert!(!draft(&rt).dirty());
            let permissions = saved(sent()).permissions;
            let roles = changed(&rt, 1, |r| {
                if arrived {
                    r.permissions = permissions;
                }
            });
            reconnect(&mut rt, PROTOCOL_VERSION, roles);
            assert_eq!(draft(&rt).dirty(), !arrived);
            assert_eq!(draft(&rt).permissions, permissions);
        }
    }

    #[test]
    fn saving_your_edits_keeps_what_someone_else_changed_meanwhile() {
        let (mut rt, mut sent) = window(crate::roles_top_owner);
        rt.update(|s, _| {
            s.select_role(3);
            s.set_role_color(Some(0x112233));
            s.toggle_role_permission(Permissions::KICK_MEMBERS);
            s.toggle_role_permission(Permissions::BAN_MEMBERS);
        });
        let theirs = changed(&rt, 3, |r| {
            r.name = "Regular".into();
            r.hoist = true;
            r.mentionable = true;
            // One of the same, and one of their own.
            r.permissions = Permissions::BAN_MEMBERS | Permissions::PIN_MESSAGES;
        });
        roles_are(&mut rt, theirs);
        assert!(!draft(&rt).flipped(Permissions::BAN_MEMBERS) && draft(&rt).flipped(Permissions::KICK_MEMBERS));
        click(&mut rt, "roles/save");
        let role = saved(sent());
        assert_eq!((role.name.as_str(), role.color), ("Regular", Some(0x112233)));
        assert!(role.hoist && role.mentionable);
        let all = Permissions::BAN_MEMBERS | Permissions::PIN_MESSAGES | Permissions::KICK_MEMBERS;
        assert_eq!(role.permissions, all);
    }

    #[test]
    fn someone_else_making_the_same_change_leaves_nothing_unsaved() {
        let (mut rt, _sent) = window(crate::roles_top_owner);
        rt.update(|s, _| {
            s.select_role(3);
            s.toggle_role_permission(Permissions::BAN_MEMBERS);
        });
        let theirs = changed(&rt, 3, |r| r.permissions = Permissions::BAN_MEMBERS);
        roles_are(&mut rt, theirs);
        assert!(!draft(&rt).dirty() && draft(&rt).permissions == Permissions::BAN_MEMBERS);
        // Taking it away again: yours wasn't unsaved any more, so it goes.
        let theirs = changed(&rt, 3, |r| r.permissions = Permissions::NONE);
        roles_are(&mut rt, theirs);
        assert!(!draft(&rt).dirty() && draft(&rt).permissions == Permissions::NONE);
    }

    #[test]
    fn a_refused_save_is_unsaved_again_and_a_late_answer_isnt() {
        let (mut rt, mut sent) = window(crate::roles_top_owner);
        let mut save = |rt: &mut Runtime<State>| {
            let sent = save(rt, &mut sent);
            assert!(!draft(rt).dirty());
            sent
        };
        rt.update(|s, _| {
            s.select_role(3);
            s.set_role_color(Some(0x112233));
            s.toggle_role_permission(Permissions::BAN_MEMBERS);
        });
        // Refused, after someone else's change came in.
        let (_, end) = save(&mut rt);
        let theirs = changed(&rt, 3, |r| r.hoist = true);
        roles_are(&mut rt, theirs);
        assert!(!draft(&rt).dirty(), "still waiting for ours");
        refusal(&mut rt, "no");
        over(&mut rt, &end);
        let d = draft(&rt);
        assert!(d.dirty() && d.hoist && d.permissions == Permissions::BAN_MEMBERS);
        assert_eq!(d.parsed_color(), Some(Some(0x112233)));

        // Accepted, but edited again before the answer: only that is unsaved, undoing included.
        let (role, end) = save(&mut rt);
        rt.update(|s, _| {
            s.toggle_role_permission(Permissions::BAN_MEMBERS);
            s.toggle_role_mentionable();
        });
        let accepted = changed(&rt, 3, |r| *r = Role { position: r.position, ..role });
        roles_are(&mut rt, accepted);
        over(&mut rt, &end);
        let d = draft(&rt);
        assert!(d.mentionable && d.flipped(Permissions::BAN_MEMBERS) && d.permissions == Permissions::NONE);
        // With those put back there's nothing left.
        click(&mut rt, "roles/reset");
        let d = draft(&rt);
        assert!(!d.dirty() && d.permissions == Permissions::BAN_MEMBERS && d.hoist && !d.mentionable);
    }

    #[test]
    fn hearing_of_a_new_owner_keeps_why_a_transfer_was_refused() {
        for unsaved in [false, true] {
            let (mut rt, _sent) = window(crate::roles_top_owner_plain);
            if !unsaved {
                rt.update(|s, _| s.reset_role());
            }
            refusal(&mut rt, "only the server's owner can transfer ownership");
            owner_is(&mut rt, Some(HAZEL));
            assert!(notice(&rt).unwrap().contains("only the server's owner"));
            assert_eq!(lost_edits(&rt).is_some(), unsaved);
            assert!(rt.find("server-settings/notice").is_some());
            assert_eq!(rt.find("server-settings/lost-edits").is_some(), unsaved);
            // What's no longer true goes, and only that.
            owner_is(&mut rt, Some(ME));
            assert!(notice(&rt).is_some() && lost_edits(&rt).is_none());
        }
    }

    fn refusal(rt: &mut Runtime<State>, message: &str) {
        let event = ServerEvent::Message(ServerMsg::Error { message: message.into() });
        rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
        rt.frame(1.0);
    }

    #[test]
    fn unsaved_changes_the_server_would_now_refuse_say_so_and_stay() {
        // Someone with Manage roles, but not Ban members, which only owning the server lets them add.
        let (mut rt, mut sent) = window(crate::roles_mod);
        let hoist = draft(&rt).hoist;
        owner_is(&mut rt, Some(ME));
        click(&mut rt, "roles/perm-ban_members");
        click(&mut rt, "roles/hoist");
        owner_is(&mut rt, Some(HAZEL));
        let why = rt.state.current().unwrap().refuses(draft(&rt)).expect("refused");
        assert!(why.contains("Ban members"), "{why}");
        assert_eq!(notice(&rt), None, "the editor says it");
        click(&mut rt, "roles/save");
        rt.update(|s, _| s.save_role());
        assert_eq!(admin_actions(sent()), []);
        assert!(draft(&rt).permissions.has(Permissions::BAN_MEMBERS) && draft(&rt).hoist != hoist, "nothing's lost");

        // The server again: it can be saved as it is.
        owner_is(&mut rt, Some(ME));
        assert_eq!(rt.state.current().unwrap().refuses(draft(&rt)), None);
        // And without it, once what they can't add is off again. That can't be turned back on.
        owner_is(&mut rt, None);
        click(&mut rt, "roles/perm-ban_members");
        assert_eq!(rt.state.current().unwrap().refuses(draft(&rt)), None);
        click(&mut rt, "roles/perm-ban_members");
        assert!(!draft(&rt).permissions.has(Permissions::BAN_MEMBERS));
        click(&mut rt, "roles/save");
        let actions = admin_actions(sent());
        let [AdminAction::UpdateRole { hoist: saved, permissions, .. }] = actions.as_slice() else {
            panic!("{actions:?}")
        };
        assert!(*saved != hoist && !permissions.has(Permissions::BAN_MEMBERS));
    }

    #[test]
    fn unsaved_changes_outlast_the_role_editor_closing() {
        // Without Manage roles, the Roles tab goes with the server.
        let (mut rt, mut sent) = window(crate::roles_top_owner_plain);
        click(&mut rt, "roles/perm-ban_members");
        owner_is(&mut rt, Some(HAZEL));
        assert!(rt.find("roles").is_none());
        assert!(lost_edits(&rt).unwrap().contains("unsaved changes to the Admin role"));
        assert!(rt.find("server-settings/lost-edits").is_some());
        rt.update(|s, _| s.save_role());
        assert_eq!(admin_actions(sent()), []);
        owner_is(&mut rt, Some(ME));
        assert_eq!(lost_edits(&rt), None);
        click(&mut rt, "roles/save");
        let actions = admin_actions(sent());
        assert!(
            matches!(actions.as_slice(), [AdminAction::UpdateRole { permissions: Permissions::BAN_MEMBERS, .. }]),
            "{actions:?}"
        );
        // With nothing unsaved there's nothing to say.
        rt.update(|s, _| s.select_role(1));
        owner_is(&mut rt, Some(HAZEL));
        assert_eq!(lost_edits(&rt), None);
    }

    #[test]
    fn a_refused_change_says_why_on_the_settings_page_it_was_made_on() {
        let (mut rt, _sent) = window(crate::roles_edit);
        // From before settings opened, so not about anything here.
        rt.update(|s, _| s.close_settings());
        refusal(&mut rt, "old");
        assert_eq!(rt.state.servers[0].notice.as_deref(), Some("old"));
        rt.update(|s, _| {
            s.open_server_settings(ServerTab::Roles);
            s.select_role(3);
            s.toggle_role_hoist();
        });
        rt.frame(1.0);
        assert!(rt.find("server-settings/notice").is_none());

        click(&mut rt, "roles/save");
        refusal(&mut rt, "no such role");
        assert_eq!(notice(&rt), Some("no such role"));
        assert_eq!(rt.state.servers[0].notice.as_deref(), Some("old"), "said once, here");
        click(&mut rt, "server-settings/notice/dismiss");
        assert!(rt.find("server-settings/notice").is_none());

        // Gone with the next change, another tab, and settings.
        let leave: [fn(&mut State); 3] = [
            |s| s.admin(AdminAction::ServerUpdate { install: false }),
            |s| s.open_server_settings(ServerTab::Members),
            |s| {
                s.close_settings();
                s.open_server_settings(ServerTab::Roles);
            },
        ];
        for go in leave {
            refusal(&mut rt, "no such role");
            assert!(rt.find("server-settings/notice").is_some());
            rt.update(|s, _| go(s));
            rt.frame(1.0);
            assert!(rt.find("server-settings/notice").is_none());
        }

        // Another server's settings are open: it waits in that server's chat.
        let mut form = rt.state.server_form.take().unwrap();
        form.server = 2;
        rt.update(|s, _| s.server_form = Some(form));
        refusal(&mut rt, "elsewhere");
        assert_eq!((notice(&rt), rt.state.servers[0].notice.as_deref()), (None, Some("elsewhere")));
    }

    #[test]
    fn creating_roles_takes_a_role_above_everyone() {
        for (mine, creates) in [(&[][..], 0), (&[3], 1)] {
            let (mut rt, mut sent) = window(|s| {
                crate::demo(s);
                let mut roles = s.servers[0].roles.clone();
                roles.iter_mut().find(|r| r.is_everyone()).unwrap().permissions |= Permissions::MANAGE_ROLES;
                crate::set_roles(s, roles, mine);
                s.open_server_settings(ServerTab::Roles);
            });
            click(&mut rt, "roles/create");
            assert_eq!(admin_actions(sent()).len(), creates, "holding {mine:?}");
        }
    }

    /// The top role's page is locked, or not there at all.
    fn click_does_nothing(rt: &mut Runtime<State>) {
        rt.frame(1.0);
        let before = rt.state.server_form.as_ref().and_then(|f| f.role.as_ref()).map(|r| r.permissions);
        if rt.find("roles/perm-administrator").is_some() {
            rt.click("roles/perm-administrator");
        }
        rt.frame(1.0);
        let after = rt.state.server_form.as_ref().and_then(|f| f.role.as_ref()).map(|r| r.permissions);
        assert_eq!(before, after);
        assert!(!rt.state.current().unwrap().may_edit_role(rt.state.current().unwrap().role(1).unwrap()));
    }

    #[test]
    fn transferring_asks_first_and_is_only_offered_to_the_owner() {
        let (mut rt, mut sent) = window(crate::members_tab);
        let more = format!("members/{HAZEL}/more");
        // No owner, as on every older server.
        assert!(rt.state.current().unwrap().owner.is_none());
        click(&mut rt, &more);
        assert!(rt.popup_menu().expect("a menu opens").find(TRANSFER).is_none());
        rt.resolve_popup(None).unwrap();
        rt.update(|s, _| s.confirm_transfer(HAZEL));
        assert!(rt.state.channel_dialog.open.is_none());

        owner_is(&mut rt, Some(ME));
        assert!(rt.find("owner/badge").is_some());
        click(&mut rt, &format!("members/{ME}/more"));
        assert!(rt.popup_menu().unwrap().find(TRANSFER).is_none(), "not to yourself");
        rt.resolve_popup(None).unwrap();
        for button in ["dialog/cancel", "dialog/submit"] {
            sent();
            click(&mut rt, &more);
            assert!(rt.popup_menu().unwrap().find(TRANSFER).is_some());
            rt.resolve_popup(Some(TRANSFER)).unwrap();
            rt.frame(1.0);
            assert_eq!(admin_actions(sent()), [], "nothing before it's confirmed");
            click(&mut rt, button);
        }
        assert_eq!(admin_actions(sent()), [AdminAction::TransferOwnership { uid: HAZEL.into() }]);

        let everyone = rt.state.servers[0].members.clone().unwrap();
        // The dialog goes if ownership does while it's open.
        rt.update(|s, _| s.confirm_transfer(HAZEL));
        rt.frame(1.0);
        assert!(rt.find("channel-dialog").is_some());
        owner_is(&mut rt, Some(HAZEL));
        assert!(rt.find("channel-dialog").is_none());
        // For good, also after a moment away.
        owner_is(&mut rt, Some(ME));
        assert!(rt.find("channel-dialog").is_none() && rt.state.channel_dialog.open.is_none());
        rt.update(|s, _| s.confirm_transfer(HAZEL));
        let roles = rt.state.servers[0].roles.clone();
        reconnect(&mut rt, PROTOCOL_VERSION, roles);
        owner_is(&mut rt, Some(ME));
        assert!(rt.state.channel_dialog.open.is_none());
        rt.update(|s, _| s.submit_channel_dialog());
        assert_eq!(admin_actions(sent()), []);

        // Nor does it come back with whoever would've got it, if they leave the server.
        let without: Vec<Member> = everyone.iter().filter(|m| m.uid != HAZEL).cloned().collect();
        let listed = |rt: &mut Runtime<State>, members: &[Member]| {
            let event = ServerEvent::Message(ServerMsg::Members(members.to_vec()));
            rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
            rt.frame(1.0);
        };
        listed(&mut rt, &everyone);
        rt.update(|s, _| s.confirm_transfer(HAZEL));
        // The list being asked for again, or coming again, is nothing.
        rt.update(|s, _| s.servers[0].members = None);
        owner_is(&mut rt, Some(ME));
        assert!(rt.state.channel_dialog.open.is_some());
        listed(&mut rt, &everyone);
        assert!(rt.find("channel-dialog").is_some());
        listed(&mut rt, &without);
        assert!(rt.find("channel-dialog").is_none());
        listed(&mut rt, &everyone);
        assert!(rt.find("channel-dialog").is_none() && rt.state.channel_dialog.open.is_none());
    }

    #[test]
    fn owning_one_server_means_nothing_on_another_or_after_reconnecting() {
        let mut s = crate::offline_state();
        crate::roles_top(&mut s);
        s.servers[0].owner = Some(ME.into());
        assert!(s.servers[0].is_mine());
        let mut other = Server::new(s.servers[0].bookmark.clone());
        (other.users, other.session, other.roles) =
            (s.servers[0].users.clone(), s.servers[0].session, s.servers[0].roles.clone());
        assert!(!other.is_mine() && !other.may_edit_role(other.role(1).unwrap()));
        // The server was put back to a version without owners: it names nobody, so what was said
        // before is dropped.
        let (mut rt, _sent) = window(crate::roles_top_owner);
        assert!(rt.state.servers[0].is_mine());
        let roles = rt.state.servers[0].roles.clone();
        reconnect(&mut rt, OWNER_SINCE - 1, roles);
        assert!(rt.state.servers[0].me().is_some() && !rt.state.servers[0].is_mine());
    }
}
