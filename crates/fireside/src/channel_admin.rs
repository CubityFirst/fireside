//! Channels and categories from the sidebar: right-click menus, the channel dialog, and dragging
//! to reorder.

use fireside_proto::{
    AdminAction, Category, CategoryId, Channel, ChannelId, ChannelKind, EVERYONE_ROLE, MessageId, Overwrite,
    Permissions, RoleId, VoiceSettings, channel_link,
};
use rune::{PayloadHover, PayloadHoverPhase, PointerEvent, PointerPress, PopupItem, PopupMenu, TextEdit, Tx};

use crate::state::{PruneOptions, Server, State};

/// What the channel dialog is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKind {
    EditChannel(ChannelId),
    /// Create a channel at the end of this category (or above every category).
    NewChannel(Option<CategoryId>),
    NewCategory,
    RenameCategory(CategoryId),
    DeleteChannel(ChannelId),
    /// Confirm deleting a role (from the Roles settings tab).
    DeleteRole(RoleId),
    /// Confirm deleting a chat message (Shift skips this).
    DeleteMessage(ChannelId, MessageId),
    /// Remove long-unseen members (from the Members settings tab).
    Prune,
    /// Per-role overrides for a channel.
    ChannelPermissions(ChannelId),
    /// Confirm handing the server to [`ChannelDialog::new_owner`] (from the Members settings tab).
    TransferOwnership,
}

/// The modal dialog for channel and category changes. One at a time.
pub struct ChannelDialog {
    /// Server bookmark id and what the dialog does. `None` when closed.
    pub open: Option<(u64, DialogKind)>,
    pub name: TextEdit,
    pub topic: TextEdit,
    pub voice: VoiceSettings,
    /// For a new channel.
    pub kind: ChannelKind,
    /// Text channels: seconds between messages, `0` for off.
    pub slow_mode_secs: u32,
    /// For pruning members.
    pub prune: PruneOptions,
    /// The role whose overrides the channel permissions dialog shows.
    pub override_role: RoleId,
    /// UID of who would become the server's owner.
    pub new_owner: String,
}

impl Default for ChannelDialog {
    fn default() -> Self {
        Self {
            open: None,
            name: TextEdit::new(""),
            topic: TextEdit::new(""),
            voice: VoiceSettings::default(),
            kind: ChannelKind::Text,
            slow_mode_secs: 0,
            prune: PruneOptions { days: 30, include_roles: false },
            override_role: EVERYONE_ROLE,
            new_owner: String::new(),
        }
    }
}

/// One permission in one role's channel override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideState {
    Deny,
    /// No override: the role's server-wide permissions decide.
    Inherit,
    Allow,
}

impl OverrideState {
    pub const ALL: [Self; 3] = [Self::Deny, Self::Inherit, Self::Allow];

    pub fn of(o: Option<Overwrite>, perm: Permissions) -> Self {
        match o.map(Overwrite::clean) {
            Some(o) if o.deny.has(perm) => Self::Deny,
            Some(o) if o.allow.has(perm) => Self::Allow,
            _ => Self::Inherit,
        }
    }

    /// `o` with `perm` set to this.
    pub fn apply(self, o: Overwrite, perm: Permissions) -> Overwrite {
        let (allow, deny) = (o.allow.difference(perm), o.deny.difference(perm));
        match self {
            Self::Deny => Overwrite { deny: deny | perm, allow, ..o },
            Self::Inherit => Overwrite { allow, deny, ..o },
            Self::Allow => Overwrite { allow: allow | perm, deny, ..o },
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Deny => "Deny",
            Self::Inherit => "Inherit",
            Self::Allow => "Allow",
        }
    }
}

/// Key the permissions dialog's "Add a role" menu is anchored to.
pub const OVERRIDE_MENU: &str = "perms/add-role";

/// Drag payload: a channel row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelDrag(pub ChannelId);

/// Drag payload: a category, with its channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CategoryDrag(pub CategoryId);

/// Where a drop lands. Indexes count the dragged item out, as [`AdminAction::MoveChannel`] and
/// [`AdminAction::MoveCategory`] do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropSlot {
    Channel { category: Option<CategoryId>, index: usize },
    Category { index: usize },
}

