//! Roles and permissions, loosely after Discord.
//!
//! Every member has the `@everyone` role ([`EVERYONE_ROLE`]) plus any roles they've been given.
//! Their permissions are the union of those roles' [`Permissions`], then expanded: a *parent*
//! permission grants everything under it.
//!
//! ```text
//! ADMINISTRATOR                 everything, including the base permissions
//! ├─ SERVER_MANAGEMENT          EDIT_SERVER, MANAGE_ROLES, ASSIGN_ROLES, MANAGE_EMOJI,
//! │                             MANAGE_SOUNDBOARD, VIEW_AUDIT_LOG
//! ├─ CHANNEL_MANAGEMENT         CREATE_CHANNELS, EDIT_CHANNELS, DELETE_CHANNELS,
//! │                             MANAGE_CATEGORIES, ARRANGE_CHANNELS, MANAGE_WEBHOOKS
//! ├─ TEXT_MANAGEMENT            DELETE_MESSAGES, SET_TOPICS, MENTION_EVERYONE,
//! │                             BYPASS_SLOW_MODE, PIN_MESSAGES
//! ├─ VOICE_MANAGEMENT           MUTE_MEMBERS, DEAFEN_MEMBERS, DISCONNECT_MEMBERS
//! └─ MEMBER_MANAGEMENT          KICK_MEMBERS, BAN_MEMBERS, PRUNE_MEMBERS, TIMEOUT_MEMBERS
//! base (on @everyone by default) VIEW_CHANNELS, SEND_MESSAGES, ATTACH_FILES, ADD_REACTIONS,
//!                                CONNECT_VOICE, SPEAK
//! ```
//!
//! Granting a group bit (say `TEXT_MANAGEMENT`) grants every child, including ones added to that
//! group in later versions. Always test with [`Permissions::has`] on the *effective* set from
//! [`effective_permissions`], never by comparing raw bits.
//!
//! Roles are ranked by [`Role::position`]: higher outranks lower, `@everyone` is always 0. You can
//! only manage roles, and moderate members, ranked below you (see [`Hierarchy`]).
//!
//! # The server's owner
//!
//! A server can have one owner, an identity chosen by whoever runs it on the host (never from a
//! client, a role or a role's name) and passed on with [`crate::AdminAction::TransferOwnership`].
//! It isn't a role and has no rank: the owner may edit *any* role
//! ([`Hierarchy::may_edit_role`]) and grant it anything ([`Hierarchy::may_add_permissions`]),
//! nobody can kick, ban or time them out (see [`crate::bans`]), and they're otherwise held to the roles they
//! have. Clients hear who it is in [`crate::ServerMsg::ServerOwner`].
//!
//! # Channel overrides
//!
//! A channel can override a few permissions per role (see [`Overwrite`] and
//! [`CHANNEL_PERMISSIONS`]): hide it from everyone but some roles, make it read-only, let a role
//! skip its slow mode. [`channel_permissions`] works out what someone may do in a channel, the way
//! Discord does: server-wide permissions, then the `@everyone` override, then the overrides of
//! every role they hold (allow beats deny between roles). Administrators ignore overrides. Without
//! `VIEW_CHANNELS` in a channel, none of its permissions apply.

use serde::{Deserialize, Serialize};

pub type RoleId = i64;

/// The role every member implicitly has. It can't be deleted, renamed, moved or assigned, and it
/// never appears in [`crate::UserInfo::roles`].
pub const EVERYONE_ROLE: RoleId = 0;
/// Name shown for [`EVERYONE_ROLE`].
pub const EVERYONE_NAME: &str = "@everyone";
/// Longest role name, in characters.
pub const MAX_ROLE_NAME_CHARS: usize = 32;
/// Most roles a server can have, counting `@everyone`.
pub const MAX_ROLES: usize = 50;

/// A set of permission bits. Unknown bits from a newer peer are kept but mean nothing.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Permissions(pub u64);

impl Permissions {
    pub const NONE: Self = Self(0);

    // Parent.
    pub const ADMINISTRATOR: Self = Self(1 << 0);

    // Groups (each a parent of its children below).
    pub const SERVER_MANAGEMENT: Self = Self(1 << 1);
    pub const CHANNEL_MANAGEMENT: Self = Self(1 << 2);
    pub const TEXT_MANAGEMENT: Self = Self(1 << 3);
    pub const VOICE_MANAGEMENT: Self = Self(1 << 4);
    pub const MEMBER_MANAGEMENT: Self = Self(1 << 5);

    // Server management.
    /// Name, message of the day, icon and minimum security level.
    pub const EDIT_SERVER: Self = Self(1 << 8);
    /// Create, edit, reorder and delete roles ranked below your highest role.
    pub const MANAGE_ROLES: Self = Self(1 << 9);
    /// Give and take roles ranked below your highest role.
    pub const ASSIGN_ROLES: Self = Self(1 << 10);
    /// Add, rename and delete the server's custom emoji. Before [`MANAGE_SOUNDBOARD_SINCE`], its
    /// sounds too.
    pub const MANAGE_EMOJI: Self = Self(1 << 11);
    /// Add, rename and delete the soundboard's sounds. Playing them needs [`Self::SPEAK`].
    pub const MANAGE_SOUNDBOARD: Self = Self(1 << 12);
    /// Read the audit log (see [`crate::audit`]), which covers channels they can't see too.
    pub const VIEW_AUDIT_LOG: Self = Self(1 << 13);

