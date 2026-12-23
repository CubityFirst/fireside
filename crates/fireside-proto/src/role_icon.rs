//! Role icons: a small picture after the name of whoever holds the role, in a server's chat and
//! member list. Not in direct messages.
//!
//! An icon is one of the server's custom emoji or an uploaded picture. An emoji goes by its id, so
//! renaming it or giving it a new image keeps it as the icon, and deleting it leaves the role with
//! none. A picture is stored and fetched by hash like an avatar, under the same limits as an emoji
//! ([`MAX_ICON_BYTES`]): everyone downloads it.
//!
//! It's set with [`AdminAction::UpdateRole`](crate::AdminAction::UpdateRole), by whoever may change
//! the role's name and colour. The server answers that with
//! [`ServerMsg::RoleUpdateDone`](crate::ServerMsg::RoleUpdateDone), since one that waits for an
//! upload ends after requests that came later.

use serde::{Deserialize, Serialize};

use crate::{CustomEmoji, EmojiId, ImageHash, Role, RoleId};

/// First version with role icons. Servers keep a role's icon as it is when an older client edits
/// the role.
pub const SINCE: u32 = 52;

/// Largest picture a server takes as an icon.
pub const MAX_ICON_BYTES: usize = crate::emoji::MAX_EMOJI_BYTES;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RoleIcon {
    /// One of the server's own emoji.
    Emoji(EmojiId),
    /// Fetch the bytes with [`ClientMsg::FetchImage`](crate::ClientMsg::FetchImage).
    Image(ImageHash),
}

impl RoleIcon {
    /// The picture to draw. `None` for an emoji that isn't in `emoji`, the server's list.
    pub fn image(self, emoji: &[CustomEmoji]) -> Option<ImageHash> {
        match self {
            Self::Emoji(id) => emoji.iter().find(|e| e.id == id).map(|e| e.image),
            Self::Image(hash) => Some(hash),
        }
    }
}

/// The role whose icon someone shows, and its picture: their highest-ranked role that has one,
/// whichever role colours their name.
pub fn display_icon<'a>(
    roles: &'a [Role],
    member_roles: &[RoleId],
    emoji: &[CustomEmoji],
) -> Option<(&'a Role, ImageHash)> {
    roles
        .iter()
        .filter(|r| !r.is_everyone() && member_roles.contains(&r.id))
        .filter_map(|r| Some((r, r.icon?.image(emoji)?)))
        .max_by_key(|(r, _)| r.position)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AdminAction, ClientMsg, Permissions, RoleColor, ServerMsg, read_frame, write_frame};

    fn role(id: RoleId, color: Option<RoleColor>, icon: Option<RoleIcon>) -> Role {
        Role {
            id,
            name: format!("r{id}"),
            color,
            permissions: Permissions::NONE,
            position: id as i32,
            hoist: false,
            mentionable: false,
            icon,
            color_end: None,
        }
    }

    #[test]
    fn the_highest_role_with_an_icon_shows_whatever_colours_the_name() {
        let emoji = [CustomEmoji { id: 7, name: "star".into(), image: [7; 32] }];
        let roles = [
            role(crate::EVERYONE_ROLE, None, Some(RoleIcon::Image([9; 32]))),
            role(1, None, Some(RoleIcon::Image([1; 32]))),
            role(2, None, Some(RoleIcon::Emoji(7))),
            role(3, Some(0x112233), None),
            role(4, Some(0x445566), Some(RoleIcon::Emoji(8))),
        ];
        let shown = |held: &[RoleId]| display_icon(&roles, held, &emoji).map(|(r, image)| (r.id, image));
        assert_eq!(shown(&[1, 2, 3]), Some((2, [7; 32])));
        let color = crate::role_color::display_color(&roles, &[1, 2, 3]);
        assert_eq!(color, Some(crate::NameColor::Solid(0x112233)));
        assert_eq!(shown(&[2, 1]), Some((2, [7; 32])), "in any order");
        assert_eq!(shown(&[1]), Some((1, [1; 32])));
        // An emoji that's gone is no icon, so it doesn't hide the next one.
        assert_eq!(shown(&[4, 1]), Some((1, [1; 32])));
        assert_eq!(shown(&[4]), None);
        assert_eq!(shown(&[3]), None);
        assert_eq!(shown(&[]), None, "@everyone has none");
    }

    #[tokio::test]
    async fn older_peers_leave_it_out() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct OldRole {
            id: RoleId,
            name: String,
            color: Option<RoleColor>,
            permissions: Permissions,
            position: i32,
            hoist: bool,
            mentionable: bool,
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        enum OldServer {
            RolesUpdated(Vec<OldRole>),
        }
        #[derive(Serialize)]
        enum OldAction {
            UpdateRole {
                role: RoleId,
                name: String,
                color: Option<RoleColor>,
                permissions: Permissions,
                hoist: bool,
                mentionable: bool,
            },
        }
        #[derive(Serialize)]
        enum OldClient {
            Admin(OldAction),
        }
        let sent = role(3, Some(1), Some(RoleIcon::Image([5; 32])));
        let mut buf = Vec::new();
        write_frame(&mut buf, &ServerMsg::RolesUpdated(vec![sent.clone()])).await.unwrap();
        assert_eq!(read_frame::<_, ServerMsg>(&mut buf.as_slice()).await.unwrap(), ServerMsg::RolesUpdated(vec![sent]));
        let old: OldServer = read_frame(&mut buf.as_slice()).await.unwrap();
        let mut buf = Vec::new();
        write_frame(&mut buf, &old).await.unwrap();
        let back: ServerMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        assert_eq!(back, ServerMsg::RolesUpdated(vec![role(3, Some(1), None)]));

        let (name, permissions) = ("r3".to_owned(), Permissions::NONE);
        let old = OldAction::UpdateRole { role: 3, name, color: None, permissions, hoist: true, mentionable: false };
        let mut buf = Vec::new();
        write_frame(&mut buf, &OldClient::Admin(old)).await.unwrap();
        let read: ClientMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        assert!(matches!(read, ClientMsg::Admin(AdminAction::UpdateRole { role: 3, icon: None, hoist: true, .. })));
    }
}