/// A group of channels in the sidebar: the uncategorized ones first, then each category.
pub struct Section<'a> {
    pub category: Option<&'a Category>,
    pub channels: Vec<&'a Channel>,
}

impl Server {
    /// Categories in sidebar order.
    pub fn sorted_categories(&self) -> Vec<&Category> {
        let mut list: Vec<&Category> = self.categories.iter().collect();
        list.sort_by_key(|c| (c.position, c.id));
        list
    }

    /// Channels of one category (or the uncategorized ones), in order.
    pub fn channels_in(&self, category: Option<CategoryId>) -> Vec<&Channel> {
        // A channel pointing at a category we don't know about shows up top rather than vanishing.
        let known = |c: &Channel| c.category.is_some_and(|id| self.categories.iter().any(|k| k.id == id));
        let mut list: Vec<&Channel> = self
            .channels
            .iter()
            .filter(|c| match category {
                Some(id) => c.category == Some(id),
                None => !known(c),
            })
            .collect();
        list.sort_by_key(|c| (c.position, c.id));
        list
    }

    /// The whole sidebar, in order. Categories with no channels you can see are left out, unless
    /// you could put channels in them.
    pub fn sections(&self) -> Vec<Section<'_>> {
        let fills = self.can(Permissions::CREATE_CHANNELS)
            || self.can(Permissions::ARRANGE_CHANNELS)
            || self.can(Permissions::MANAGE_CATEGORIES);
        let mut out = vec![Section { category: None, channels: self.channels_in(None) }];
        out.extend(
            self.sorted_categories()
                .into_iter()
                .map(|c| Section { category: Some(c), channels: self.channels_in(Some(c.id)) })
                .filter(|s| fills || !s.channels.is_empty()),
        );
        out
    }

    /// Hidden from `@everyone`: only some roles (and administrators) can see it.
    pub fn is_private(channel: &Channel) -> bool {
        channel.overwrite(fireside_proto::EVERYONE_ROLE).is_some_and(|o| o.clean().deny.has(Permissions::VIEW_CHANNELS))
    }

    /// May you open the edit dialog on `channel`? Its name and voice settings need
    /// `EDIT_CHANNELS`; a text channel's topic needs `SET_TOPICS`.
    pub fn can_edit_channel(&self, channel: &Channel) -> bool {
        self.can(Permissions::EDIT_CHANNELS) || (channel.kind == ChannelKind::Text && self.can(Permissions::SET_TOPICS))
    }

    /// May you change `role`'s overrides in `channel` at all? Needs `EDIT_CHANNELS` and to
    /// outrank the role, as the server checks.
    pub fn can_override(&self, role: RoleId) -> bool {
        self.can(Permissions::EDIT_CHANNELS) && self.role(role).is_some_and(|r| self.hierarchy().outranks_role(r))
    }

    /// Why setting `perm` to `state` for `role` in `channel` would be refused, if it would: you
    /// can only change permissions you have there, and not hide the channel from yourself.
    pub fn override_refusal(
        &self,
        channel: &Channel,
        role: RoleId,
        perm: Permissions,
        state: OverrideState,
    ) -> Option<&'static str> {
        if !self.can_override(role) {
            return Some("You can only change roles ranked below your highest role.");
        }
        if !self.can_in(channel.id, perm) {
            return Some("You don't have this permission in this channel yourself.");
        }
        let me = self.me()?;
        let mut after = channel.clone();
        let o =
            channel.overwrite(role).unwrap_or(Overwrite { role, allow: Permissions::NONE, deny: Permissions::NONE });
        after.overwrites.retain(|o| o.role != role);
        after.overwrites.push(state.apply(o, perm));
        if !me.channel_permissions(&self.roles, &after).has(Permissions::VIEW_CHANNELS) {
            return Some("That would hide this channel from you.");
        }
        None
    }

    /// Roles for the permissions dialog's list: those with an override in `channel` and the one
    /// being looked at, highest first, then `@everyone`.
    pub fn override_roles(&self, channel: &Channel, selected: RoleId) -> Vec<&fireside_proto::Role> {
        self.sorted_roles()
            .into_iter()
            .filter(|r| r.is_everyone() || r.id == selected || channel.overwrite(r.id).is_some())
            .collect()
    }

    /// Channel ids of `category` in order, without `skip` (the one being dragged).
    fn order_without(&self, category: Option<CategoryId>, skip: Option<ChannelId>) -> Vec<ChannelId> {
        self.channels_in(category).into_iter().map(|c| c.id).filter(|id| Some(*id) != skip).collect()
    }

    fn category_order_without(&self, skip: Option<CategoryId>) -> Vec<CategoryId> {
        self.sorted_categories().into_iter().map(|c| c.id).filter(|id| Some(*id) != skip).collect()
    }
}

