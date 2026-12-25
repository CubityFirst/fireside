//! Role colours: what a role does to the names of whoever holds it. One solid colour, or a gradient
//! of two across the name, left to right.
//!
//! [`Role::color`] is the solid colour, or where the gradient starts, so peers before [`SINCE`] show
//! that one. [`Role::color_end`] is where the gradient ends. It's set with
//! [`AdminAction::UpdateRole`](crate::AdminAction::UpdateRole), by whoever may change the role's
//! other fields.

use crate::{Role, RoleColor, RoleId, clean_color};

/// First version with gradients. When an older client edits a role, servers keep its gradient unless
/// the colour changed.
pub const SINCE: u32 = 53;

/// How someone's name is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameColor {
    Solid(RoleColor),
    Gradient(RoleColor, RoleColor),
}

impl NameColor {
    /// From a role's two fields. A second colour without a first is nothing.
    pub fn new(color: Option<RoleColor>, end: Option<RoleColor>) -> Option<Self> {
        Some(match (color?, end) {
            (color, None) => Self::Solid(color),
            (start, Some(end)) => Self::Gradient(start, end),
        })
    }

    /// The one colour, or the gradient's first, for where there can't be a gradient.
    pub fn first(self) -> RoleColor {
        match self {
            Self::Solid(color) | Self::Gradient(color, _) => color,
        }
    }

    /// The gradient's second colour.
    pub fn end(self) -> Option<RoleColor> {
        match self {
            Self::Solid(_) => None,
            Self::Gradient(_, end) => Some(end),
        }
    }
}

impl Role {
    /// What it does to its members' names, or `None` if it leaves them alone.
    pub fn name_color(&self) -> Option<NameColor> {
        NameColor::new(self.color, self.color_end)
    }
}

/// How the name of someone holding `member_roles` is coloured: by their highest-ranked role with a
/// colour or gradient. `None` leaves it default. Every name goes by this.
pub fn display_color(roles: &[Role], member_roles: &[RoleId]) -> Option<NameColor> {
    roles
        .iter()
        .filter(|r| !r.is_everyone() && member_roles.contains(&r.id))
        .filter_map(|r| Some((r.position, r.name_color()?)))
        .max_by_key(|(position, _)| *position)
        .map(|(_, color)| color)
}

/// Checks a role's two colours: `Some` if they can be stored together, `None` if one isn't a
/// colour or there's a second without a first.
pub fn clean(color: Option<RoleColor>, end: Option<RoleColor>) -> Option<Option<NameColor>> {
    let (color, end) = (clean_color(color)?, clean_color(end)?);
    (color.is_some() || end.is_none()).then(|| NameColor::new(color, end))
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::{AdminAction, ClientMsg, Permissions, RoleIcon, ServerMsg, read_frame, write_frame};

    fn role(id: RoleId, color: Option<RoleColor>, color_end: Option<RoleColor>) -> Role {
        Role {
            id,
            name: format!("r{id}"),
            color,
            color_end,
            permissions: Permissions::NONE,
            position: id as i32,
            hoist: false,
            mentionable: false,
            icon: None,
        }
    }

    #[test]
    fn the_highest_role_with_a_colour_or_gradient_decides() {
        let mut roles = vec![
            role(crate::EVERYONE_ROLE, Some(9), Some(9)),
            role(1, Some(1), None),
            role(2, Some(2), Some(3)),
            role(3, Some(4), None),
            role(4, None, None),
            // No server sends this.
            role(5, None, Some(5)),
        ];
        assert_eq!(display_color(&roles, &[2, 1]), Some(NameColor::Gradient(2, 3)));
        assert_eq!(display_color(&roles, &[1, 2, 3]), Some(NameColor::Solid(4)), "over a lower gradient");
        assert_eq!(display_color(&roles, &[1, 4, 5]), Some(NameColor::Solid(1)), "neither has a colour");
        assert_eq!(display_color(&roles, &[4]), None);
        assert_eq!(display_color(&roles, &[]), None, "@everyone has none");
        roles[1].position = 7;
        assert_eq!(display_color(&roles, &[1, 2, 3]), Some(NameColor::Solid(1)), "by rank, not order");
    }

    #[test]
    fn two_colours_go_together() {
        let max = 0xFF_FF_FF;
        assert_eq!(clean(None, None), Some(None));
        assert_eq!(clean(Some(1), None), Some(Some(NameColor::Solid(1))));
        assert_eq!(clean(Some(max), Some(0)), Some(Some(NameColor::Gradient(max, 0))));
        for (color, end) in [(None, Some(1)), (Some(max + 1), None), (Some(1), Some(max + 1)), (Some(max + 1), Some(1))]
        {
            assert_eq!(clean(color, end), None, "{color:?} {end:?}");
        }
    }

    #[tokio::test]
    async fn an_update_keeps_its_icon_and_both_colours() {
        let sent = ClientMsg::Admin(AdminAction::UpdateRole {
            role: 3,
            name: "r3".into(),
            color: Some(1),
            permissions: Permissions::NONE,
            hoist: true,
            mentionable: false,
            icon: Some(RoleIcon::Emoji(9)),
            color_end: Some(2),
        });
        let mut buf = Vec::new();
        write_frame(&mut buf, &sent).await.unwrap();
        assert_eq!(read_frame::<_, ClientMsg>(&mut buf.as_slice()).await.unwrap(), sent);
    }

    /// A peer from version 52 reads the first colour as the role's colour, and what it sends has no
    /// second.
    #[tokio::test]
    async fn older_peers_see_the_first_colour() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct OldRole {
            id: RoleId,
            name: String,
            color: Option<RoleColor>,
            permissions: Permissions,
            position: i32,
            hoist: bool,
            mentionable: bool,
            icon: Option<RoleIcon>,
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
                icon: Option<RoleIcon>,
            },
        }
        #[derive(Serialize)]
        enum OldClient {
            Admin(OldAction),
        }
        let sent = ServerMsg::RolesUpdated(vec![role(3, Some(1), Some(2))]);
        let mut buf = Vec::new();
        write_frame(&mut buf, &sent).await.unwrap();
        assert_eq!(read_frame::<_, ServerMsg>(&mut buf.as_slice()).await.unwrap(), sent);
        let old: OldServer = read_frame(&mut buf.as_slice()).await.unwrap();
        let OldServer::RolesUpdated(roles) = &old;
        assert_eq!(roles[0].color, Some(1));
        let mut buf = Vec::new();
        write_frame(&mut buf, &old).await.unwrap();
        let back: ServerMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        assert_eq!(back, ServerMsg::RolesUpdated(vec![role(3, Some(1), None)]));

        let (name, permissions) = ("r3".to_owned(), Permissions::NONE);
        let (hoist, mentionable, icon) = (true, false, None);
        let old = OldAction::UpdateRole { role: 3, name, color: Some(1), permissions, hoist, mentionable, icon };
        let mut buf = Vec::new();
        write_frame(&mut buf, &OldClient::Admin(old)).await.unwrap();
        let read: ClientMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        let expected = |a: &AdminAction| {
            matches!(a, AdminAction::UpdateRole { role: 3, color: Some(1), color_end: None, hoist: true, .. })
        };
        assert!(matches!(&read, ClientMsg::Admin(a) if expected(a)), "{read:?}");
    }
}
