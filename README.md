# Fireside

Self-hosted voice and text chat. Anyone can run a server; nobody owns the network.

Fireside works like Discord (servers with text and voice channels) but has no central service.
It takes its identity model from TeamSpeak: your identity is a keypair made on your own device.
You add servers by invite link, and each server decides who gets in.

> **Status:** early. Identity, channels, text chat, profiles, voice (Opus over QUIC datagrams,
> voice activity or push-to-talk) and end-to-end encrypted direct messages work end to end.
> Expect rough edges.

## How it fits together

```
crates/
  fireside-identity   TeamSpeak-style identities: ed25519 keypair, UID, proof-of-work security level
  fireside-proto      wire protocol: control messages, framing, voice datagram layout
  fireside-audio      capture, playback, Opus, voice activity, noise suppression, echo
                      cancellation, jitter buffer, mixing (no UI);
                      Web Audio in browsers
  fireside-net        sending over QUIC: congestion control that leaves room for voice, late voice dropped
  fireside-video      screen and camera capture, scaling, H.264 encode/decode (no UI)
  fireside-core       client engine: identity + server list on disk, QUIC connections (no UI);
                      also builds for browsers
  fireside-server     the self-hosted server binary (tokio + quinn + SQLite)
  fireside            the client app (Rune UI), for desktops and browsers
  fireside-deps       no code: has every `-p` share one build of each dependency (tools/shared-deps.py)
```

- **Transport:** one QUIC connection per server. Control messages (join, channels, text) go over
  a reliable stream. Voice goes over unreliable datagrams, since a late audio packet is useless.
  Voice that can't be sent in time is dropped, and while there is voice, packet loss can't
  shrink the congestion window below what it needs unless the loss is heavy
  (`cargo run -p fireside-net --example voice_link` simulates it). A screen share's sound goes the
  same way.
- **Voice routing:** the server forwards Opus packets to everyone else in the channel without
  decoding them (an SFU, like Mumble). Server CPU stays tiny.