/// True when the pointer is in the lower half of the element it's over.
fn lower_half(point: &PointerEvent) -> bool {
    point.y > point.h / 2.0
}

impl State {
    // -----------------------------------------------------------------------------------------
    // Right-click menus

    /// Right-click on a channel: join or leave for voice, then whatever channel management your
    /// permissions allow.
    pub fn channel_menu(&mut self, channel: ChannelId, at: PointerPress, tx: &mut Tx) {
        self.retry_notifications();
        let Some(server) = self.current() else { return };
        let Some(c) = server.channel(channel) else { return };
        let edit = server.can_edit_channel(c);
        let create = server.can(Permissions::CREATE_CHANNELS);
        let delete = server.can(Permissions::DELETE_CHANNELS);
        // Older servers have no overrides to edit.
        let overrides = server.can(Permissions::EDIT_CHANNELS)
            && server.hierarchy().top > 0
            && server.supports(fireside_proto::perms::CHANNEL_PERMISSIONS_SINCE);
        let mut menu = PopupMenu::new();
        if c.kind == ChannelKind::Voice && server.has_chat(c) {
            menu = menu.item(PopupItem::new("chat", "Open chat"));
        }
        if server.has_chat(c) {
            menu = menu.item(PopupItem::new("read", "Mark as read").enabled(server.reads.is_unread(channel)));
            menu = menu.submenu("Notifications", self.notify_menu(server, Some(channel)));
        }
        if c.kind == ChannelKind::Voice {
            menu = menu.separator();
            let here = server.my_voice_channel() == Some(channel);
            let allowed = here || server.can_in(channel, Permissions::CONNECT_VOICE);
            menu = if here {
                let menu = menu.item(PopupItem::new("call", "Open call"));
                menu.item(PopupItem::new("leave", "Leave voice"))
            } else {
                menu.item(PopupItem::new("voice", "Join voice").enabled(allowed))
            };
        }
        if server.links().on() {
            menu = menu.item(PopupItem::new("link", "Copy channel link"));
        }
        if edit || create {
            menu = menu.separator();
            if edit {
                menu = menu.item(PopupItem::new("edit", "Edit channel…"));
            }
            if overrides {
                menu = menu.item(PopupItem::new("permissions", "Permissions…"));
            }
            if create {
                menu = menu.item(PopupItem::new("new", "Create channel…"));
            }
        }
        if delete {
            menu = menu.separator();
            menu = menu.item(PopupItem::new("delete", "Delete channel").destructive(true));
        }
        let category = c.category;
        let id = server.bookmark.id;
        tx.popup_menu(menu, at, move |s: &mut State, pick, tx| match pick {
            // For a message: it's this channel whatever it's called later.
            Some("link") => tx.copy(channel_link::token(channel)),
            Some("read") => {
                if let Some(index) = s.servers.iter().position(|s| s.bookmark.id == id) {
                    s.mark_all_read(index, Some(channel));
                }
            }
            Some("chat") => s.select_text_channel(channel),
            Some("voice") => s.toggle_voice(channel),
            Some("call") => s.open_call(),
            Some("leave") => s.leave_voice(),
            Some("edit") => s.open_channel_dialog(DialogKind::EditChannel(channel)),
            Some("permissions") => s.open_channel_dialog(DialogKind::ChannelPermissions(channel)),
            Some("new") => s.open_channel_dialog(DialogKind::NewChannel(category)),
            Some("delete") => s.open_channel_dialog(DialogKind::DeleteChannel(channel)),
            Some(pick) => s.notify_pick(id, Some(channel), pick),
            None => {}
        });
    }