    // Channel management.
    pub const CREATE_CHANNELS: Self = Self(1 << 16);
    /// Name, voice settings, slow mode and per-role overrides. The topic is [`Self::SET_TOPICS`].
    pub const EDIT_CHANNELS: Self = Self(1 << 17);
    pub const DELETE_CHANNELS: Self = Self(1 << 18);
    /// Create, rename and delete categories.
    pub const MANAGE_CATEGORIES: Self = Self(1 << 19);
    /// Reorder channels and categories, and move channels between categories.
    pub const ARRANGE_CHANNELS: Self = Self(1 << 20);
    /// Set up webhooks and apps in the channels you can see (see [`crate::integration`]).
    pub const MANAGE_WEBHOOKS: Self = Self(1 << 21);

    // Text management.
    /// Delete other people's messages. Anyone may delete their own. Also decides on the ones
    /// [`crate::automod`] holds back, and its own aren't held.
    pub const DELETE_MESSAGES: Self = Self(1 << 24);
    /// Change a channel's topic.
    pub const SET_TOPICS: Self = Self(1 << 25);
    /// Ping the whole server with `@everyone` or `@here`. Without it those are plain text.
    pub const MENTION_EVERYONE: Self = Self(1 << 26);
    /// Send as often as the flood limit allows, ignoring channels' slow mode.
    pub const BYPASS_SLOW_MODE: Self = Self(1 << 27);
    /// Pin and unpin messages in the channels you can see (see [`crate::ClientMsg::SetPinned`]).
    pub const PIN_MESSAGES: Self = Self(1 << 28);

    // Voice management.
    /// Server-mute someone ranked below you.
    pub const MUTE_MEMBERS: Self = Self(1 << 32);
    /// Server-deafen someone ranked below you.
    pub const DEAFEN_MEMBERS: Self = Self(1 << 33);
    /// Take people out of their voice channel. They stay connected and can join again.
    pub const DISCONNECT_MEMBERS: Self = Self(1 << 34);

    // Member management.
    pub const KICK_MEMBERS: Self = Self(1 << 40);
    pub const BAN_MEMBERS: Self = Self(1 << 41);
    /// Remove long-absent members ranked below you, with their roles (see
    /// [`crate::AdminAction::PruneMembers`]).
    pub const PRUNE_MEMBERS: Self = Self(1 << 42);
    /// Keep people ranked below you from taking part for a while (see [`crate::timeouts`]).
    pub const TIMEOUT_MEMBERS: Self = Self(1 << 43);

    // Base permissions, on `@everyone` by default.
    pub const SEND_MESSAGES: Self = Self(1 << 48);
    pub const CONNECT_VOICE: Self = Self(1 << 49);
    /// Without it the server drops your voice.
    pub const SPEAK: Self = Self(1 << 50);
    /// See channels and read their messages. Channels hide themselves from roles by denying it.
    pub const VIEW_CHANNELS: Self = Self(1 << 51);
    /// Put an emoji on a message that doesn't have it yet (see [`crate::reaction`]). Joining a
    /// reaction that's there, or taking your own back, only needs seeing the channel. Separate
    /// from `SEND_MESSAGES`, so a read-only channel can still take new reactions.
    pub const ADD_REACTIONS: Self = Self(1 << 52);
    /// Put files on messages (see [`crate::attachment`]), along with `SEND_MESSAGES`.
    pub const ATTACH_FILES: Self = Self(1 << 53);

    /// What a fresh `@everyone` role gets.
    pub const DEFAULT_EVERYONE: Self = Self(
        Self::VIEW_CHANNELS.0
            | Self::SEND_MESSAGES.0
            | Self::ATTACH_FILES.0
            | Self::ADD_REACTIONS.0
            | Self::CONNECT_VOICE.0
            | Self::SPEAK.0,
    );

    /// Every permission this version knows.
    pub const ALL: Self = {
        let mut bits = 0;
        let mut i = 0;
        while i < PERMISSIONS.len() {
            bits |= PERMISSIONS[i].perm.0;
            i += 1;
        }
        Self(bits)
    };

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// True if every bit of `other` is set. Use on an *effective* set (see
    /// [`effective_permissions`]) to ask "may they do this".
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Alias of [`Self::contains`] that reads better at call sites: `perms.has(DELETE_MESSAGES)`.
    pub const fn has(self, other: Self) -> bool {
        self.contains(other)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Adds everything implied by parent bits: `ADMINISTRATOR` gives [`Self::ALL`], a group gives
    /// its children. Idempotent.
    pub fn expand(self) -> Self {
        if self.contains(Self::ADMINISTRATOR) {
            return Self(self.0 | Self::ALL.0);
        }
        let mut out = self;
        for group in GROUPS {
            if self.contains(group.perm) {
                for child in PERMISSIONS.iter().filter(|p| p.parent == Some(group.perm)) {
                    out = out.union(child.perm);
                }
            }
        }
        out
    }

    /// The known permissions in this set, in [`PERMISSIONS`] order.
    pub fn iter(self) -> impl Iterator<Item = &'static PermissionInfo> {
        PERMISSIONS.iter().filter(move |p| self.contains(p.perm))
    }
}

