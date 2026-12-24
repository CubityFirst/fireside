//! Signing in with an account at an OpenID Connect provider, for servers that offer it.
//!
//! An identity is still a key, and still what a connection proves. Signing in ties an account at
//! the server's provider to the identity: a server can ask for that before it lets anyone in, and
//! give roles by what the provider says about them. The provider's tokens never leave the server.
//!
//! It happens in the person's browser:
//!
//! 1. The client gets a link to the server's site, good for one sign-in by its identity: in
//!    [`ServerMsg::SignInStarted`](crate::ServerMsg::SignInStarted) once it asks, or in
//!    [`RejectReason::SignInRequired`](crate::RejectReason::SignInRequired) when it isn't let in
//!    without. The app listens on this machine and adds [`PORT_PARAM`] to the link, then opens it.
//! 2. The site sends the browser to the provider, and checks what it comes back with.
//! 3. The site sends the browser on to the app at `http://127.0.0.1:<port>/`, or to its own page
//!    for the browser client, with a code in [`CODE_PARAM`] (or why not in [`ERROR_PARAM`]).
//! 4. The client hands the code in, over a connection that proves the identity: in
//!    [`ClientMsg::FinishSignIn`](crate::ClientMsg::FinishSignIn), or its next `Hello`.
//!
//! The last two steps are what stop someone sending you their link to have you sign *their*
//! identity in: the code goes to the machine whose browser it was, and only works for the
//! identity that asked.
//!
//! # Getting your identity back
//!
//! While you're signed in, the server also keeps a sealed copy of your identity for your account
//! ([`ClientMsg::StoreBackup`](crate::ClientMsg::StoreBackup)), if you made one. It can't open it:
//! that takes a recovery code only you have (see `fireside_identity::backup`).
//!
//! On a new device you start out as somebody new. When they hand in a code (step 4) and the
//! account has other identities here, nothing happens to them yet: the server answers with what it
//! has, in [`RejectReason::IdentityFound`](crate::RejectReason::IdentityFound) or
//! [`ServerMsg::IdentityFound`](crate::ServerMsg::IdentityFound). The same code can then be handed in
//! again, by the identity that was brought back or, with [`Code::as_new`], by the new one after all.

use serde::{Deserialize, Serialize};

use crate::{ImageHash, UserProfile};

/// First version with sign-in. Servers that need it turn older clients away as too old.
pub const SINCE: u32 = 56;

/// In the link: the port on `127.0.0.1` the app listens on.
pub const PORT_PARAM: &str = "port";
/// In the address the browser comes back to: the code to hand in.
pub const CODE_PARAM: &str = "sign_in";
/// In the address the browser comes back to, when it didn't work: [`DENIED`], or anything else.
pub const ERROR_PARAM: &str = "sign_in_error";
/// The provider said no: they aren't allowed in, or they cancelled.
pub const DENIED: &str = "denied";

/// What the browser came back with, handed in.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Code {
    pub code: String,
    /// Sign this identity in even if the account has others here.
    #[serde(default)]
    pub as_new: bool,
}

/// An identity your account has here, to bring back with its recovery code.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Sealed: a `fireside_identity::backup::Backup`.
    #[serde(with = "serde_bytes")]
    pub backup: Vec<u8>,
    /// What they were last called here. Empty if the server no longer knows.
    #[serde(default)]
    pub nickname: String,
    /// Proof-of-work counter they last connected with, which may be better than the sealed one.
    #[serde(default)]
    pub counter: u64,
    /// The picture and profile they last had here, so that coming back doesn't clear them. Only
    /// this server's word for it.
    #[serde(default)]
    pub avatar: Option<ImageHash>,
    #[serde(default)]
    pub profile: UserProfile,
}

/// How a server's sign-in stands for you.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SignIn {
    /// What to call the provider: "Sign in with …".
    pub provider: String,
    /// Nobody gets in without. Signing out ends your sessions.
    #[serde(default)]
    pub required: bool,
    /// The name on the account you're signed in with, if you are. May be empty.
    #[serde(default)]
    pub account: Option<String>,
    /// The sealed copy of your identity kept for that account, if there is one.
    #[serde(default, with = "serde_bytes")]
    pub backup: Option<Vec<u8>>,
}