    /// Right-click on a category header.
    pub fn category_menu(&mut self, category: CategoryId, at: PointerPress, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let collapsed = server.collapsed.contains(&category);
        let mut menu = PopupMenu::new().item(PopupItem::new("collapse", if collapsed { "Expand" } else { "Collapse" }));
        let create = server.can(Permissions::CREATE_CHANNELS);
        let categories = server.can(Permissions::MANAGE_CATEGORIES);
        if create || categories {
            menu = menu.separator();
        }
        if create {
            menu = menu.item(PopupItem::new("new", "Create channel…"));
        }
        if categories {
            menu = menu
                .item(PopupItem::new("rename", "Rename category…"))
                .item(PopupItem::new("new-category", "Create category…"))
                .separator()
                .item(PopupItem::new("delete", "Delete category").destructive(true));
        }
        tx.popup_menu(menu, at, move |s: &mut State, pick, _| match pick {
            Some("collapse") => s.toggle_category(category),
            Some("new") => s.open_channel_dialog(DialogKind::NewChannel(Some(category))),
            Some("rename") => s.open_channel_dialog(DialogKind::RenameCategory(category)),
            Some("new-category") => s.open_channel_dialog(DialogKind::NewCategory),
            Some("delete") => s.admin(AdminAction::DeleteCategory { category }),
            _ => {}
        });
    }

    /// Right-click on empty space in the channel list, for those who can create things.
    pub fn sidebar_menu(&mut self, at: PointerPress, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let mut menu = PopupMenu::new();
        if server.can(Permissions::CREATE_CHANNELS) {
            menu = menu.item(PopupItem::new("channel", "Create channel…"));
        }
        if server.can(Permissions::MANAGE_CATEGORIES) {
            menu = menu.item(PopupItem::new("category", "Create category…"));
        }
        if menu.entries().is_empty() {
            return;
        }
        tx.popup_menu(menu, at, |s: &mut State, pick, _| match pick {
            Some("channel") => s.open_channel_dialog(DialogKind::NewChannel(None)),
            Some("category") => s.open_channel_dialog(DialogKind::NewCategory),
            _ => {}
        });
    }

    /// Folds or unfolds the member list's Offline section.
    pub fn toggle_offline_members(&mut self) {
        if let Some(server) = self.current_mut() {
            server.offline_collapsed = !server.offline_collapsed;
        }
    }