impl std::ops::BitOr for Permissions {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl std::ops::BitOrAssign for Permissions {
    fn bitor_assign(&mut self, rhs: Self) {
        *self = self.union(rhs);
    }
}

/// UI metadata for one permission. [`PERMISSIONS`] lists them in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionInfo {
    pub perm: Permissions,
    /// Stable machine name, e.g. `"delete_messages"`. Safe for configs and logs.
    pub key: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    /// The group bit this sits under. `None` for `ADMINISTRATOR`, the groups and the base perms.
    pub parent: Option<Permissions>,
    /// True for `ADMINISTRATOR` and the group bits.
    pub is_parent: bool,
}

const fn info(
    perm: Permissions,
    key: &'static str,
    label: &'static str,
    description: &'static str,
    parent: Option<Permissions>,
    is_parent: bool,
) -> PermissionInfo {
    PermissionInfo { perm, key, label, description, parent, is_parent }
}

type P = Permissions;

/// Every permission, in the order a settings screen should show them: `ADMINISTRATOR`, then
/// each group followed by its children, then the base permissions.
pub const PERMISSIONS: &[PermissionInfo] = &[
    info(
        P::ADMINISTRATOR,
        "administrator",
        "Administrator",
        "Every permission, now and in future versions. Grant with care.",
        None,
        true,
    ),
    info(
        P::SERVER_MANAGEMENT,
        "server_management",
        "Server management",
        "Every server management permission below.",
        None,
        true,
    ),
    info(
        P::EDIT_SERVER,
        "edit_server",
        "Edit server",
        "Change the server name, message of the day, icon and minimum security level.",
        Some(P::SERVER_MANAGEMENT),
        false,
    ),
    info(
        P::MANAGE_ROLES,
        "manage_roles",
        "Manage roles",
        "Create, edit, reorder and delete roles ranked below their highest role.",
        Some(P::SERVER_MANAGEMENT),
        false,
    ),
    info(
        P::ASSIGN_ROLES,
        "assign_roles",
        "Assign roles",
        "Give and take roles ranked below their highest role.",
        Some(P::SERVER_MANAGEMENT),
        false,
    ),
    info(
        P::MANAGE_EMOJI,
        "manage_emoji",
        "Manage emojis",
        "Add, rename and delete the server's custom emoji.",
        Some(P::SERVER_MANAGEMENT),
        false,
    ),
    info(
        P::MANAGE_SOUNDBOARD,
        "manage_soundboard",
        "Manage soundboard",
        "Add, rename and delete the server's soundboard sounds.",
        Some(P::SERVER_MANAGEMENT),
        false,
    ),
    info(
        P::VIEW_AUDIT_LOG,
        "view_audit_log",
        "View audit log",
        "See who kicked or banned someone and why, and who changed channels, including ones they can't see.",
        Some(P::SERVER_MANAGEMENT),
        false,
    ),
    info(
        P::CHANNEL_MANAGEMENT,
        "channel_management",
        "Channel management",
        "Every channel management permission below.",
        None,
        true,
    ),
    info(
        P::CREATE_CHANNELS,
        "create_channels",
        "Create channels",
        "Add text and voice channels.",
        Some(P::CHANNEL_MANAGEMENT),
        false,
    ),
    info(
        P::EDIT_CHANNELS,
        "edit_channels",
        "Edit channels",
        "Rename channels and change voice settings.",
        Some(P::CHANNEL_MANAGEMENT),
        false,
    ),
    info(
        P::DELETE_CHANNELS,
        "delete_channels",
        "Delete channels",
        "Delete channels and their message history.",
        Some(P::CHANNEL_MANAGEMENT),
        false,
    ),
    info(
        P::MANAGE_CATEGORIES,
        "manage_categories",
        "Manage categories",
        "Create, rename and delete categories.",
        Some(P::CHANNEL_MANAGEMENT),
        false,
    ),
    info(
        P::ARRANGE_CHANNELS,
        "arrange_channels",
        "Arrange channels",
        "Reorder channels and categories, and move channels between categories.",
        Some(P::CHANNEL_MANAGEMENT),
        false,
    ),
    info(
        P::MANAGE_WEBHOOKS,
        "manage_webhooks",
        "Manage webhooks",
        "Let other programs post in the channels they can see, and add apps with slash commands there.",
        Some(P::CHANNEL_MANAGEMENT),
        false,
    ),
    info(
        P::TEXT_MANAGEMENT,
        "text_management",
        "Text management",
        "Every text management permission below.",
        None,
        true,
    ),
    info(
        P::DELETE_MESSAGES,
        "delete_messages",
        "Delete messages",
        "Delete other people's messages, and approve or decline the ones AutoMod holds. Everyone can delete their own.",
        Some(P::TEXT_MANAGEMENT),
        false,
    ),
    info(P::SET_TOPICS, "set_topics", "Set topics", "Change channel topics.", Some(P::TEXT_MANAGEMENT), false),
    info(
        P::MENTION_EVERYONE,
        "mention_everyone",
        "Mention @everyone and @here",
        "Ping everyone on the server with @everyone, or everyone online with @here.",
        Some(P::TEXT_MANAGEMENT),
        false,
    ),
    info(
        P::BYPASS_SLOW_MODE,
        "bypass_slow_mode",
        "Bypass slow mode",
        "Send messages without waiting out a channel's slow mode.",
        Some(P::TEXT_MANAGEMENT),
        false,
    ),
    info(
        P::PIN_MESSAGES,
        "pin_messages",
        "Pin messages",
        "Pin messages to a channel, and unpin them.",
        Some(P::TEXT_MANAGEMENT),
        false,
    ),
    info(
        P::VOICE_MANAGEMENT,
        "voice_management",
        "Voice management",
        "Every voice management permission below.",
        None,
        true,
    ),
    info(
        P::MUTE_MEMBERS,
        "mute_members",
        "Mute members",
        "Server-mute people ranked below them.",
        Some(P::VOICE_MANAGEMENT),
        false,
    ),
    info(
        P::DEAFEN_MEMBERS,
        "deafen_members",
        "Deafen members",
        "Server-deafen people ranked below them.",
        Some(P::VOICE_MANAGEMENT),
        false,
    ),
    info(
        P::DISCONNECT_MEMBERS,
        "disconnect_members",
        "Disconnect members",
        "Take people ranked below them out of voice. They can join again.",
        Some(P::VOICE_MANAGEMENT),
        false,
    ),
    info(
        P::MEMBER_MANAGEMENT,
        "member_management",
        "Member management",
        "Every member management permission below.",
        None,
        true,
    ),
    info(
        P::KICK_MEMBERS,
        "kick_members",
        "Kick members",
        "Disconnect people ranked below them. They can come back.",
        Some(P::MEMBER_MANAGEMENT),
        false,
    ),
    info(
        P::BAN_MEMBERS,
        "ban_members",
        "Ban members",
        "Disconnect people ranked below them and refuse their identity, see the ban list and lift bans.",
        Some(P::MEMBER_MANAGEMENT),
        false,
    ),
    info(
        P::PRUNE_MEMBERS,
        "prune_members",
        "Prune members",
        "Remove people ranked below them who haven't been seen for a while, with their roles.",
        Some(P::MEMBER_MANAGEMENT),
        false,
    ),
    info(
        P::TIMEOUT_MEMBERS,
        "timeout_members",
        "Time out members",
        "Keep people ranked below them from writing, speaking or taking part for a while, and end that early.",
        Some(P::MEMBER_MANAGEMENT),
        false,
    ),
    info(
        P::VIEW_CHANNELS,
        "view_channels",
        "View channels",
        "See channels and read their messages. Channels can hide themselves from some roles.",
        None,
        false,
    ),
    info(
        P::SEND_MESSAGES,
        "send_messages",
        "Send messages",
        "Post in text channels and in the chats of voice channels.",
        None,
        false,
    ),
    info(
        P::ATTACH_FILES,
        "attach_files",
        "Attach files",
        "Send pictures and other files along with messages.",
        None,
        false,
    ),
    info(
        P::ADD_REACTIONS,
        "add_reactions",
        "Add new reactions",
        "React with an emoji a message doesn't have yet. Without this, people can still join reactions already there.",
        None,
        false,
    ),
    info(P::CONNECT_VOICE, "connect_voice", "Connect to voice", "Join voice channels.", None, false),
    info(P::SPEAK, "speak", "Speak", "Be heard in voice channels.", None, false),
];