- **Video (screen sharing and cameras):** each encoded video frame goes on its own QUIC stream,
  and the server relays it to the people in the channel who chose to watch, again without
  decoding. See [Screen sharing](#screen-sharing) and [Cameras](#cameras).
- **Storage:** each server keeps a single SQLite file. There's no database to set up.
- **UI:** [Rune](https://github.com/anomalyco/rune), a GPU-rendered Rust UI framework. Rune is
  pre-release, so it's pinned to a `dev` revision in the root `Cargo.toml`.

## Building it

You need Rust 1.99.1 or newer, the version Rune is made with. The one your Linux distribution
packages may be too old: get it from [rustup.rs](https://rustup.rs) instead. An old one doesn't say
that's the problem, but fails with ``no matching package named `rune` found``.

On Debian and Ubuntu it also needs these:

```sh
sudo apt install build-essential pkg-config libasound2-dev nasm
```

## Identities (the TeamSpeak model)

- **On first launch** the client generates an ed25519 keypair and stores it in your config
  directory (`identity.toml`). On Linux and macOS other accounts can't open it, nor your direct
  messages.
- **Your UID** is derived from the public key, so it's the same on every server. Servers attach
  groups, bans and nicknames to it.
- **Security level:** the number of leading zero bits in `SHA-256(domain ‖ public key ‖ counter)`.
  Raising it means searching for a better counter, and each level doubles the work. A server can
  require a minimum (`min_security_level`, default 8) so that throwaway identities for spam or
  ban evasion cost real CPU time. Use **Improve** in the client to raise yours.
- **Proving ownership:** when connecting, the client signs TLS exported keying material. The
  signature is tied to that one connection, so it can't be replayed elsewhere.
- **Privilege keys:** one-time tokens that grant a server group, like TeamSpeak's. On first start
  the server prints an admin key; paste an invite with `&key=<token>` to claim the server.
- **Backups:** your identity *is* your account, so back up `identity.toml` and keep it secret. On
  servers you sign in to with an account, a [recovery code](#getting-your-identity-back) does it too.
- **Several devices:** copy `identity.toml` to your phone, laptop and so on, or bring your identity
  back there with a [recovery code](#getting-your-identity-back), and you can be connected from all of them at once (and from IRC, see below). Others see you once in the member
  list, and messages you send from any device are yours on all of them. Nickname, picture,
  profile, groups and server mute follow the identity, so changing them on one device changes them
  everywhere. Voice is one device at a time: joining a voice channel on one takes the other out of
  the call, which says so. Kicks and bans remove the person from every device, and a timeout holds
  on all of them. A server mute or deafen stays until someone lifts it: reconnecting doesn't clear
  it, nor does restarting the server.
- **Status:** Online, Away, Do Not Disturb or Invisible, picked on your own card (press your name
  at the bottom left, or right-click it). Each server remembers it for your identity, so it follows
  you across reconnects and devices; picking one sets it on every server you're connected to.
  When every device you're connected from has had no keyboard or mouse input for 10 minutes
  (detected on Windows), Online shows as away ("Idle"). Do Not Disturb silences mention sounds
  and window flashes; unread counts still show. Invisible makes you look offline to everyone
  else, with one exception: while you're in a voice channel, people see you there.

## Direct messages

Direct messages are end-to-end encrypted and need no account or extra key: they use the identity
you already have. Right-click someone on a server and choose **Message**; conversations live
under the button at the top of the server rail.

- **Keys.** Each identity's ed25519 key converts to an X25519 key (the standard birational map,
  as libsodium's `crypto_sign_ed25519_*_to_curve25519`). Two people share one key:
  `HKDF-SHA256(salt "fireside/dm/kdf/v1", X25519(mine, theirs), "fireside/dm/key/v1" ‖ both UIDs
  in byte order)`.
- **Messages** are sealed with XChaCha20-Poly1305 under that key, with a random 24-byte nonce
  and the sender and recipient UIDs as associated data (so a server can't bounce your own
  message back to you as theirs). The plaintext holds a random 16-byte message id, the send time
  and the body, padded to a multiple of 256 bytes.
- **Never trusting the server for a key.** Servers hand out public keys (in `UserInfo` and with
  each delivered message), and the client uses one only if it hashes to the person's UID. A
  server can't swap in its own key without changing who you're talking to.
- **Store and forward.** There's no central service, so messages travel through servers you both
  use. The client sends each message to every connected server where the other person is online
  or has been seen. Each server keeps it for them (up to `dm_retention_days`, default 30;
  `dm_max_queued` per recipient, default 500; and `dm_max_per_sender` from any one person to one
  recipient, default 100), delivers it live or when they next connect, and
  deletes it once their client confirms it's saved. The same message arriving through two
  servers is kept once. If no shared server is connected, the message waits on your machine and
  goes out when one is.
- **A server's "stored" is only its word.** A server could confirm a message and throw it away,
  so one server's confirmation doesn't stand for the others: a shared server that was offline,
  refused the message for now or dropped the connection is offered it again when it can take it
  (until the app is restarted). The app says a message was sent through a server, not that it
  was delivered; nothing yet tells it the other person's client received one. If the only
  server you share with someone drops your messages, nothing here can tell.
- **Keeping an inbox usable.** Someone in their first `dm_newcomer_days` on a server (default 7)
  can leave one recipient `dm_max_per_newcomer` messages (default 10), and all newcomers together
  `dm_max_from_newcomers` (default 100), so identities made for the purpose can't fill an inbox
  and shut everyone else out. Banning someone deletes what they left waiting for people.
- **What servers see:** who messaged whom, when, and roughly how long it was. Not the contents.
  Sending is rate-limited per identity, across all its devices. Server owners can turn DMs off
  with `direct_messages = false` in `config.toml`.
- **On your machine** history is kept in plain text under `dms/` next to `identity.toml`.
  Encrypting it with a key from the identity wouldn't help, since the identity is in the same
  folder; protect that folder with your OS account and disk encryption. One person can add
  messages only so fast, and of what they've sent since you last wrote to them the newest
  megabyte is kept, so a flood can't fill your disk or push out anything from before your last
  message.
- **Searching your conversations** looks only through the copy on your device. Neither the messages
  nor what you search for is sent to a server. (Searching a server's channels is done by that server.)

**Known limitations**

- **No forward secrecy.** The key for a pair of people never changes, so someone who later gets
  either identity file can decrypt every message between them that they recorded or that a
  server still holds. A ratchet (like Signal's) would fix this and is possible future work.
- **Deniable, not signed.** Either person could have produced any message in the conversation,
  so a message proves nothing to a third party.
- **Metadata is visible** to the servers that carry messages, as above.
- **Reachability is limited** to servers you share. If you have none in common, messages wait
  until you do.
- **History stays on the device.** Signed in from several devices, each keeps its own history:
  a message reaches every device that's connected when it arrives, but the server deletes it once
  one device has saved it, so a device that was offline then never sees it. Messages you send
  aren't copied to your other devices.

## Files on messages

Attach files to a channel or direct message with the paperclip in the message box, by dropping
them on the chat, or by pasting (a screenshot, or files you copied). They wait above the message
box, where you can check and remove them; **nothing is uploaded until you send the message**. A
message can have up to 10. Pictures (PNG, JPEG, WebP and GIF) show in the chat and open larger
with a click; anything else shows its name and size, with a button to save it.

- **Who can fetch a file:** whoever can see its channel, checked against the server's permissions
  for every piece of the download, not just when it's posted. Attaching needs the **Attach files**
  permission, which roles and channels can allow or deny.
- **Direct messages** stay end-to-end encrypted. Each file is encrypted on your machine with a key
  of its own (XChaCha20-Poly1305), and the key, name, type and exact size travel inside the
  encrypted message. A server holds a sealed blob of a padded length, and knows who left it for
  whom. If no server you share with someone is connected and takes files, the message isn't sent;
  there's no unencrypted fallback. The files stay on the server for `dm_retention_days`, so save
  the ones you want to keep: the client doesn't store them with your history.
- **Deleting** a message, or its channel, deletes its files from the server.
- **What's sent is the file as it is**, including anything a camera wrote in it (such as where a
  photo was taken).
- **Previews.** Your app makes a small copy of a large picture as you attach it, and sends that along.
  Chat loads the small one, so pictures show quickly on a slow connection; opening or saving one
  fetches the picture itself. A preview has only the pixels, nothing a camera wrote in the file. It's
  encrypted like its file in a direct message, can be fetched by the same people, is deleted with it,
  and counts towards the limits below. Small and animated pictures have none, and show as they are.
  Neither do pictures from older apps, or on older servers.
- **Older clients and IRC** see a line with the files' names.
- Files can't be scheduled yet.

Limits go in the server's `config.toml`:

```toml
[attachments]
enabled = true
max_file_mb = 25       # largest file, up to 100
max_member_mb = 1024   # one member's files together
max_total_mb = 5120    # every file on the server; new ones are refused past it
dir = "attachments"    # in the data directory; an absolute path can be on another disk
```

Include that folder when you back up the server's database.

## Voice messages

Press the microphone in the message box to record, then Stop. You can listen to it before you send
or discard it, and nothing leaves your device until you press Send.

- **Limits:** 5 minutes (about 1.2 MB), or less if the server's file limit is smaller. At the limit
  it stops and keeps what it has.
- **It stays with its chat.** Leaving the chat stops the recording and keeps it there, unsent. It's
  only in memory, so closing Fireside loses it.
- **In a call** you're muted while you record and while you listen to your recording. If a recording
  ends by itself, you stay muted until you press **Talk again**, so nobody hears what you thought
  you were recording.
- **In a voice channel's chat** they work the same, beside the call too. Closing the chat there, or
  covering it with a stream, is leaving it.
- **They're ordinary files** (Ogg Opus) sent like any other: whoever may attach files may send them,
  and in direct messages they're end-to-end encrypted, with their length and waveform. A server can
  still see roughly how large one is, which hints at how long it is.
- **Older clients and IRC** see a file named like `Voice message 1m05s.ogg`, which older clients can
  save and play elsewhere.
- One is fetched when you press play, not before.

## Running a server

```sh
cargo run --release -p fireside-server            # creates ./fireside-data on first run
cargo run --release -p fireside-server -- --data /srv/fireside
cargo run --release -p fireside-server -- token --group admin   # mint another privilege key
cargo run --release -p fireside-server -- owner set <UID>       # choose the server's owner (see below)
```

On first run it writes `fireside-data/config.toml`, generates a self-signed certificate, and logs
an invite link with the certificate's fingerprint:

```
invite link: fireside://localhost:7710?fp=3f9a…
nobody has claimed this server yet. Admin privilege key (use it once): Xk2…
```

On Linux and macOS only the account the server runs as can open `config.toml`, the certificate's key,
the database and attached files, so run its commands as that account. If every account can open one of
them, the server puts that right when it starts. It leaves alone a file you've opened to just a group
(mode `0640`), and an attachments folder outside the data directory.

Set `public_address` in `config.toml` (for example `voice.example.com:7710`) so the printed link
works for other people, and open **UDP** port 7710 in your firewall.

Stop it with Ctrl+C or `SIGTERM`, which is what `systemctl stop` and `docker stop` send. It tells
everyone's app first. Killed outright, it leaves people looking connected for about half a minute.

To use a bare domain instead, set `public_address = "example.com"` (no port) and publish an SRV
record. Clients look up `_fireside._udp.<domain>` for links without a port and fall back to
`<domain>:7710` when there's none:

```
_fireside._udp.example.com. 3600 IN SRV 10 0 7710 voice.example.com.
```

### The server's owner (optional)

A server can have one owner: someone who can edit every role, including the top Administrator role
and their own highest role, whatever roles they hold. Nobody else can edit a role ranked level with
or above their own, so without an owner a server's top role can't be changed. No server starts with
an owner, new or upgraded, and being an administrator doesn't make anyone one. You choose them on
the machine the server runs on:

```sh
fireside-server --data /srv/fireside owner set <UID>   # make them the owner, replacing any other
fireside-server --data /srv/fireside owner show
fireside-server --data /srv/fireside owner clear       # no owner
```

Run it as the user the server runs as, with the server's own data directory. The server can stay
up: the change counts from the next thing anyone does, and clients show it within a few seconds.
Get the UID from **Copy identity UID** in the person's right-click menu. Nicknames aren't taken,
because anyone can use any nickname. A new server has to have been started once, and the person has
to have connected to it: a mistyped UID would otherwise take the server from its owner. Add
`--in-advance` to appoint someone who hasn't joined yet.

The owner is marked in *Server settings → Members*, and can hand the server to another member from
the menu on that member's row. The last owner loses it at once, on every device. If the owner loses
their identity, or shouldn't have the server any more, run `owner set` again with someone else's
UID.

Owning the server only covers editing roles: name, colour, options and permissions. Creating,
deleting, reordering and giving out roles, kicking, banning and everything else still go by the
roles the owner holds. Nobody can time out, kick or ban the owner, whatever their rank, from the app
or over IRC. If the owner is the one who has to go, run `owner clear`, or `owner set` with someone
else's UID, and then kick or ban them like anyone else. The owner can't take the Administrator
permission from the last people who have it either, nor, before anyone has it, from the last role an
admin key could give. Ownership isn't a role, so it stays with the identity through role changes,
pruning and restarts.

### GIF search (optional)

Servers can offer GIF search through [KLIPY](https://klipy.com). Get an app key from KLIPY's
partner panel (see [their getting-started guide](https://docs.klipy.com/getting-started)) and add
it to `config.toml`:

```toml
[gifs]
klipy_app_key = "YOUR_KLIPY_APP_KEY"
# Optional: "off", "low", "medium" or "high". Unset uses your partner panel settings.
content_filter = "medium"
```

Restart the server. Clients then show a **GIF** button next to the emoji button on this server.
Without a key the button doesn't appear.

KLIPY's terms require API calls and GIF loads to come from the user's app, not through a
partner's server. So the server doesn't proxy anything: it hands the key to signed-in members, and
each client searches KLIPY itself. **Anyone who can join your server can read the key**, and their
searches count against it. Keep `config.toml` private, because it holds the key. A test key allows
100 requests an hour; ask KLIPY for production access before opening the server up.

### Signing in with an OpenID Connect provider (optional)

An identity is still a key, with no account behind it. A server can also let people sign in with
an account at an OpenID Connect provider, which ties that account to their identity on this
server. It can give them roles, and it can be made a condition of getting in. It's off by default,
and needs the server's site (see [Browsers](#browsers-optional)), where people sign in:

```toml
[oidc]
enabled = true
issuer = "https://auth.example.com"    # /.well-known/openid-configuration there says the rest
name = "example.com"                   # "Sign in with …"; the issuer's host unless set
required = false                       # true turns away anyone who isn't signed in, IRC included
session_days = 30                      # until they have to sign in again
admins = true                          # `admin` among their `roles` gives the Administrator role

[oidc.groups]                          # their group at the provider = your role
"some-group" = "Some role"
```

Register the server with the provider as a confidential client, with these addresses on the site's
domain, and give the server its credentials as environment variables. The secret is only read from
there, never from `config.toml`:

| | |
|---|---|
| Redirect URI | `https://chat.example.com/auth/callback` |
| Post-logout redirect URI | `https://chat.example.com/auth/signed-out` |
| `FIRESIDE_OIDC_CLIENT_ID` | the client id (`client_id` in `[oidc]` works too) |
| `FIRESIDE_OIDC_CLIENT_SECRET` | the client secret |

With systemd, put the two in a file only root can read, and add
`EnvironmentFile=/etc/fireside/oidc.env` to the service. To try it on your own machine, set
`site_url = "http://localhost:7780"` in `[oidc]` and register that address instead.

- **Signing in:** the button is in *Server settings → This device*, or in the chat's place on a
  server that needs it. It opens your browser, which comes back to the app when you're done.
- **Flow:** authorization code with PKCE (S256), `state` and `nonce`. The server checks the ID
  token's signature (RS256, against the provider's published keys), issuer, audience, expiry and
  nonce, and goes by its `sub`, never the email address. Tokens never reach the client. The code
  that ends it only works for the identity that asked, so nobody can have you sign theirs in.
- **Roles:** `admin` gives the highest role with the Administrator permission. A group gives the
  role `[oidc.groups]` names, and groups that aren't there give nothing. Both are read again at each
  sign-in, and go when it ends. A role someone also has by hand, or from a key, stays.
  So taking someone's access away at the provider takes effect here when their sign-in runs out,
  after `session_days`, and a role from a group that you take off by hand is back at their next.
  Don't let accounts be your only administrators: if their sign-ins run out, there are none.
- **The provider** has to put `roles` and `groups` in the ID token itself, as lists, and sign it with
  RS256. Someone with either as anything but a list can't sign in. Leaving them out is fine.
- **Bans** are still on identities, but a banned identity's account can't be used to bring a new
  one in. One that had signed in with it before the ban stays.
- **Signing out** ends it on this server, then at the provider, which may sign you out of other
  things you use it for. Until then the server's database has your ID token, only to do that with.
- **`issuer`** is part of every account. Changing it ends all sign-ins, and a sealed copy (below) is
  only found again once its owner signs in from a device that still has the identity.
- **Versions:** a server with `required = true` turns away apps from before protocol version 56.
  In the browser app, you can only sign in to the server whose site it's opened from.

#### Getting your identity back

The servers you're signed in to can keep a sealed copy of your identity, so that your account and a
**recovery code** bring it back on another device. Fireside offers to make the code once you've
signed in; it's also in *Server settings → This device*.

- **On a new device,** join the server and sign in. If your account has an identity there, Fireside
  asks for its recovery code, and carries on as it with the same sign-in. You can also carry on as
  somebody new.
- **The code** is 28 letters and numbers, picked by Fireside. It's shown once and isn't saved
  anywhere. Servers never see it and can't open what they keep, however long they try: the key is
  sealed on your device with XChaCha20-Poly1305 under a key derived from the code's 128 random bits
  (`crates/fireside-identity/src/backup.rs` has the format). Lose both the code and every device,
  and the identity is gone.
- **Every server you're signed in to** gets the same copy, so any one of them can bring you back.
  Your identity signs it, so a server can't pass off one of its own.
- **A new code** takes the old one's place on each server the next time one of your devices
  connects to it. Your other devices tell you when that happens. It can't take back copies: someone
  with the old code and an old copy still has your identity. Removing the code works the same way.
- **In the browser app,** the page comes from the server, which also has the sealed copy. Whoever
  runs that server could change the page to read the code as you type it. So Fireside first asks
  whether you trust them, by the site's address, and only then for the code. A changed page wouldn't
  ask, so if you're not sure of a site, use the desktop app.
- **What comes back** is your key, name and security level, and your picture and profile if you
  accept what the server has. Your list of servers and your direct messages stay on the devices
  they're on.
- **One account** can have copies of 16 identities on a server. They stay when you sign out, and
  when you're pruned. A banned identity can be brought back, and is still banned.

### IRC gateway (optional)

A server can also let ordinary IRC clients (WeeChat, irssi, HexChat, The Lounge, Halloy, Goguma,
…) into its text channels. IRC and Fireside users see each other's messages live. It's off by
default:

```toml
[irc]
enabled = true
tls_bind = "0.0.0.0:6697"        # IRC over TLS; open TCP 6697 in your firewall
# plain_bind = "127.0.0.1:6667"  # plaintext, only takes passwords from this machine (bouncers, proxies)
# tls_cert = "/etc/letsencrypt/live/example.com/fullchain.pem"
# tls_key = "/etc/letsencrypt/live/example.com/privkey.pem"
history_on_join = 20             # recent messages replayed on join (not to clients with draft/chathistory)
```

Without `tls_cert`/`tls_key` the server makes a self-signed certificate for the `public_address`
host and logs its fingerprint, which people pin in their client. With a real certificate,
restart the server after it renews.

Every IRC user signs in as a Fireside identity, so bans, roles and `min_security_level` apply to
them too. They connect once with the Fireside app (so the server learns their security
level), then the admin makes them an IRC password:

```sh
fireside-server irc password alice --label weechat   # or a UID
fireside-server irc list
fireside-server irc revoke 3
```

They sign in with SASL PLAIN (username: their UID) or send the password as the server password.
Over IRC:

- every text channel is a `#channel` and everyone is in all of them, as in Fireside; voice channels
  and their chats aren't shown, but WHOIS says who's in voice
- nicknames are made IRC-safe and unique (`Ash Ketchum` becomes `Ash_Ketchum`, and a second one
  `Ash_Ketchum|KPLu`); `/nick` and `/setname` change your Fireside nickname
- people with the Administrator permission show as `@`; setting topics, KICK (from the whole
  server, like Fireside) and banning or unbanning with `MODE #channel +b/-b` (`*!*@<UID>` names an
  identity, connected or not) need the Set topics, Kick members and Ban members permissions, and
  follow the app's rules
- `KICK #channel nick :reason` and `MODE #channel +b <mask> :reason` give the person a reason, and
  `MODE #channel b` lists the bans with who made each, when and why
- kicks, bans, timeouts and topics set from IRC are in the server's audit log, which only the app
  shows
- `TIMEOUT nick 2h :reason` times someone out, and `TIMEOUT nick off` ends it (`/quote TIMEOUT …` in
  most clients; `*!*@<UID>` works here too). It needs the Time out members permission. Someone
  who's timed out gets a notice of how long and why, stays in the channels, and is refused whatever
  takes part
- `nick: hi` and `@nick` ping that person in the app, and `@Role` pings a role, as they would
  from the app
- markdown becomes IRC formatting and back; images are links. Control characters typed in the app
  (CTCP, colour codes, terminal escapes) don't reach IRC, and one message is at most 16 IRC
  lines: one with more ends in a line saying how many more there are in the app
- you can be on IRC and in the Fireside app (on any number of devices) at the same time; each
  person has one nickname and joins once however many devices they're on, and what you send from
  the app shows in IRC as from you
- Fireside's status is IRC away: Away, Do Not Disturb and idle (all your devices untouched for 10
  minutes) show as away (`G` in WHO, 301 in WHOIS, and `away-notify`), with the message `Away`,
  `Do Not Disturb` or `Idle`. `/away <message>` sets Away (`/away dnd` or `/away Do Not Disturb`
  sets Do Not Disturb, which an ordinary away message leaves alone), and `/away` alone sets
  Online. Invisible people aren't in NAMES, WHO or WHOIS at all, and IRC can't make you visible
- modern clients get IRCv3 history and read state:
  - `draft/chathistory` (`CHATHISTORY LATEST/BEFORE/AFTER/AROUND/BETWEEN/TARGETS`, up to 100
    messages a request, by `timestamp=` or `msgid=`), so a phone client such as Goguma catches up
    on what it missed while asleep and scrolls back through a channel. Every message carries a
    stable `msgid` and a millisecond `time`. Clients that use it don't get the replay on join.
  - `draft/read-marker` (`MARKREAD`): how far you've read each channel is kept per identity, so
    your IRC clients and the Fireside app share it on every device. Direct messages' markers are
    only for IRC.
  - `draft/message-edit` (`EDIT`, from the IRCv3 work-in-progress spec): edit your own messages,
    and see others' edits in place. A message that's more than one line on IRC can only be
    edited from the app. Clients without it get a `NOTICE` in the channel with the new text.
  - reactions (`+draft/react` on `TAGMSG`, with `message-tags`): react to messages and see
    everyone's reactions live; `+draft/unreact` takes one back. The server's own emoji are
    `:name:`. Clients without `message-tags` don't see reactions, and chat history doesn't
    include them.
  - also: `account-tag`, `away-notify`, `batch`, `cap-notify`, `echo-message`, `extended-join`,
    `message-tags`, `multi-prefix`, `sasl`, `server-time`, `setname`, `userhost-in-names`
- not available: voice, sending or fetching files, pinned messages, direct messages (they're end-to-end encrypted and only
  kept until delivered, so a nickname's chat history is always empty)

## Screen sharing

In a voice channel, press the screen button in the voice panel, pick a screen or window, a frame
rate (15, 30 or 60 fps) and a resolution (720p, 1080p, 1440p or the source size, always keeping
the aspect ratio), then **Go live**. Others in the channel see a **LIVE** badge next to your name
and click it to watch. The stream replaces the chat, or sits beside the call's own; it can go full
screen or [into its own window](#streams-in-their-own-windows). The voice panel shows what you're
sending: a small live picture, resolution, frame rate, bitrate and viewers. In the call view your
share's tile shows the picture instead.

When you share a window you can also **share the program's sound**. It's off every time you open
the dialog. While it's on, the voice panel says so, with a button that turns the sound off and
leaves the picture. People watching get everything that program plays: all its windows and tabs,
and any program it started. Your microphone's mute, push to talk and voice activity don't affect
it. Each viewer has a mute and a volume (0 to 200%) above the picture, remembered for each person
and separate from the volume of their voice. Deafening yourself silences it too.

- **Capture:** Windows.Graphics.Capture on Windows 10 1903 and later. macOS and Linux build, but
  sharing from them isn't supported yet (watching works everywhere).
- **Sound:** Windows 10 2004 (build 19041) and later, using Windows' process loopback, which
  records one program and the programs it started. Elsewhere the dialog says why there's none. A
  whole screen never has sound, as that would be everything playing on the computer, other calls
  included. Fireside refuses to share its own windows' sound, or that of a program that started
  Fireside, so viewers never hear themselves. File Explorer's is refused too, since it starts
  most other programs.
- **Sound and picture in step:** sound goes as stereo Opus in 20 ms datagrams, stamped with the
  same clock as the frames. It plays when its picture does. When sound takes longer to arrive,
  pictures wait for it, for up to 120 ms.
- **Your own preview:** a copy of at most 640x360, about 15 times a second, made on your machine
  from the frames already being sent. It works with nobody watching and never counts as a viewer.
- **Nobody watching:** encoding and uploading stop within a few seconds, for cameras too, and a
  program's sound isn't captured at all. Whoever comes next starts with the picture that's there
  at that moment, and the sound from then on.
- **Codec:** H.264, and AV1 for those who can play it (see below). On Windows the graphics card
  encodes H.264 where it can (NVIDIA, AMD or Intel, through Media Foundation), for screens and
  cameras alike. That takes a small part of the processor time and looks better at the same bitrate.
  OpenH264 encodes on the processor for the first second or so, while the graphics card gets ready,
  and whenever that fails or there's none.
  Hold the pointer over your share in the voice panel to see which one is at work, and turn the
  graphics card's off with **Hardware video encoding** in the Voice settings. So far it has only
  been tried on NVIDIA cards.
- **Decoding** works the same way on Windows, for video from 1280x720 up. OpenH264 shows a stream
  from its first frame, and the graphics card takes over within a few frames of the next keyframe
  (one comes at least every 10 seconds of motion). Smaller video stays with OpenH264, which is
  quick at it and needs less memory. **Hardware video decoding** in the Voice settings turns it off.
- **AV1** looks better at the same bitrate, games above all. Screens and windows from 1280x720 up
  come in it when the sharer's graphics card can encode it (NVIDIA RTX 40, AMD RX 7000, Intel Arc,
  or newer) and the viewer's can decode it. In the app that takes Windows with Microsoft's *AV1 Video
  Extension*, which most computers have. Browsers get it if they say the graphics card can decode it.
  A stream starts in H.264 and goes over to AV1 after a second or two. If some viewers can play it
  and others can't, the sharer encodes and uploads both, each at the full bitrate if the upload
  allows and otherwise at half of what it does. Once everyone gets AV1, H.264 stops. There's no AV1
  on the processor. The two switches for hardware video in the Voice settings turn it off too.
  Cameras stay with H.264: at their size AV1 made no difference worth a second encoder.
- **OpenH264** does everything where there's no graphics card to do it, macOS and Linux included.
  It's compiled from source by the `openh264` crate, which needs only a C compiler, so every
  platform the release workflow builds can encode and decode.
  On x86_64, install [NASM](https://www.nasm.us) too: without it OpenH264 silently builds without
  its assembly, and encoding takes about twice as long. If you had already built Fireside, run
  `cargo clean -p openh264-sys2` (add `--release` for release builds) so it's built again.
- **Transport:** one QUIC stream per frame. A lost packet is retransmitted inside its own frame
  without holding up the others. A frame that's still unacknowledged after a while is abandoned.
  A viewer who falls behind skips to the next keyframe. Viewers ask for a keyframe when they join
  or lose data.
- **Server:** relays only to viewers in the sharer's channel, never decodes, keeps a short queue
  per viewer, and drops frames from a sharer that goes over the bitrate cap. A share in both codecs
  gets the cap for each, so the server may receive twice as much from its sharer, but it sends each
  viewer only one of them. Sound has a cap of its own. It goes only to viewers who aren't deafened,
  and only while the sharer may speak in the channel and no moderator has muted them there.
- **Older versions:** an older app shows the picture without sound, and in H.264. An app on an
  older server doesn't offer sound or AV1.

Limits go in the server's `config.toml`:

```toml
[screen_share]
max_width = 1920
max_height = 1080
max_fps = 60
max_bitrate_kbps = 8000
max_sound_kbps = 128      # a share's sound, on top of the picture: 32 to 256, or 0 for none
```

### Browsers (optional)

A server can also accept browsers. It's off by default. The site is plain HTTP, meant to sit
behind an HTTPS proxy such as a [Cloudflare tunnel](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/):

```toml
public_address = "voice.example.com"   # reaches UDP 7710 directly

[web]
enabled = true
domain = "chat.example.com"            # where the proxy serves the site
http_bind = "127.0.0.1:7780"           # point the proxy here
```

```sh
cloudflared tunnel route dns <tunnel> chat.example.com
# and in the tunnel's ingress rules:
#   - hostname: chat.example.com
#     service: http://127.0.0.1:7780
```

- **Site:** serves the browser app from `site_dir` (see [The app in a browser](#the-app-in-a-browser)
  to build it). Without one it shows a status page with the server's name, MOTD, who's online
  and the invite link. `/api/info` returns the same as
  JSON, plus how browsers connect: the WebTransport URL, the domain they sign in for and the
  certificate hashes.
- **WebTransport:** a tunnel can't carry it, so browsers connect straight to
  `https://<public_address>:7710/fireside` over HTTP/3 on the **same UDP port** as the app (set
  `webtransport_address` to use another host). The server tells them apart by ALPN; the app
  still gets the pinned certificate, so invite links don't change.
- **Certificates:** browsers check WebTransport's certificate against the hashes in `/api/info`
  (`serverCertificateHashes`), which they fetched over the proxy's HTTPS. No certificate
  authority or extra port is needed. Browsers only accept such certificates for 14 days, so the
  server makes a new one every 6 days; `/api/info` lists the next one too.
- **Auth:** browsers can't read TLS keying material, so they ask for a nonce first and sign it,
  bound to `domain` (see `fireside_proto::web_auth_material`). Identities and security levels
  work the same way.
- **Video:** browsers can watch screens and cameras, but not share them. Each frame goes on a
  WebTransport stream of its own, as it does on a QUIC stream to the app.

### The app in a browser

The app also builds for `wasm32-unknown-unknown`, using Rune's web target (WebGPU, or its CPU
renderer where there's none). Build it into a folder and point the server's `site_dir` there:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked   # the version in Cargo.lock
tools/build-web.sh /srv/fireside-web                         # needs python3 (3.11+), and brotli to compress
```

```toml
[web]
site_dir = "/srv/fireside-web"
```

Each [release](#releases-and-updates) also has the build ready-made, as `fireside-web.tar.gz`:

```sh
mkdir -p /srv/fireside-web
curl -L https://github.com/CubityFirst/fireside/releases/latest/download/fireside-web.tar.gz |
    tar -xz -C /srv/fireside-web
```

A relative `site_dir` is inside the data directory. A server updated from *Server settings*
replaces the build in `site_dir` with the new release's, so the account the server runs as needs
write access to the folder (see [Releases and updates](#releases-and-updates)).

The download is about 8 MB: the build has Brotli copies of its files (`*.br`), made when the
`brotli` command is installed, and the server sends those to browsers that take them. Browsers
keep the app until there's a new build, and only ask whether the page and the few files without a
content hash in their URL changed. The proxy should leave the server's `Cache-Control` and
`Content-Encoding` as they are. Opening the site
connects to that server. Others can be added by their **site** address (`chat.example.com`, or
`localhost:7780` while testing), not their UDP address. The identity, bookmarks, settings and
direct messages live in the site's `localStorage`, so each site the app is opened from keeps its
own. Pictures and identity files are picked with the browser's file picker, and identity exports
download. A browser has no account name to start from, so the first visit asks what to call
you before it connects.

Under the app, `fireside-core` runs on the page's event loop. Images other servers send are
cached in memory only, since `localStorage` holds a few megabytes at most. To connect:

1. It fetches `/api/info` from the site.
2. It opens WebTransport with the certificate hashes listed there.
3. It signs the server's challenge in its `Hello`.

The invite link in `/api/info` carries the same certificate fingerprint the app pins. A bookmark
pinned by the app or by an earlier visit is checked against it, so a reinstalled or impersonated
server is refused either way. The identity search runs in short slices so the page stays
responsive, which makes it slower than in the app.

Voice works as in the app, with the same Opus frames, so browsers and apps share channels.
`fireside-audio` uses Web Audio there instead of `cpal`: an AudioWorklet hands the page the
microphone 20 ms at a time and plays what the mixer renders, and voice travels as WebTransport
datagrams. The browser picks the microphone and speaker, so the device lists are empty, and the
first join asks for the microphone. It also cleans the microphone up itself: the noise suppression
and echo cancellation switches ask it to, and its gain control is always on. Headphones are best:
the browser's echo cancellation may not catch the call's own audio or a stream's. Call stats show
voice's counters only, as browsers don't give the connection's (ping, packets lost, MTU).

Watching screen shares and cameras works too, with a share's sound and volume. The browser decodes
them itself ([WebCodecs](https://developer.mozilla.org/docs/Web/API/WebCodecs_API)). In one that
can't, or on a server too old to send browsers video, the stream says so instead of showing a
picture.

Not in the browser yet:

- sharing a screen or a camera (the controls are hidden), and a stream in its own window
- GIF search and images from links (they show an error)
- global keybinds: push to talk and the rest only work while the tab has focus
- updates: the browser loads whatever the site serves, so the Updates page is hidden. Updating
  the server from *Server settings* updates what the site serves too

## Microphone clean-up

*Settings → Voice* has two switches, both on unless you turn them off, as in browsers. They work
separately, and changing one in a call doesn't interrupt it.

- **Noise suppression** takes background noise out from under your voice. It's made for speech, so
  turn it off for music or an instrument. There are two levels:
  - **Standard**, unless you choose otherwise, suits steady noise such as a fan and is light on the
    computer: [RNNoise](https://github.com/jneem/nnnoiseless), then WebRTC's suppressor for steady
    noise that RNNoise lets through. Adds about 17 ms of delay. Switched on in a call, it listens for
    two seconds before you hear it work.
  - **Strong** takes out more, such as keyboards, with
    [DeepFilterNet3](https://github.com/Rikorose/DeepFilterNet). It uses more of the processor and adds
    about 30 ms of delay. If your computer can't keep up, Fireside goes down to Standard and says so.
    The setting stays on Strong, which is tried again when you ask for it there or next start Fireside.
- **Echo cancellation** takes what Fireside plays on your speakers (people, streams, sounds and
  chimes) out of your microphone: WebRTC's AEC3, ported to Rust in [sonora](https://github.com/dignifiedquire/sonora).
  It can't know what other apps play. Adds about 9 ms.

Browsers have only the two switches, and do the cleaning up themselves.

All of this happens on your device, before voice activity decides whether you're talking. **Test
microphone**, on the same page, shows the level before and after, and **Hear yourself** plays the
result. You're muted everywhere while it runs, and nothing is sent.

Letting go of push to talk, muting or starting a test stops sending at once, along with whatever is
still on its way: up to about 50 ms with both switches on, 25 ms with neither. Nothing from before you
press or unmute is sent either, which with both on takes up to 35 ms off the start (on Linux, up to one
more of the device's buffers). Those are for Standard; with Strong it's up to about 65 ms after you let
go and 57 ms off the start.

Browsers only say roughly how late the microphone's sound is. Fireside goes by that plus 20 ms for the
sound they queue. If the page's audio stalls, more can be waiting there from before you press, and
browsers don't say how much: about 40 ms could then get through in Chrome with common buffer sizes, and
others don't document a limit.

## Cameras

In a voice channel, press the camera button in the voice panel. The camera dialog lists your
cameras with a live preview of the one you pick; choose a quality (480p, 720p or 1080p) and frame
rate (15 or 30 fps) and **Turn on**. Turn on more than one (a face camera and an overhead one,
say) and each is its own stream. Cameras and a screen share can run at the same time.

Everyone in the channel then sees the **call view**: a tile for each camera, each screen share,
and each person with no camera on. Click your voice channel (or the camera icon next to someone
in it) to open it, and the `#` button to go back; the chat button opens the voice channel's own chat
beside it. Click a tile to show it large, with the others
in a strip underneath; it can go full screen, like a screen share.

Your own cameras show straight from the camera, the same way round as everyone else sees them, in the
dialog and in the call. To flip one like a mirror, turn on **Mirror my camera** in the camera dialog.
It flips the picture for everyone, so writing you hold up then reads backwards for them too. It's off
to begin with, works at once on a camera that's on, and is remembered for each camera.

- **Capture:** Media Foundation on Windows. It picks the camera format closest to the quality
  asked for, and decodes MJPEG for cameras that only send that at higher resolutions. macOS and
  Linux can watch cameras but not send them yet.
- **Bandwidth:** cameras in the call view are received only while it's on screen. Screen shares
  are received only once someone clicks them. A stream in its own window is received until the
  window closes.
- **Streams:** each person can send one screen share and a few cameras at once, each with its own
  stream id, frame numbering and keyframe requests, so a loss on one doesn't stall the others.

Limits go in the server's `config.toml`. Each camera counts on its own, and `max_per_person = 0`
turns cameras off:

```toml
[camera]
max_width = 1280
max_height = 720
max_fps = 30
max_bitrate_kbps = 2500
max_per_person = 4
```

### Streams in their own windows

Point at someone's camera or screen share in the call view and press the button in its corner to
open it in a window of its own, or use the same button above a stream shown large. Open as many as
you like, and put them where you want while the main window shows something else. Clicking the
stream's tile again goes to its window; the window's own button moves the stream back into the main
one. A window closes when its stream ends, when you leave the call and when you close Fireside.

## Soundboard

Servers can keep up to 50 short sounds. In a voice channel, press the note button in the voice
panel and click a sound: everyone in the channel hears it, you included. Star one to make it
your **entry sound** on that server, played instead of the join chime when you join a voice
channel there (to you and to everyone already in it). Press the star again for the chime.

- **Adding sounds:** people with the Manage soundboard permission upload them in Server
  settings → Soundboard (MP3, WAV, Ogg Vorbis or FLAC). The app keeps the first 5 seconds,
  turns them into Opus and sends that, so servers never handle audio files. The server keeps the
  list under `[[sounds]]` in `config.toml` and the clips in its database.
- **Playing:** each client fetches every clip once, by hash like avatars, and plays sounds from
  its own copy, so nothing goes through anyone's microphone. A sound plays at the volume you set
  for whoever played it, and not at all if you've muted them. Playing needs the Speak
  permission and works while self-muted, but not while deafened or muted by a moderator; each
  person can play one sound a second.
- **Entry sounds** belong to your identity on each server, like your status, so they follow you
  to your other devices. If a sound is deleted, the people who had it get the chime again.
- **Older versions:** until protocol 36, one permission covered both emoji and sounds. Roles that
  had it get both when the server updates. An app from before then can't show or change Manage
  soundboard, so saving a role from one leaves that as it was. On an older server the app shows
  the one permission it has.

## Webhooks and apps

People with the **Manage webhooks** permission set these up in *Server settings → Webhooks and
apps*, for text channels they can see; the chats of voice channels don't have them. What they post
carries a WEBHOOK or APP badge (on IRC, and in older apps, the name says so), can't use a member's
or role's name, and never pings anyone, whatever it says. Otherwise it's an ordinary message: it can
be searched, pinned, replied to and deleted.

### Webhooks

A webhook lets a program, like a build system, post in one channel:

```sh
curl -H "Content-Type: application/json" -d '{"text": "**Build 418** passed"}' \
    https://chat.example.com/api/webhooks/1/YOUR-WEBHOOK-SECRET
```

Webhooks use the server's site, so they need `[web]` on (see [Browsers](#browsers-optional)). It's
off by default, and they don't open a port of their own.

- **The URL is the password.** It's shown once, when you make the webhook or give it a new URL, and
  the server keeps only a hash of its secret. A new URL, or deleting the webhook, stops the old one
  at once. Deleting the channel deletes its webhooks. A proxy in front of the site may log URLs, so
  check its settings.
- **Answers:** `200` with the message's `id`, or an `error` saying why not: `400` (not JSON, or
  `text` is empty or over 4000 bytes), `403` (paused), `404` (no such webhook, or a wrong secret),
  `408` (the body took over 10 seconds to arrive after the headers), `413` (over 16 KB), `415` (not
  `application/json`) or `429` (too many; wait for `Retry-After` seconds). The site closes a
  connection, without an answer, that takes over 75 seconds to send its headers or that has been
  idle for that long.

### Apps

An app adds slash commands to the channels you pick. Type `/` in the message box to see them. When
someone runs one, the server POSTs this to the app's address, and nothing else:

```json
{"version": 1, "id": "…", "command": "deploy", "arguments": "api now",
 "user": {"id": "…", "name": "ember"}, "channel": {"id": 1, "name": "general"}}
```

The app answers with `{"text": "…"}`, which is posted under its name with who ran what, or with
`204` to post nothing. If it fails, only whoever ran the command is told.

- **Check the signature.** `X-Fireside-Signature` is `v1=` and the hex HMAC-SHA256 of
  `<X-Fireside-Timestamp>.<body>`, keyed with the signing secret you're shown once when you make
  the app. Refuse a request whose signature is wrong or whose timestamp (Unix seconds) is more than
  a few minutes old. In Python:

  ```python
  expected = "v1=" + hmac.new(secret.encode(), timestamp.encode() + b"." + body, "sha256").hexdigest()
  genuine = hmac.compare_digest(expected, signature) and abs(time.time() - int(timestamp)) < 300
  ```

  The server needs the secret to sign with, so unlike a webhook's it's in the database as it is.
- **Where it may be:** the address has to be `https://` with a certificate from a public authority,
  and lead to the public internet. The server checks the address it really connects to, doesn't
  follow redirects, and reads at most 16 KB. To run an app on your own network, list it in
  `allow_private`.
- Commands run from the app and the browser, not from IRC. Apps can't read messages.

### Who answers for them

A webhook or app works for as long as its owner, whoever made it, could still set it up. If they
leave, are banned or timed out, or lose Manage webhooks or sight of one of its channels, it's
**paused**, and starts again if they get that back. Someone else takes over a webhook by giving it a
new URL, and an app by saving it or giving it a new signing secret.

### Limits

These are the defaults, in `config.toml`. A third of a minute's worth may come at once.

```toml
[webhooks]
per_minute = 30            # messages from one webhook
server_per_minute = 120    # and from all of them

[apps]
enabled = true
timeout_secs = 10          # how long an app has to answer
per_minute = 12            # commands from one person
server_per_minute = 60     # and from everyone
allow_private = []         # e.g. ["127.0.0.1:9000"]: these may be private, and use http://
```

A server can have 50 webhooks, and 20 apps with 10 commands each.

## Running the client

```sh
cargo run -p fireside
```

Click **+**, paste the invite link (append `&key=<admin key>` the first time to claim admin), and
press **Join**. To try two users on one machine, give the second client its own identity
directory:

```sh
FIRESIDE_HOME=./alt-identity cargo run -p fireside
```

Text chat understands Discord-style markdown: `**bold**`, `*italic*`, `__underline__`,
`~~strikethrough~~`, `` `code` ``, fenced code blocks, `> ` quotes, `||spoilers||` and links. The
client formats messages when it draws them, so they travel as plain text. Type `:fire:` (with
autocomplete after `:fi`) or use the emoji button to add emoji. Messages of one to three emoji
show large. On servers that offer it, the **GIF** button searches
[KLIPY](https://klipy.com) and sends the GIF you pick as a link, which shows inline like any other
image link. Searching sends what you type to KLIPY and loading GIFs shows KLIPY your IP address,
so the picker only searches when **Settings → Privacy → Show images from links** is on, or after
you allow it for the session. Emoji are drawn with [Twemoji](https://github.com/discord/twemoji), bundled as a colour
font (see `crates/fireside/assets/twemoji`). Twemoji graphics are copyright 2014–2021 Twitter and
2022–present Jason Sofonia & Justine De Caires, licensed
[CC-BY 4.0](https://creativecommons.org/licenses/by/4.0/).

Servers can have their own emoji too. People with the Manage emojis permission upload them in
Server settings → Emoji (PNG, JPEG,
WebP or GIF, up to 256 KB, at most 100 per server), and everyone can then use them as `:name:`
from the picker, autocomplete or by typing. Messages still carry the plain `:name:` text; clients
draw the server's image for it, fetched once by hash like avatars. The server keeps the list under
`[emoji]` in `config.toml` and the images in its database.

React to a message from the smiley on its hover toolbar, or **Add reaction** in its right-click
menu. Each emoji shows once under the message with a count, yours outlined. Press one to add yours
or take it back, and hover it to see who reacted. Reactions can be any standard emoji or one of the
server's own, up to 20 different ones a message.

Anyone who can see a message can join a reaction that's already on it and take theirs back, in
read-only channels too. Putting an emoji on it that it doesn't have needs the **Add new reactions**
permission. `@everyone` has it by default, roles can grant it, and channels can allow or deny it.
That includes one it had until the last person took theirs back. Servers before protocol 35 want the
permission for joining too, so there the app only offers what they allow, and an app from before
then doesn't offer joining without it.

Start a message with `name:` (IRC style, Tab completes it) or write `@name` anywhere to ping
someone: their message row lights up, they hear a chime, and the channel, server and taskbar
show a count until they look. Typing `@` lists who's online, plus roles that allow mentions;
when two people share a name, sending asks which one you meant. `@everyone` pings the whole
server and `@here` whoever is online, but only from someone with the Mention @everyone
permission; from anyone else they're plain text. The server checks every ping against the
message text, so a client can't ping people it doesn't name.

Write `#name` to link to a channel, text or voice: typing `#` lists the ones you can see. A link
shows the channel's name as it is now, so it follows a rename, and pressing one opens the channel, or
a voice channel's chat without joining the call. It pings nobody.

- **By id:** messages carry a link as `#!<id>`, which you can type yourself, or copy with
  **Copy channel link** in a channel's right-click menu. Ids aren't used again after a channel is
  deleted. A name links only if you can see one channel called that, so `#1`, `#hashtag` and colours
  like `#ff8800` stay as they are, as does anything in code.
- **Hidden channels:** a link reads "unknown channel" to whoever can't see its channel, the same as
  for one that was deleted or never existed.
- **Elsewhere:** IRC shows `#name` as the channel is called there, a voice channel's name as plain
  text, and links the names typed there. Apps from before version 50 of the protocol get `#name` as
  text, and servers from before then don't have links.
- **Webhooks and apps** link with `#!<id>`. A `#name` they post stays text, so that nobody can use
  one to find out which hidden channels there are. An app gets a command's arguments as typed.
- **Not covered:** direct messages belong to no server, so `#name` is only text in them, and
  searching for a channel's name doesn't find links to it.

The server remembers how far each identity has read every channel, so coming back shows what
you missed, and reading on one device clears it on the others. A channel with unread messages opens
with a line where they begin, and **Jump to first unread** goes there however far back it is. The
`@` in the channel header lists the messages that mention you, read or not, in the channels you can
see. **Mark all as read** is there and in the server's right-click menu, and **Mark as read** in a
channel's. Nobody else is told what you've read. Counting what you missed never makes a sound;
only messages that arrive while you're connected do. On servers from before version 31 of the
protocol, only what arrives while you're connected is counted, on that device alone.

Only mentions chime and flash the taskbar unless you pick otherwise. Right-click a server or a
channel, press the bell over the chat, or open **Notifications** in the server's settings to
choose all messages, only mentions or nothing, to ignore `@everyone` and `@here` (a message that
also names you still gets through), or to mute it for a while. Channels follow their server until
they have their own setting, and a mute that runs out leaves everything as it was. For a voice
channel this is about its chat; the call sounds the same. Unread marks and mention counts show
either way. These settings stay on your device, separately for each identity.

Roles work like Discord's. Server settings → Roles creates them, with a colour, an icon, a place in the
member list, whether anyone may `@mention` them, and their permissions, grouped as server,
channel, text, voice and member management. A role can only be managed by someone ranked above
it (the server's [owner](#the-servers-owner-optional) can edit any), and moderation (mute, kick, ban, disconnect from voice, giving roles) only reaches people
ranked below you. Server settings → Members lists everyone who has joined, online or not, with
their roles, and can prune people who haven't been seen in a while. Every server starts with
an Admin role, which the first privilege key grants.

A role's icon is one of the server's own emoji or an uploaded picture (PNG, JPEG, WebP or GIF, up to
256 KB). It shows right after members' names in chat and the member list. Someone with several roles
gets the icon of the highest one that has one, whichever role their name's colour comes from.

A role's colour can also be a gradient of two, which runs across members' names from left to right.
Someone with several roles gets the colour or gradient of the highest one that has either. Apps from
before gradients show the first of the two colours.

Every voice channel has a text chat too. During a call, the chat button at the top of the call view
opens it beside the people and streams. The speech bubble on the channel's row opens it without
joining, and has a dot while there's something new. It works as in a text channel: replies, files,
reactions, pins, search, links to messages, slow mode, scheduled messages, notification settings and
what you haven't read all go for it.

- **Who can use it:** whoever has View channel can read all of it, whether or not they were in the
  call when it was written. Send messages in that channel lets them write. Being in the call,
  Connect to voice, and being muted or deafened make no difference. Right-click the channel →
  **Permissions…** to change who can do what.
- **Drafts:** what you've typed there, and the message it replies to, stays with that voice channel
  when you close its chat.
- **Older versions:** apps and servers from before version 43 of the protocol don't have these
  chats, and older apps aren't told about them.

**Kick** and **Ban** are in the right-click menu on someone's name, on their profile card and in
their row's menu in Server settings → Members. Both ask first, with room for a reason of up to 200
characters, which the person is shown. A kick disconnects someone from every device, and they can
come straight back. A ban also keeps their identity out, by any way in, until it's lifted, and works
on people who aren't connected. Neither works on yourself, on the server's owner, or on anyone
ranked level with or above you, and the last person with the Administrator permission can't be
banned. Webhooks and apps can't be kicked or banned; those of someone banned are paused until the ban
is lifted. People with the Ban members permission get Server settings → Bans, which lists who is
banned, why, when and by whom, and lifts bans. Lifting one takes outranking the person, because they
get back the roles they had. Besides the person themselves, only people with the Ban members or View
audit log permission are told why someone was banned.
A ban made before protocol 46 is listed without when and by whom. Servers before then have no ban
list in the app, and there it can only ban people who are connected.

**Time out**, in the same places, keeps someone from taking part for a while: a minute to 28 days,
with a reason if you like. It takes the Time out members permission and follows the same rules as a
ban; when a server is updated to protocol 60, roles with Ban members get it. They, and people with
that permission, see how much longer it lasts and why. It can be ended early or changed to another
length, and it ends by itself, by the server's clock.

- **What they can still do:** read, search and listen, join voice channels, watch streams, set their
  status, and send direct messages, which are between two people.
- **What they can't:** write, edit, delete or schedule messages, react, pin, type, send files or
  voice messages, use app commands or the soundboard, speak, share a screen or camera, change their
  name, picture or profile, or use any permission they have as a moderator or administrator. In a
  call they stay as a listener: the server drops their voice and ends their streams, sound included.
- **Everywhere:** it goes by identity, so it holds on every device, in browsers and over IRC, for
  new connections, and after a restart. A kick or ban leaves it running.
- **What they set up:** scheduled messages that come due meanwhile aren't posted, and stay in their
  list, marked. Webhooks and apps they answer for are paused until it's over, as with a ban.
- **AutoMod:** a message of theirs that was already waiting stays, and a moderator can still approve
  or decline it. They can't take it back until it's over.
- **Signing in:** with their recovery code or on another device they're the same identity, so it's
  still on. As with a ban, their account can't be put on a new identity meanwhile.
- **Administrators** can be timed out by people ranked above them, but not the last one who could
  still act.
- **Older versions:** older apps are told in words when it starts and when they try something, and
  show the person as muted by the server. On older servers it isn't offered.

The host can do it too, also while the server runs (it notices within a few seconds):

```sh
fireside-server --data /srv/fireside timeout set <UID> 2h --reason "calm down"   # 30m, 2h, 3d, 1w…
fireside-server --data /srv/fireside timeout list
fireside-server --data /srv/fireside timeout lift <UID>
```

**Server settings → Audit log** lists who did what, newest first: kicks, bans, lifted bans and
timeouts, with their reasons, how long, and how a timeout ended; channels created, deleted, moved or
edited (name, topic, slow mode and bitrate, before and after); changes to a channel's permissions;
and categories created, renamed, deleted or moved. What's done over IRC is in it too, and timeouts
from the host's command line. It also has AutoMod's history: who approved, declined or took back
which person's message, in which channel and for which words, and what was added to the list or
taken off it. It can show everything, only kicks, bans and timeouts, only channels, or only AutoMod.

- **Who can see it:** people with the View audit log permission. It covers every channel, including
  ones they can't see themselves, and the reasons for kicks, bans and timeouts, so give it to people
  you'd trust with both. Administrators have it already, and so does any role with the whole Server
  management group.
- **How long it's kept:** 90 days, or the newest 100,000 entries if that's less, in the server's
  database. Nobody can edit or delete entries from the app. Names are as they were at the time, so an
  entry still reads once the person or channel is gone.
- **Older versions:** it starts when the server is updated to protocol 57; nothing from before is in
  it. Older apps don't show it, and leave the permission as it is when they edit a role. Timeouts
  are in it from protocol 60; apps from before that say of them that they need an update.

**Server settings → AutoMod** is a list of words and phrases that hold a message back until a
moderator has looked at it. A held message shows in the chat only to its author and to people who can
delete other people's messages in channels they can see, who get **Approve** and **Decline** under it
and a count beside the channel's name. Approved, it appears for everyone where it would have been,
with the time it was sent. Declined, it's deleted and its author is told.

- **What matches:** whole words, in any case and through formatting like `**bold**`. A `*` at the
  start or end matches part of a word: `bad*` also holds "badly". Different spellings (`b4d`, accents)
  aren't caught unless they're on the list too. Up to 500 words and phrases of 60 characters.
- **What's checked:** what people write in channels and voice channels' chats, from the app or IRC,
  sent now or scheduled. Editing a listed word into a message is refused. Not checked: people who can
  delete messages, webhooks and apps, the names of files, and direct messages, which the server can't
  read.
- **Who changes the list:** people with the Edit server permission; only they can see it. Moderators
  are shown which words held a message, and its author isn't.
- **Limits:** 10 messages waiting per person and 100 on a server; more are refused. They wait until
  someone decides, their author deletes them or is banned, or the channel is deleted.
- **History:** **View history** opens the audit log at what was decided, for people with the View
  audit log permission. It doesn't have what the messages said, so a declined one is really gone.
  Messages that went because their author was banned or the channel was deleted aren't listed one by
  one.
- **Older versions:** it needs protocol 58. On older apps and over IRC, the author gets a notice that
  the message is waiting, and nobody can approve or decline.

While someone types in a channel, everyone else viewing it sees "Juniper is typing…" above
the message box, until their message arrives or eight seconds after their last keystroke.

Working on several branches at once (for example one git worktree per agent)?
`tools/fireside-launcher` lists every worktree and, for each one, builds it, runs a local dev
server on its own port, and opens clients with their own identities, already joined to that
server and labelled with the branch. Client 1 is made admin. Run it with
`cargo run --release` in that directory.

There's also a headless test client, and an end-to-end check of direct messages that runs two
identities (in `<dir>/alice` and `<dir>/bob`) against a server:

```sh
cargo run -p fireside-core --example probe -- "fireside://localhost:7710?fp=…"
cargo run -p fireside-core --example dm_e2e -- "fireside://localhost:7710?fp=…" ./dm-test
cargo run -p fireside-core --example typing -- "fireside://localhost:7710?fp=…" ./typing-test
cargo run -p fireside-core --example catch_up -- target/debug/fireside-server ./catch-up-test
cargo run -p fireside-core --example voice_chat -- target/debug/fireside-server ./voice-chat-test
cargo run -p fireside-core --example channel_links -- target/debug/fireside-server ./channel-links-test
```

For video, `PROBE_SHARE=pattern` shares a generated test picture, `PROBE_CAMERAS=2` sends two
generated cameras alongside it, and `PROBE_WATCH=1` watches every stream in the channel; they
print their numbers every second. See the top of
[`probe.rs`](crates/fireside-core/examples/probe.rs) for the rest.
`cargo run -p fireside-video --example cameras` lists the cameras Media Foundation sees, and
`cargo run --release -p fireside-video --example bench` times encoding and decoding on the
processor and on the graphics card, there in AV1 too.

### Headless UI checks

Debug builds include Rune's headless tooling, which renders the UI with fixed demo data and
touches neither the network nor your identity's server list:

```sh
cargo run -p fireside -- --snap snaps/demo.png --scene demo
cargo run -p fireside -- --tree snaps/demo.json --scene demo
```

Scenes include `demo`, `add`, `failed`, `update`, `chat` (formatted messages, jumbo emoji and the
emoji picker), `emoji-suggest` (`:shortcode` autocomplete), `custom-emoji` (a server's own emoji
in messages and the picker), `server-emoji` (managing them), `reactions` and `reaction-picker`
(reactions under messages, and picking one), the GIF picker (`gifs`,
`gifs-search`, `gifs-empty`, `gifs-error`, `gifs-privacy`, `gifs-sent`) and screen sharing with
generated pictures (`share-picker`, `watching`, `watching-full`), cameras and the call view
(`call`, `call-focus`, `camera-picker`), voice channels' chats (`voice-chat`, `voice-chat-watching`,
`voice-chat-unread`), links to channels (`channel-links`, `channel-links-list`), the soundboard (`soundboard`, `server-soundboard`),
direct messages (`dms`,
`dms-queued`, `dms-empty`) and typing indicators (`typing`, `typing-three`); see `SCENES` in
`crates/fireside/src/main.rs` for the rest.

## Releases and updates

Releases are built by [`.github/workflows/release.yml`](.github/workflows/release.yml) for
Windows (x64), Linux (x64 and arm64) and macOS (Apple silicon). Each release has:

- `fireside-<target>[.exe]`: the client
- `fireside-server-<target>[.exe]`: the server
- the same programs compressed, with `.xz` on the end, which updates download
- `fireside-web.tar.gz`: the browser client, as the folder a server's `site_dir` serves
- `THIRD_PARTY_NOTICES.md`: licences of the audio libraries in the client
- `SHA256SUMS`

**Cutting a release:** go to *Actions → Release → Run workflow* and enter the new version
(e.g. `0.2.0`). The workflow bumps `Cargo.toml`, commits `Release v0.2.0`, tags it, builds every
platform and publishes the release with generated notes. Alternatively, bump the version
yourself, commit, and push a `v0.2.0` tag. Versions with a suffix (`0.2.0-beta.1`) become
prereleases.

**Updating:** release builds of the client check GitHub for a newer release on startup. You can
also press the version label at the bottom of the server rail to check. When one is available,
a banner offers **Update**: the client downloads the program for its platform, verifies it against
`SHA256SUMS`, replaces itself, and offers **Restart now**. Set `FIRESIDE_NO_UPDATE_CHECK=1` to
turn the automatic check off; debug builds only check with `FIRESIDE_UPDATE_CHECK=1`.

Administrators can update the server the same way from *Server settings → Overview*: **Check for
updates**, then **Update and restart**. The server downloads and verifies its own binary, replaces
itself and restarts, which disconnects everyone for a moment. On Linux and macOS it restarts in
place (same process id), so systemd keeps running it. The account the server runs as needs write
access to the directory its executable is in.

A server that serves the browser client (`[web] site_dir`) updates that in the same step, from
the release's `fireside-web.tar.gz`, so browsers get the app that matches the server. It needs
write access to `site_dir` as well. The update is both or neither: the new build is downloaded,
verified and unpacked beside the old one before the server replaces itself, and if that fails the
update stops with the reason and nothing has changed. Files in `site_dir` that an update didn't
put there are kept, and a page you edited yourself (one without Rune's `generated by` line) is
left alone: the server then updates only itself. Open tabs keep running the app they loaded until
they're reloaded.

The checksum catches corrupt downloads but isn't a signature: anyone who could publish a release
on this repository could ship an update. Signed releases are on the roadmap. macOS builds aren't
notarised yet, so the first launch needs right-click → Open.

## Roadmap

- [x] Audio: `cpal` capture/playback, Opus encode/decode, jitter buffer, voice activity and push-to-talk
- [x] Noise suppression and echo cancellation, and a microphone test that lets you hear yourself
- [x] Speaking indicators, per-user volume
- [x] Channel categories and topics, edited from the sidebar (right-click, drag to reorder)
- [x] Screen sharing on Windows (H.264 over QUIC streams)
- [x] The sound of a shared window on Windows, with its own volume for each viewer
- [x] Cameras on Windows, several per person, in a call view
- [x] Hardware video encoding on Windows
- [x] Hardware video decoding on Windows
- [x] AV1 for screen shares on Windows, for viewers who can play it (the rest get H.264)
- [ ] Screen and camera capture on macOS and Linux
- [x] Roles and permissions, `@mentions` of people, roles, `@everyone` and `@here`
- [x] Editing your own messages (pencil on hover, right-click, or Up in an empty message box)
- [x] Files on channel and direct messages: attach, paste or drop them, up to the server's size limit
- [x] Catching up: unread messages and mentions kept per identity across devices, with a jump to
  the first unread one, a list of mentions and Mark all as read
- [x] Text chat in voice channels, beside the call or without joining it
- [x] Pinned messages: the pin in a channel's header lists them; people with the Pin messages
  permission pin from a message's hover bar or right-click menu
- [ ] Per-channel permission overrides
- [ ] Identity export/import screen
- [x] Server side of browser support: WebTransport, a site to put behind a tunnel
- [x] Browser build of the client engine (`fireside-core` on wasm32)
- [x] The app in a browser (Rune on wasm32)
- [x] Voice in the browser
- [x] Watching screen shares and cameras in the browser
- [ ] Post-quantum TLS key exchange (switch rustls from ring to aws-lc-rs)
- [x] End-to-end encrypted direct messages
- [ ] Forward secrecy for direct messages (a ratchet)
- [ ] End-to-end encrypted voice (SFrame/MLS)
- [ ] Signed releases (minisign) verified by the updater
- [ ] Installers (MSI, .app/.dmg, AppImage) and a packaged server (deb, Docker image)

## License

[PolyForm Noncommercial 1.0.0](LICENSE). Free for personal, hobby, community, research and other
noncommercial use. Commercial use needs separate permission from the author.
