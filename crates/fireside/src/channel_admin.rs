//! Channels and categories from the sidebar: right-click menus, the channel dialog, and dragging
//! to reorder.

use fireside_proto::{AdminAction, Category, CategoryId, Channel, ChannelId, ChannelKind, VoiceSettings};
use rune::{PayloadHover, PayloadHoverPhase, PointerEvent, PointerPress, PopupItem, PopupMenu, TextEdit, Tx};

use crate::state::{Server, State};

/// What the channel dialog is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKind {
    EditChannel(ChannelId),
    /// Create a channel at the end of this category (or above every category).
    NewChannel(Option<CategoryId>),
    NewCategory,
    RenameCategory(CategoryId),
    DeleteChannel(ChannelId),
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
        }
    }
}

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

    /// The whole sidebar, in order.
    pub fn sections(&self) -> Vec<Section<'_>> {
        let mut out = vec![Section { category: None, channels: self.channels_in(None) }];
        out.extend(
            self.sorted_categories()
                .into_iter()
                .map(|c| Section { category: Some(c), channels: self.channels_in(Some(c.id)) }),
        );
        out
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

    /// Right-click on a channel: join or leave for voice, and editing for admins.
    pub fn channel_menu(&mut self, channel: ChannelId, at: PointerPress, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let Some(c) = server.channel(channel) else { return };
        let admin = server.is_admin();
        let mut menu = PopupMenu::new();
        if c.kind == ChannelKind::Voice {
            let here = server.my_voice_channel() == Some(channel);
            menu = menu.item(PopupItem::new("voice", if here { "Leave voice" } else { "Join voice" }));
        }
        if admin {
            if c.kind == ChannelKind::Voice {
                menu = menu.separator();
            }
            menu = menu
                .item(PopupItem::new("edit", "Edit channel…"))
                .item(PopupItem::new("new", "Create channel…"))
                .separator()
                .item(PopupItem::new("delete", "Delete channel").destructive(true));
        }
        if c.kind == ChannelKind::Text && !admin {
            return;
        }
        let category = c.category;
        tx.popup_menu(menu, at, move |s: &mut State, pick, _| match pick {
            Some("voice") => s.toggle_voice(channel),
            Some("edit") => s.open_channel_dialog(DialogKind::EditChannel(channel)),
            Some("new") => s.open_channel_dialog(DialogKind::NewChannel(category)),
            Some("delete") => s.open_channel_dialog(DialogKind::DeleteChannel(channel)),
            _ => {}
        });
    }

    /// Right-click on a category header.
    pub fn category_menu(&mut self, category: CategoryId, at: PointerPress, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let collapsed = server.collapsed.contains(&category);
        let mut menu = PopupMenu::new().item(PopupItem::new("collapse", if collapsed { "Expand" } else { "Collapse" }));
        if server.is_admin() {
            menu = menu
                .separator()
                .item(PopupItem::new("new", "Create channel…"))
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

    /// Right-click on empty space in the channel list (admins only).
    pub fn sidebar_menu(&mut self, at: PointerPress, tx: &mut Tx) {
        if !self.current().is_some_and(|s| s.is_admin()) {
            return;
        }
        let menu = PopupMenu::new()
            .item(PopupItem::new("channel", "Create channel…"))
            .item(PopupItem::new("category", "Create category…"));
        tx.popup_menu(menu, at, |s: &mut State, pick, _| match pick {
            Some("channel") => s.open_channel_dialog(DialogKind::NewChannel(None)),
            Some("category") => s.open_channel_dialog(DialogKind::NewCategory),
            _ => {}
        });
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
            DialogKind::EditChannel(c) | DialogKind::DeleteChannel(c) => match server.channel(c) {
                Some(c) => Some(c.clone()),
                None => return,
            },
            _ => None,
        };
        let category_name = match kind {
            DialogKind::RenameCategory(c) => match server.categories.iter().find(|k| k.id == c) {
                Some(c) => Some(c.name.clone()),
                None => return,
            },
            _ => None,
        };
        let d = &mut self.channel_dialog;
        d.name = TextEdit::new(channel.as_ref().map(|c| c.name.as_str()).or(category_name.as_deref()).unwrap_or(""));
        d.topic = TextEdit::new(channel.as_ref().map_or("", |c| c.topic.as_str()));
        d.voice = channel.as_ref().map_or_else(VoiceSettings::default, |c| c.voice);
        d.slow_mode_secs = channel.as_ref().map_or(0, |c| c.slow_mode_secs);
        if let Some(c) = &channel {
            d.kind = c.kind;
        }
        d.open = Some((id, kind));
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
        let action = match kind {
            DialogKind::EditChannel(channel) => {
                if name.is_empty() {
                    return;
                }
                AdminAction::UpdateChannel {
                    channel,
                    name,
                    voice: d.voice,
                    topic: d.topic.text.trim().to_owned(),
                    slow_mode_secs: d.slow_mode_secs,
                }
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

    #[test]
    fn sections_follow_positions_and_orphans_go_top() {
        let s = server();
        let sections: Vec<(Option<CategoryId>, Vec<ChannelId>)> = s
            .sections()
            .iter()
            .map(|sec| (sec.category.map(|c| c.id), sec.channels.iter().map(|c| c.id).collect()))
            .collect();
        assert_eq!(sections, vec![(None, vec![3, 4]), (Some(11), vec![]), (Some(10), vec![2, 1])]);
    }

    #[test]
    fn orders_skip_the_dragged_item() {
        let s = server();
        assert_eq!(s.order_without(Some(10), Some(2)), vec![1]);
        assert_eq!(s.category_order_without(Some(11)), vec![10]);
    }
}