    pub fn toggle_category(&mut self, category: CategoryId) {
        let Some(server) = self.current_mut() else { return };
        if !server.collapsed.remove(&category) {
            server.collapsed.insert(category);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Dialog

    pub fn open_channel_dialog(&mut self, kind: DialogKind) {
        let Some(server) = self.current() else { return };
        let id = server.bookmark.id;
        let channel = match kind {
            DialogKind::EditChannel(c) | DialogKind::DeleteChannel(c) | DialogKind::ChannelPermissions(c) => {
                match server.channel(c) {
                    Some(c) => Some(c.clone()),
                    None => return,
                }
            }
            _ => None,
        };
        let category_name = match kind {
            DialogKind::RenameCategory(c) => match server.categories.iter().find(|k| k.id == c) {
                Some(c) => Some(c.name.clone()),
                None => return,
            },
            DialogKind::DeleteRole(r) if server.role(r).is_none() => return,
            DialogKind::DeleteMessage(c, m) if server.message(c, m).is_none() => return,
            _ => None,
        };
        let d = &mut self.channel_dialog;
        d.name = TextEdit::new(channel.as_ref().map(|c| c.name.as_str()).or(category_name.as_deref()).unwrap_or(""));
        d.topic = TextEdit::new(channel.as_ref().map_or("", |c| c.topic.as_str()));
        d.voice = channel.as_ref().map_or_else(VoiceSettings::default, |c| c.voice);
        d.slow_mode_secs = channel.as_ref().map_or(0, |c| c.slow_mode_secs);
        d.kind = ChannelKind::Text;
        d.override_role = EVERYONE_ROLE;
        d.open = Some((id, kind));
    }

    /// Shows `role`'s overrides in the channel permissions dialog.
    pub fn select_override_role(&mut self, role: RoleId) {
        self.channel_dialog.override_role = role;
    }

    /// Sets one permission of `role`'s override in `channel`. The server answers with the new
    /// channel list.
    pub fn set_override(&mut self, channel: ChannelId, role: RoleId, perm: Permissions, state: OverrideState) {
        let Some(c) = self.current().and_then(|s| s.channel(channel)) else { return };
        let o = c.overwrite(role).unwrap_or(Overwrite { role, allow: Permissions::NONE, deny: Permissions::NONE });
        let o = state.apply(o, perm);
        // Just this permission: another click still on its way isn't undone.
        self.admin(AdminAction::SetChannelOverwrite { channel, role, change: perm, allow: o.allow, deny: o.deny });
    }

    /// Removes `role`'s override in `channel`: it follows its server-wide permissions again.
    pub fn clear_override(&mut self, channel: ChannelId, role: RoleId) {
        let none = Permissions::NONE;
        let change = fireside_proto::CHANNEL_PERMISSIONS;
        self.admin(AdminAction::SetChannelOverwrite { channel, role, change, allow: none, deny: none });
        if role != EVERYONE_ROLE && self.channel_dialog.override_role == role {
            self.channel_dialog.override_role = EVERYONE_ROLE;
        }
    }

    /// The permissions dialog's "Add a role" menu: roles you could override that don't have one
    /// here yet.
    pub fn override_role_menu(&mut self, channel: ChannelId, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let Some(c) = server.channel(channel) else { return };
        let shown: Vec<RoleId> =
            server.override_roles(c, self.channel_dialog.override_role).iter().map(|r| r.id).collect();
        let mut menu = PopupMenu::new();
        for role in server.sorted_roles() {
            if shown.contains(&role.id) {
                continue;
            }
            menu =
                menu.item(PopupItem::new(role.id.to_string(), role.name.clone()).enabled(server.can_override(role.id)));
        }
        if menu.entries().is_empty() {
            menu = menu.item(PopupItem::new("none", "Every role is listed").enabled(false));
        }
        tx.popup_menu(menu, OVERRIDE_MENU.to_owned(), |s: &mut State, pick, _| {
            if let Some(role) = pick.and_then(|p| p.parse::<RoleId>().ok()) {
                s.select_override_role(role);
            }
        });
    }

    pub fn close_channel_dialog(&mut self) {
        self.channel_dialog.open = None;
    }

    pub fn set_dialog_voice(&mut self, voice: VoiceSettings) {
        self.channel_dialog.voice = voice.clamped();
    }

    /// The dialog's main button.
    pub fn submit_channel_dialog(&mut self) {
        let Some((server, kind)) = self.channel_dialog.open else { return };
        // The dialog belongs to the server it was opened on.
        if self.current().map(|s| s.bookmark.id) != Some(server) {
            self.close_channel_dialog();
            return;
        }
        let d = &self.channel_dialog;
        let name = d.name.text.trim().to_owned();
        if let DialogKind::DeleteMessage(channel, message) = kind {
            self.delete_message(channel, message);
            self.close_channel_dialog();
            return;
        }
        if let DialogKind::ChannelPermissions(_) = kind {
            // Changes apply as they're made; this is "Done".
            self.close_channel_dialog();
            return;
        }
        let action = match kind {
            DialogKind::DeleteMessage(..) | DialogKind::ChannelPermissions(_) => return,
            DialogKind::Prune => {
                // Nothing to prune, or the count isn't back yet for these options.
                if self.prune_count().is_none_or(|n| n == 0) {
                    return;
                }
                let PruneOptions { days, include_roles } = d.prune;
                AdminAction::PruneMembers { days, include_roles, dry_run: false }
            }
            DialogKind::EditChannel(channel) => {
                if name.is_empty() {
                    return;
                }
                // Fields you can't change go back as they were, so the server sees no change.
                let Some(server) = self.current() else { return };
                let Some(c) = server.channel(channel) else { return };
                let (name, voice, slow_mode_secs) = if server.can(Permissions::EDIT_CHANNELS) {
                    (name, d.voice, d.slow_mode_secs)
                } else {
                    (c.name.clone(), c.voice, c.slow_mode_secs)
                };
                let topic =
                    if server.can(Permissions::SET_TOPICS) { d.topic.text.trim().to_owned() } else { c.topic.clone() };
                AdminAction::UpdateChannel { channel, name, voice, topic, slow_mode_secs }
            }
            DialogKind::NewChannel(category) => {
                if name.is_empty() {
                    return;
                }
                AdminAction::CreateChannel { name, kind: d.kind, category }
            }
            DialogKind::NewCategory => {
                if name.is_empty() {
                    return;
                }
                AdminAction::CreateCategory { name }
            }
            DialogKind::RenameCategory(category) => {
                if name.is_empty() {
                    return;
                }
                AdminAction::RenameCategory { category, name }
            }
            DialogKind::DeleteChannel(channel) => AdminAction::DeleteChannel { channel },
            DialogKind::DeleteRole(role) => AdminAction::DeleteRole { role },
            DialogKind::TransferOwnership => {
                let uid = d.new_owner.clone();
                // It may have changed hands since the dialog opened.
                if self.current().is_none_or(|s| s.new_owner(&uid).is_none()) {
                    self.close_channel_dialog();
                    return;
                }
                AdminAction::TransferOwnership { uid }
            }
        };
        self.admin(action);
        self.close_channel_dialog();
    }

    // -----------------------------------------------------------------------------------------
    // Dragging

    pub fn drag_started(&mut self, what: Dragged) {
        self.dragging = Some(what);
        self.drop_slot = None;
    }

    pub fn drag_ended(&mut self) {
        self.drop_slot = None;
        self.dragging = None;
    }

    /// A channel is dragged over channel `over`: drop above or below it.
    pub fn hover_channel(&mut self, over: ChannelId, hover: &PayloadHover) {
        let Some(&ChannelDrag(dragged)) = hover.payload().downcast_ref::<ChannelDrag>() else { return };
        self.dragging = Some(Dragged::Channel(dragged));
        if hover.phase() == PayloadHoverPhase::Leave {
            return;
        }
        let (Some(server), Some(point)) = (self.current(), hover.point()) else { return };
        let Some(category) = server.channel(over).map(|c| c.category) else { return };
        let category = category.filter(|id| server.categories.iter().any(|c| c.id == *id));
        let order = server.order_without(category, Some(dragged));
        let index = match order.iter().position(|id| *id == over) {
            Some(i) => i + lower_half(&point) as usize,
            // Over itself: stay where it is.
            None => server.order_without(category, None).iter().position(|id| *id == over).unwrap_or(0),
        };
        self.drop_slot = Some(DropSlot::Channel { category, index });
    }

    /// A channel is dragged over a category header (into the top of it), or a category is
    /// dragged over a category (before or after it).
    pub fn hover_category(&mut self, over: Option<CategoryId>, hover: &PayloadHover, end: bool) {
        if hover.phase() == PayloadHoverPhase::Leave {
            return;
        }
        let Some(server) = self.current() else { return };
        let payload = hover.payload();
        let (dragging, slot) = if let Some(&ChannelDrag(dragged)) = payload.downcast_ref::<ChannelDrag>() {
            let index = if end { server.order_without(over, Some(dragged)).len() } else { 0 };
            (Dragged::Channel(dragged), DropSlot::Channel { category: over, index })
        } else if let Some(&CategoryDrag(dragged)) = payload.downcast_ref::<CategoryDrag>() {
            let order = server.category_order_without(Some(dragged));
            let index = match over.and_then(|id| order.iter().position(|c| *c == id)) {
                Some(i) => i + hover.point().is_some_and(|p| lower_half(&p)) as usize,
                None if over == Some(dragged) => {
                    server.category_order_without(None).iter().position(|c| Some(*c) == over).unwrap_or(0)
                }
                // Over the uncategorized channels: first.
                None => 0,
            };
            (Dragged::Category(dragged), DropSlot::Category { index })
        } else {
            return;
        };
        self.dragging = Some(dragging);
        self.drop_slot = Some(slot);
    }

    /// Something was dropped: move it where the last hover pointed.
    pub fn drop_dragged(&mut self) {
        let (slot, dragged) = (self.drop_slot.take(), self.dragging.take());
        match (slot, dragged) {
            (Some(DropSlot::Channel { category, index }), Some(Dragged::Channel(channel))) => {
                // Skip no-op moves so nothing flickers.
                let Some(server) = self.current() else { return };
                let now = server.channel(channel).map(|c| c.category);
                let at = server.order_without(category, None).iter().position(|id| *id == channel);
                if now == Some(category) && at == Some(index) {
                    return;
                }
                self.admin(AdminAction::MoveChannel { channel, category, index: index as u32 });
            }
            (Some(DropSlot::Category { index }), Some(Dragged::Category(category))) => {
                let Some(server) = self.current() else { return };
                if server.category_order_without(None).iter().position(|c| *c == category) == Some(index) {
                    return;
                }
                self.admin(AdminAction::MoveCategory { category, index: index as u32 });
            }
            _ => {}
        }
    }
}

/// What's being dragged in the sidebar right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dragged {
    Channel(ChannelId),
    Category(CategoryId),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Server;
    use fireside_core::store::Bookmark;

    fn channel(id: ChannelId, category: Option<CategoryId>, position: i32) -> Channel {
        Channel {
            id,
            name: format!("c{id}"),
            kind: ChannelKind::Text,
            position,
            voice: VoiceSettings::default(),
            topic: String::new(),
            category,
            slow_mode_secs: 0,
            overwrites: Vec::new(),
        }
    }

    fn server() -> Server {
        let mut s = Server::new(Bookmark { id: 1, name: "test".into(), address: String::new(), fingerprint: None });
        s.categories = vec![
            Category { id: 10, name: "Voice".into(), position: 2 },
            Category { id: 11, name: "Info".into(), position: 0 },
        ];
        s.channels =
            vec![channel(1, Some(10), 1), channel(2, Some(10), 0), channel(3, None, 0), channel(4, Some(99), 0)];
        s
    }

    fn layout(s: &Server) -> Vec<(Option<CategoryId>, Vec<ChannelId>)> {
        s.sections()
            .iter()
            .map(|sec| (sec.category.map(|c| c.id), sec.channels.iter().map(|c| c.id).collect()))
            .collect()
    }

    /// Signs in to `s` holding a role with `perms`.
    fn signed_in(s: &mut Server, perms: Permissions) {
        s.roles = vec![
            fireside_proto::Role {
                id: fireside_proto::EVERYONE_ROLE,
                name: "@everyone".into(),
                color: None,
                permissions: Permissions::DEFAULT_EVERYONE,
                position: 0,
                hoist: false,
                mentionable: false,
                icon: None,
                color_end: None,
            },
            fireside_proto::Role {
                id: 1,
                name: "r".into(),
                color: None,
                permissions: perms,
                position: 1,
                hoist: false,
                mentionable: false,
                icon: None,
                color_end: None,
            },
        ];
        s.session = Some(1);
        s.users = vec![fireside_proto::UserInfo {
            session: 1,
            uid: "me".into(),
            nickname: "me".into(),
            avatar: None,
            roles: vec![1],
            first_seen: 0,
            voice_channel: None,
            voice: Default::default(),
            security_level: 8,
            profile: Default::default(),
            public_key: [0; 32],
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        }];
    }

    #[test]
    fn a_new_channel_is_for_text_whatever_the_last_dialog_was_about() {
        let mut s = crate::offline_state();
        crate::demo(&mut s);
        // The Lounge, a voice channel.
        s.open_channel_dialog(DialogKind::EditChannel(3));
        s.close_channel_dialog();
        s.open_channel_dialog(DialogKind::NewChannel(Some(11)));
        assert_eq!(s.channel_dialog.kind, ChannelKind::Text);
    }

    #[test]
    fn sections_follow_positions_and_orphans_go_top() {
        let mut s = server();
        // Empty categories are left out for people who can't put channels in them...
        assert_eq!(layout(&s), vec![(None, vec![3, 4]), (Some(10), vec![2, 1])]);
        // ...and shown to those who can.
        signed_in(&mut s, Permissions::ARRANGE_CHANNELS);
        assert_eq!(layout(&s), vec![(None, vec![3, 4]), (Some(11), vec![]), (Some(10), vec![2, 1])]);
    }

    #[test]
    fn orders_skip_the_dragged_item() {
        let s = server();
        assert_eq!(s.order_without(Some(10), Some(2)), vec![1]);
        assert_eq!(s.category_order_without(Some(11)), vec![10]);
    }
}