/// The group bits, in display order.
pub const GROUPS: &[PermissionInfo] = &[
    PERMISSIONS[1],  // SERVER_MANAGEMENT
    PERMISSIONS[8],  // CHANNEL_MANAGEMENT
    PERMISSIONS[15], // TEXT_MANAGEMENT
    PERMISSIONS[21], // VOICE_MANAGEMENT
    PERMISSIONS[25], // MEMBER_MANAGEMENT
];

/// Looks up the metadata for a single permission bit.
pub fn permission_info(perm: Permissions) -> Option<&'static PermissionInfo> {
    PERMISSIONS.iter().find(|p| p.perm == perm)
}

/// The permissions a channel can override (see [`Overwrite`]). The rest are server-wide only.
pub const CHANNEL_PERMISSIONS: Permissions = Permissions(
    P::VIEW_CHANNELS.0
        | P::SEND_MESSAGES.0
        | P::ATTACH_FILES.0
        | P::ADD_REACTIONS.0
        | P::BYPASS_SLOW_MODE.0
        | P::CONNECT_VOICE.0
        | P::SPEAK.0,
);

/// The overridable permissions that mean something in a channel of `kind`, in display order.
pub fn channel_permissions_for(kind: crate::ChannelKind) -> &'static [Permissions] {
    match kind {
        crate::ChannelKind::Text => {
            &[P::VIEW_CHANNELS, P::SEND_MESSAGES, P::ATTACH_FILES, P::ADD_REACTIONS, P::BYPASS_SLOW_MODE]
        }
        // The call, then its chat (see [`crate::VOICE_CHAT_SINCE`]).
        crate::ChannelKind::Voice => &[
            P::VIEW_CHANNELS,
            P::CONNECT_VOICE,
            P::SPEAK,
            P::SEND_MESSAGES,
            P::ATTACH_FILES,
            P::ADD_REACTIONS,
            P::BYPASS_SLOW_MODE,
        ],
    }
}

