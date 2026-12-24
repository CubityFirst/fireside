-- Accounts at the server's OpenID Connect provider that people signed in with (see
-- fireside_proto::sign_in and [oidc] in config.toml). An account is its issuer and `sub`; one can be
-- signed in on several identities.
-- `expires_at` is NULL once that's over: signed out, run out, or sign-in turned off. The row stays,
-- so that a banned identity's account can't come back with a new one.
CREATE TABLE sign_ins (
    uid           TEXT PRIMARY KEY REFERENCES users(uid) ON DELETE CASCADE,
    issuer        TEXT NOT NULL,
    sub           TEXT NOT NULL,
    name          TEXT NOT NULL,
    -- What the provider said, as of signing in: `admin` among its roles, and a JSON list of groups.
    admin         INTEGER NOT NULL,
    groups        TEXT NOT NULL,
    -- Only to tell the provider who is signing out. Empty once they have.
    id_token      TEXT NOT NULL,
    signed_in_at  INTEGER NOT NULL,
    expires_at    INTEGER
);

CREATE INDEX sign_ins_by_account ON sign_ins(issuer, sub);

-- Which of someone's member_roles they hold only by being signed in, to take back with it. A role
-- they were given by hand, or with a key, isn't here.
CREATE TABLE sign_in_roles (
    uid      TEXT NOT NULL REFERENCES users(uid) ON DELETE CASCADE,
    role_id  INTEGER NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    PRIMARY KEY (uid, role_id)
);

-- Sealed copies of identities, for their owners to bring them back with on another device (see
-- fireside_identity::backup). Each is for the account its identity last signed in with.
-- Not tied to users: someone who was pruned for being away may be away for want of this.
CREATE TABLE identity_backups (
    uid      TEXT PRIMARY KEY,
    issuer   TEXT NOT NULL,
    sub      TEXT NOT NULL,
    backup   BLOB NOT NULL,
    -- As the backup says, by its owner's clock. A newer one replaces it.
    made_at  INTEGER NOT NULL,
    -- Proof-of-work counter the identity last connected with, as the 64 bits it is.
    counter  INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX identity_backups_by_account ON identity_backups(issuer, sub);