/// Protocol version that added [`Permissions::VIEW_CHANNELS`] and channel overrides.
pub const CHANNEL_PERMISSIONS_SINCE: u32 = 24;
/// Protocol version that split [`Permissions::MANAGE_SOUNDBOARD`] from
/// [`Permissions::MANAGE_EMOJI`], which covers both on older servers. A client from before it
/// doesn't show the new one, so servers don't let it change that on a role.
pub const MANAGE_SOUNDBOARD_SINCE: u32 = 36;

/// Makes roles from a server on protocol `version` mean what they meant there. Before
/// [`CHANNEL_PERMISSIONS_SINCE`] there was no `VIEW_CHANNELS` and everyone saw every channel they
/// were sent, so `@everyone` gets it; without it every channel permission would read as denied.
pub fn upgrade_roles(version: u32, roles: &mut [Role]) {
    if version < CHANNEL_PERMISSIONS_SINCE {
        for role in roles.iter_mut().filter(|r| r.is_everyone()) {
            role.permissions = role.permissions.union(P::VIEW_CHANNELS);
        }
    }
}

/// Protocol version that added the server's owner: [`crate::ServerMsg::ServerOwner`] and
/// [`crate::AdminAction::TransferOwnership`].
pub const OWNER_SINCE: u32 = 41;

/// One role's override in one channel. A permission in neither set follows the role's
/// server-wide permissions. Only [`CHANNEL_PERMISSIONS`] bits mean anything; a bit in both sets is
/// denied.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Overwrite {
    pub role: RoleId,
    pub allow: Permissions,
    pub deny: Permissions,
}

impl Overwrite {
    /// The sets as they apply: only overridable bits, and deny winning a bit in both.
    pub fn clean(self) -> Self {
        let deny = self.deny.intersection(CHANNEL_PERMISSIONS);
        Self { role: self.role, allow: self.allow.intersection(CHANNEL_PERMISSIONS).difference(deny), deny }
    }

    /// Overrides nothing.
    pub fn is_empty(self) -> bool {
        let clean = self.clean();
        clean.allow.is_empty() && clean.deny.is_empty()
    }
}

/// What someone holding `member_roles` (plus `@everyone`) may do in a channel with `overwrites`:
/// their server-wide permissions, then the `@everyone` override, then their roles' overrides
/// together, where an allow from any role beats a deny from another. Administrators ignore
/// overrides. Without `VIEW_CHANNELS` none of the channel permissions are left.
pub fn channel_permissions(roles: &[Role], member_roles: &[RoleId], overwrites: &[Overwrite]) -> Permissions {
    let base = effective_permissions(roles, member_roles);
    if base.has(P::ADMINISTRATOR) {
        return base;
    }
    let mut perms = base;
    if let Some(o) = overwrites.iter().find(|o| o.role == EVERYONE_ROLE) {
        let o = o.clean();
        perms = perms.difference(o.deny).union(o.allow);
    }
    let (mut allow, mut deny) = (P::NONE, P::NONE);
    for o in overwrites.iter().filter(|o| o.role != EVERYONE_ROLE && member_roles.contains(&o.role)) {
        let o = o.clean();
        allow |= o.allow;
        deny |= o.deny;
    }
    perms = perms.difference(deny).union(allow);
    if !perms.has(P::VIEW_CHANNELS) {
        perms = perms.difference(CHANNEL_PERMISSIONS);
    }
    perms
}

/// An RGB colour, `0xRRGGBB`.
pub type RoleColor = u32;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Role {
    pub id: RoleId,
    pub name: String,
    /// Name colour for members whose highest coloured role this is. `None` leaves it default. With
    /// `color_end`, the first of two (see [`crate::role_color`]).
    pub color: Option<RoleColor>,
    /// Raw bits as granted. Expand with [`Permissions::expand`] before checking.
    pub permissions: Permissions,
    /// Rank: higher outranks lower. `@everyone` is 0; others are 1.. and unique.
    pub position: i32,
    /// List members with this role in their own section of the member list.
    pub hoist: bool,
    /// Anyone may ping it with `@Name`. Without this only `MENTION_EVERYONE` can. Never set on
    /// `@everyone`, which `@everyone` itself covers.
    pub mentionable: bool,
    /// Shown after the name of whoever holds it (see [`crate::role_icon`]). `None` from servers
    /// before [`crate::role_icon::SINCE`]. Never set on `@everyone`.
    #[serde(default)]
    pub icon: Option<crate::RoleIcon>,
    /// Makes the name colour a gradient, from `color` to this. `None` from servers before
    /// [`crate::role_color::SINCE`]. Never set without `color`, nor on `@everyone`.
    #[serde(default)]
    pub color_end: Option<RoleColor>,
}

impl Role {
    pub fn is_everyone(&self) -> bool {
        self.id == EVERYONE_ROLE
    }
}

/// The effective, expanded permissions of someone holding `member_roles` (plus `@everyone`).
/// Role ids not in `roles` are ignored.
pub fn effective_permissions(roles: &[Role], member_roles: &[RoleId]) -> Permissions {
    roles
        .iter()
        .filter(|r| r.is_everyone() || member_roles.contains(&r.id))
        .fold(Permissions::NONE, |acc, r| acc | r.permissions)
        .expand()
}

/// Rank comparisons between members and roles. Build with [`Hierarchy::of`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hierarchy {
    /// Position of the member's highest role (0 if they only have `@everyone`).
    pub top: i32,
    /// Their effective permissions.
    pub perms: Permissions,
}

impl Hierarchy {
    pub fn of(roles: &[Role], member_roles: &[RoleId]) -> Self {
        let top = roles.iter().filter(|r| member_roles.contains(&r.id)).map(|r| r.position).max().unwrap_or(0);
        Self { top, perms: effective_permissions(roles, member_roles) }
    }

    /// May they edit, delete, move, give or take `role`? Only if it's ranked strictly below
    /// their top role, with no exception for administrators: nobody manages a role level with or
    /// above their own, so only the server's owner can edit its top role (see
    /// [`Self::may_edit_role`]; privilege keys still grant it). `@everyone` (position 0) is below anyone holding any role; it's
    /// never deleted, renamed, moved or assigned — callers enforce that.
    pub fn outranks_role(&self, role: &Role) -> bool {
        role.position < self.top
    }

    /// May they moderate (mute, deafen, kick, ban, change roles of) `other`? Only with a strictly
    /// higher top role, administrators included.
    pub fn outranks_member(&self, other: &Hierarchy) -> bool {
        self.top > other.top
    }

    /// May they hand out `perms` on a role? Only permissions they hold themselves.
    pub fn may_grant(&self, perms: Permissions) -> bool {
        self.perms.contains(Permissions(perms.expand().0 & Permissions::ALL.0))
    }

    /// May they change `role`'s name, look and permissions? It takes `MANAGE_ROLES` and
    /// outranking the role, except that the server's `owner` may edit every role, their own
    /// highest and the server's top one included, whatever roles they hold. Creating, deleting,
    /// moving and assigning roles have no such exception.
    pub fn may_edit_role(&self, role: &Role, owner: bool) -> bool {
        owner || (self.perms.has(Permissions::MANAGE_ROLES) && self.outranks_role(role))
    }

    /// May they add `perms` to a role they may edit? The server's `owner` may add any.
    pub fn may_add_permissions(&self, perms: Permissions, owner: bool) -> bool {
        owner || self.may_grant(perms)
    }
}

/// The hoisted role someone is listed under in the member list: their highest hoisted role.
pub fn hoisted_role<'a>(roles: &'a [Role], member_roles: &[RoleId]) -> Option<&'a Role> {
    roles.iter().filter(|r| !r.is_everyone() && r.hoist && member_roles.contains(&r.id)).max_by_key(|r| r.position)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn role(id: RoleId, position: i32, permissions: Permissions) -> Role {
        let name = format!("r{id}");
        Role {
            id,
            name,
            color: None,
            permissions,
            position,
            hoist: false,
            mentionable: false,
            icon: None,
            color_end: None,
        }
    }

    #[test]
    fn table_is_consistent() {
        // Unique bits and keys.
        for (i, a) in PERMISSIONS.iter().enumerate() {
            assert_eq!(a.perm.0.count_ones(), 1, "{}", a.key);
            for b in &PERMISSIONS[i + 1..] {
                assert_ne!(a.perm, b.perm, "{} / {}", a.key, b.key);
                assert_ne!(a.key, b.key);
            }
        }
        // GROUPS indexes point at the group bits, and every parent is a group.
        let groups = [
            P::SERVER_MANAGEMENT,
            P::CHANNEL_MANAGEMENT,
            P::TEXT_MANAGEMENT,
            P::VOICE_MANAGEMENT,
            P::MEMBER_MANAGEMENT,
        ];
        assert_eq!(GROUPS.iter().map(|g| g.perm).collect::<Vec<_>>(), groups);
        assert!(GROUPS.iter().all(|g| g.is_parent && g.parent.is_none()));
        for p in PERMISSIONS {
            if let Some(parent) = p.parent {
                assert!(groups.contains(&parent), "{}", p.key);
            }
        }
    }

    #[test]
    fn parents_expand() {
        let all = P::ADMINISTRATOR.expand();
        assert!(all.has(P::ALL));
        let text = P::TEXT_MANAGEMENT.expand();
        assert!(text.has(P::DELETE_MESSAGES) && text.has(P::SET_TOPICS) && text.has(P::MENTION_EVERYONE));
        assert!(!P::DEFAULT_EVERYONE.expand().has(P::MENTION_EVERYONE));
        assert!(!text.has(P::KICK_MEMBERS));
        assert!(!text.has(P::ADMINISTRATOR));
        assert_eq!(text.expand(), text);
        assert!(!P::DELETE_MESSAGES.expand().has(P::TEXT_MANAGEMENT));
        assert!(P::SERVER_MANAGEMENT.expand().has(P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD));
        assert!(!P::MANAGE_EMOJI.expand().has(P::MANAGE_SOUNDBOARD));
        assert!(!P::MANAGE_SOUNDBOARD.expand().has(P::MANAGE_EMOJI));
    }

    #[test]
    fn effective_includes_everyone() {
        let roles = [role(EVERYONE_ROLE, 0, P::DEFAULT_EVERYONE), role(1, 1, P::VOICE_MANAGEMENT)];
        let plain = effective_permissions(&roles, &[]);
        assert!(plain.has(P::SEND_MESSAGES) && !plain.has(P::MUTE_MEMBERS));
        let modr = effective_permissions(&roles, &[1, 99]);
        assert!(modr.has(P::MUTE_MEMBERS) && modr.has(P::DEAFEN_MEMBERS) && modr.has(P::SPEAK));
    }

    #[test]
    fn hierarchy() {
        let roles = [
            role(EVERYONE_ROLE, 0, P::DEFAULT_EVERYONE),
            role(1, 1, P::NONE),
            role(2, 2, P::MANAGE_ROLES | P::KICK_MEMBERS),
            role(3, 3, P::ADMINISTRATOR),
        ];
        let admin = Hierarchy::of(&roles, &[3]);
        let modr = Hierarchy::of(&roles, &[2]);
        let member = Hierarchy::of(&roles, &[1]);
        let other_admin = Hierarchy::of(&roles, &[3]);

        assert!(modr.outranks_role(&roles[1]) && !modr.outranks_role(&roles[2]));
        // Nobody manages their own rank, administrators included.
        assert!(!admin.outranks_role(&roles[3]) && admin.outranks_role(&roles[2]));
        assert!(admin.outranks_role(&roles[0]) && !Hierarchy::of(&roles, &[]).outranks_role(&roles[0]));
        assert!(modr.outranks_member(&member) && !member.outranks_member(&modr));
        assert!(!admin.outranks_member(&other_admin));
        // A lower-ranked administrator doesn't outrank a higher non-administrator.
        let low_admin =
            Hierarchy::of(&[role(EVERYONE_ROLE, 0, P::NONE), role(1, 1, P::ADMINISTRATOR), role(2, 2, P::NONE)], &[1]);
        let high =
            Hierarchy::of(&[role(EVERYONE_ROLE, 0, P::NONE), role(1, 1, P::ADMINISTRATOR), role(2, 2, P::NONE)], &[2]);
        assert!(!low_admin.outranks_member(&high));
        assert!(modr.may_grant(P::KICK_MEMBERS) && !modr.may_grant(P::BAN_MEMBERS));
        assert!(!modr.may_grant(P::MEMBER_MANAGEMENT));

        // The owner edits every role and grants anything, with any roles or none; that gives them
        // no rank.
        let nobody = Hierarchy::of(&roles, &[]);
        for rank in [admin, modr, member, nobody] {
            assert!(roles.iter().all(|r| rank.may_edit_role(r, true)) && rank.may_add_permissions(P::ALL, true));
            assert!(!rank.outranks_role(&roles[3]) && !rank.outranks_member(&admin));
        }
        // Everyone else needs the permission and the rank.
        let edits = |rank: Hierarchy| roles.iter().map(|r| rank.may_edit_role(r, false)).collect::<Vec<_>>();
        assert_eq!(edits(admin), [true, true, true, false]);
        assert_eq!(edits(modr), [true, true, false, false]);
        assert_eq!(edits(member), [false; 4]);
        assert!(!modr.may_add_permissions(P::BAN_MEMBERS, false) && modr.may_add_permissions(P::KICK_MEMBERS, false));
        assert!(admin.may_grant(P::ADMINISTRATOR));
    }

    #[test]
    fn roles_from_servers_before_channel_permissions_see_every_channel() {
        let old = || vec![role(EVERYONE_ROLE, 0, P::SEND_MESSAGES), role(2, 1, P::NONE)];
        let mut roles = old();
        upgrade_roles(CHANNEL_PERMISSIONS_SINCE - 1, &mut roles);
        assert_eq!(roles[0].permissions, P::SEND_MESSAGES | P::VIEW_CHANNELS);
        assert_eq!(roles[1].permissions, P::NONE);
        assert!(channel_permissions(&roles, &[2], &[]).has(P::SEND_MESSAGES));
        // A current server's roles mean what they say.
        let mut roles = old();
        upgrade_roles(CHANNEL_PERMISSIONS_SINCE, &mut roles);
        assert_eq!(roles, old());
    }

    #[test]
    fn channel_overrides() {
        let roles = [
            role(EVERYONE_ROLE, 0, P::DEFAULT_EVERYONE),
            role(1, 1, P::NONE),
            role(2, 2, P::BYPASS_SLOW_MODE),
            role(3, 3, P::ADMINISTRATOR),
        ];
        let ow = |role, allow: P, deny: P| Overwrite { role, allow, deny };
        let none: [Overwrite; 0] = [];
        // No overrides: server-wide permissions.
        assert_eq!(channel_permissions(&roles, &[], &none), effective_permissions(&roles, &[]));

        // Private to role 1: @everyone can't see it, role 1 can, and admins always can.
        let private = [ow(EVERYONE_ROLE, P::NONE, P::VIEW_CHANNELS), ow(1, P::VIEW_CHANNELS, P::NONE)];
        let outsider = channel_permissions(&roles, &[], &private);
        assert!(!outsider.has(P::VIEW_CHANNELS));
        // Nothing else in it applies either.
        assert!(!outsider.has(P::SEND_MESSAGES) && !outsider.has(P::CONNECT_VOICE));
        // Server-wide permissions that aren't about channels stay.
        let modr = channel_permissions(&[role(EVERYONE_ROLE, 0, P::DEFAULT_EVERYONE | P::KICK_MEMBERS)], &[], &private);
        assert!(modr.has(P::KICK_MEMBERS) && !modr.has(P::SEND_MESSAGES));
        let member = channel_permissions(&roles, &[1], &private);
        assert!(member.has(P::VIEW_CHANNELS) && member.has(P::SEND_MESSAGES));
        assert!(channel_permissions(&roles, &[3], &private).has(P::ALL));

        // Read-only for @everyone, but role 2 may post and skip slow mode anyway.
        let announcements = [ow(EVERYONE_ROLE, P::NONE, P::SEND_MESSAGES), ow(2, P::SEND_MESSAGES, P::NONE)];
        assert!(!channel_permissions(&roles, &[1], &announcements).has(P::SEND_MESSAGES));
        let poster = channel_permissions(&roles, &[2], &announcements);
        assert!(poster.has(P::SEND_MESSAGES) && poster.has(P::BYPASS_SLOW_MODE));

        // Between roles, allow beats deny; a role override beats the @everyone one.
        let mixed = [ow(1, P::NONE, P::SEND_MESSAGES), ow(2, P::SEND_MESSAGES, P::NONE)];
        assert!(channel_permissions(&roles, &[1, 2], &mixed).has(P::SEND_MESSAGES));
        assert!(!channel_permissions(&roles, &[1], &mixed).has(P::SEND_MESSAGES));
        let slow = [ow(1, P::BYPASS_SLOW_MODE, P::NONE)];
        assert!(channel_permissions(&roles, &[1], &slow).has(P::BYPASS_SLOW_MODE));
        assert!(!channel_permissions(&roles, &[], &slow).has(P::BYPASS_SLOW_MODE));

        // Only overridable bits count, and deny wins a bit in both sets.
        let sneaky = [ow(EVERYONE_ROLE, P::KICK_MEMBERS | P::ADMINISTRATOR, P::NONE)];
        let got = channel_permissions(&roles, &[], &sneaky);
        assert!(!got.has(P::KICK_MEMBERS) && !got.has(P::ADMINISTRATOR));
        let both = [ow(EVERYONE_ROLE, P::SEND_MESSAGES, P::SEND_MESSAGES)];
        assert!(!channel_permissions(&roles, &[], &both).has(P::SEND_MESSAGES));
        assert!(both[0].clean().allow.is_empty());
        assert!(ow(1, P::KICK_MEMBERS, P::NONE).is_empty() && !ow(1, P::NONE, P::SPEAK).is_empty());
    }

    #[test]
    fn the_highest_hoisted_role_is_the_section() {
        let mut roles =
            vec![role(EVERYONE_ROLE, 0, P::NONE), role(1, 1, P::NONE), role(2, 2, P::NONE), role(3, 3, P::NONE)];
        roles[1].hoist = true;
        assert_eq!(hoisted_role(&roles, &[1, 2]).map(|r| r.id), Some(1));
    }
}
