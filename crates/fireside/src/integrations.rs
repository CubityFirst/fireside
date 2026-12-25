//! Webhooks and apps (see [`fireside_proto::integration`]): setting them up in the server
//! settings, their pictures, and running an app's slash commands from the message box. Drawn by
//! `ui/integrations.rs`.

use std::cell::Cell;
use std::collections::HashMap;

use fireside_core::ServerEvent;
use fireside_proto::integration::{
    AppCommand, AppId, AppSetup, Available, CommandInfo, IntegrationAction, Integrations as Listing, MAX_ARGUMENTS,
    MAX_COMMANDS, SINCE, Secret, SecretFor, WebhookId, author_kind, split_command,
};
use fireside_proto::{AdminAction, Channel, ChannelId, ChannelKind, ClientMsg, ImageHash, Permissions, ServerMsg};
use rune::{Key, KeyEvent, PopupItem, PopupMenu, TextEdit, Tx};

use crate::state::{Page, ServerTab, State, Status};

/// What a form in the settings is for: an existing one, or a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Editing {
    Webhook(Option<WebhookId>),
    App(Option<AppId>),
}

/// A webhook or an app being set up.
pub struct Form {
    /// Bookmark id of the server it's on.
    pub server: u64,
    pub what: Editing,
    pub name: TextEdit,
    pub avatar: Option<ImageHash>,
    /// Where it posts: one for a webhook, any number for an app.
    pub channels: Vec<ChannelId>,
    /// Apps only, like the commands: names and descriptions.
    pub endpoint: TextEdit,
    pub commands: Vec<(TextEdit, TextEdit)>,
}

impl Form {
    fn new(server: u64, what: Editing) -> Self {
        Self {
            server,
            what,
            name: TextEdit::new(""),
            avatar: None,
            channels: Vec::new(),
            endpoint: TextEdit::new(""),
            commands: Vec::new(),
        }
    }
}

/// Something about a webhook or app that asks first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    Renew(SecretFor),
    Delete(SecretFor),
}

/// A command you ran that hasn't been answered.
#[derive(Debug, PartialEq, Eq)]
pub struct Running {
    id: u32,
    server: u64,
    channel: ChannelId,
    app: AppId,
    pub command: String,
    pub arguments: String,
    /// What was in the message box, to put back if it fails.
    draft: String,
}

/// The draft is, or was, a command. If it doesn't work here any more, it mustn't be posted for
/// everyone to read in its place, however it's edited: not until you've been told, or have emptied
/// the box.
#[derive(Default)]
pub(crate) struct Held {
    /// The draft as it was when you were told it wasn't posted. Once you change it after that, it's
    /// yours to post.
    told: Option<String>,
}

/// A secret that was just made. The server tells it only this once, so it waits here until it has
/// been on screen and you've left the page or put it away.
pub struct NewSecret {
    /// Bookmark id of the server it's from.
    pub server: u64,
    pub of: SecretFor,
    pub secret: Secret,
    /// It has been drawn.
    shown: Cell<bool>,
}

/// How a command went, over the message box until you type again.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub server: u64,
    pub channel: ChannelId,
    pub text: String,
    pub failed: bool,
}

/// The commands that fit what's typed after the `/`.
pub struct CommandList {
    pub prefix: String,
    pub items: Vec<AppCommand>,
    pub picked: usize,
}

#[derive(Default)]
pub struct Integrations {
    /// By server.
    available: HashMap<u64, Available>,
    listings: HashMap<u64, Listing>,
    pub form: Option<Form>,
    pub confirm: Option<Confirm>,
    /// A change that's with its server, and the number it went with.
    pub waiting: Option<(u64, u32)>,
    /// Why the last change was refused.
    pub problem: Option<String>,
    secrets: Vec<NewSecret>,
    /// The highlighted command, for what was typed when it was highlighted.
    pick: (String, usize),
    /// Escape closed the command list.
    dismissed: bool,
    running: Vec<Running>,
    outcome: Option<Outcome>,
    pub(crate) held: Option<Held>,
    /// The number the last command or change went with.
    last_id: u32,
}

impl Integrations {
    /// The picture of a webhook or app, by the `author_uid` of its messages.
    pub fn avatar(&self, server: u64, uid: &str) -> Option<ImageHash> {
        author_kind(uid)?;
        self.available.get(&server)?.avatars.iter().find(|(u, _)| u == uid).map(|(_, hash)| *hash)
    }

    pub fn listing(&self, server: u64) -> Option<&Listing> {
        self.listings.get(&server)
    }

    /// The secret that was just made for one of `server`'s, to draw.
    pub fn show_secret(&self, server: u64, of: SecretFor) -> Option<&Secret> {
        let new = self.secrets.iter().find(|n| (n.server, n.of) == (server, of))?;
        new.shown.set(true);
        Some(&new.secret)
    }

    pub fn add_secret(&mut self, server: u64, of: SecretFor, secret: Secret) {
        self.drop_secret(server, of);
        self.secrets.push(NewSecret { server, of, secret, shown: Cell::new(false) });
    }

    pub fn drop_secret(&mut self, server: u64, of: SecretFor) {
        self.secrets.retain(|n| (n.server, n.of) != (server, of));
    }

    /// You left `server`.
    pub fn forget(&mut self, server: u64) {
        self.available.remove(&server);
        self.secrets.retain(|n| n.server != server);
        self.listings.remove(&server);
        self.form.take_if(|f| f.server == server);
        self.waiting.take_if(|(s, _)| *s == server);
        self.running.retain(|r| r.server != server);
        self.outcome.take_if(|o| o.server == server);
    }

    fn next_id(&mut self) -> u32 {
        self.last_id = self.last_id.wrapping_add(1);
        self.last_id
    }

    fn commands_in(&self, server: u64, channel: ChannelId) -> impl Iterator<Item = &AppCommand> {
        let commands = self.available.get(&server).map_or(&[][..], |a| a.commands.as_slice());
        commands.iter().filter(move |c| c.channels.contains(&channel))
    }

    /// The command you ran last in a channel that's still going.
    pub fn running_in(&self, server: u64, channel: ChannelId) -> Option<&Running> {
        self.running.iter().rev().find(|r| (r.server, r.channel) == (server, channel))
    }

    pub fn outcome_in(&self, server: u64, channel: ChannelId) -> Option<&Outcome> {
        self.outcome.as_ref().filter(|o| (o.server, o.channel) == (server, channel))
    }

    /// The form for `asked` (its server and what it's for), if that's still the one open.
    fn form_for(&mut self, asked: (u64, Editing)) -> Option<&mut Form> {
        self.form.as_mut().filter(|f| (f.server, f.what) == asked)
    }

    /// Takes in what `server` has now. What you're editing may have gone from it.
    fn listed(&mut self, server: u64, listing: &Listing) {
        let before = self.listings.insert(server, listing.clone()).unwrap_or_default();
        let (what, name): (_, Option<String>) = match self.form.as_ref().filter(|f| f.server == server).map(|f| f.what)
        {
            Some(Editing::Webhook(Some(id))) if !listing.webhooks.iter().any(|w| w.id == id) => {
                ("webhook", before.webhooks.into_iter().find(|w| w.id == id).map(|w| w.name))
            }
            Some(Editing::App(Some(id))) if !listing.apps.iter().any(|a| a.id == id) => {
                ("app", before.apps.into_iter().find(|a| a.id == id).map(|a| a.setup.name))
            }
            _ => return,
        };
        self.form_gone(what, name.as_deref());
    }

    fn form_gone(&mut self, what: &str, name: Option<&str>) {
        self.form = None;
        let name = name.map_or_else(String::new, |n| format!(", \"{n}\","));
        self.problem = Some(format!(
            "the {what} you were editing{name} was deleted, or you can't see it any more. Your changes weren't saved"
        ));
    }

    /// Takes the channels that aren't there any more out of the form for `server`, which couldn't be
    /// saved with them, and says so. `before` still has their names; `now` is what there is.
    fn check_channels(&mut self, server: u64, before: &[Channel], now: &[Channel]) {
        let Some(form) = self.form.as_mut().filter(|f| f.server == server) else { return };
        let there = |id: &ChannelId| now.iter().any(|c| c.id == *id && c.kind == ChannelKind::Text);
        let gone: Vec<ChannelId> = form.channels.extract_if(.., |id| !there(id)).collect();
        if gone.is_empty() {
            return;
        }
        // A webhook goes with its channel.
        if let Editing::Webhook(Some(id)) = form.what {
            let listed = self.listings.get(&server).and_then(|l| l.webhooks.iter().find(|w| w.id == id));
            let name = listed.map(|w| w.name.clone());
            return self.form_gone("webhook", name.as_deref());
        }
        let name = |id| before.iter().find(|c| c.id == id).map_or("a channel".to_owned(), |c| format!("#{}", c.name));
        let names: Vec<String> = gone.into_iter().map(name).collect();
        let (were, them) = if names.len() == 1 { ("was", "it") } else { ("were", "them") };
        self.problem = Some(format!(
            "{} {were} deleted, or you can't see {them} any more, so you can't use {them} here",
            names.join(", ")
        ));
    }
}

impl State {
    /// Before the server's own state takes the event in.
    pub fn integrations_event(&mut self, index: usize, event: &ServerEvent) {
        let server = self.servers[index].bookmark.id;
        let showing = self.page == Page::ServerSettings(ServerTab::Integrations) && self.selected == Some(index);
        let msg = match event {
            // Any still on its way from a connection you closed may be for another identity.
            ServerEvent::Message(_) if self.servers[index].status != Status::Online => return,
            ServerEvent::Message(msg) => msg,
            ServerEvent::Connected { version, channels, .. } => {
                // Reconnecting closes the old connection without a word.
                self.integrations_lost(server);
                self.hold_command();
                self.integrations.check_channels(server, &self.servers[index].channels, channels);
                // The server only says what's available if something is.
                self.integrations.available.remove(&server);
                if showing && *version >= SINCE {
                    self.send(ClientMsg::FetchIntegrations);
                }
                return;
            }
            ServerEvent::Disconnected { .. } => return self.integrations_lost(server),
            _ => return,
        };
        match msg {
            ServerMsg::Available(available) => {
                self.hold_command();
                self.integrations.available.insert(server, available.clone());
                if showing {
                    // Someone may have changed something.
                    self.send(ClientMsg::FetchIntegrations);
                }
            }
            ServerMsg::Integrations(listing) => self.integrations.listed(server, listing),
            ServerMsg::ChannelsUpdated(now) => {
                self.integrations.check_channels(server, &self.servers[index].channels, now);
            }
            ServerMsg::IntegrationDone { id, error, secret } => {
                let ui = &mut self.integrations;
                if let Some((of, secret)) = secret {
                    ui.add_secret(server, *of, secret.clone());
                }
                if ui.waiting.take_if(|w| *w == (server, *id)).is_some() {
                    ui.problem.clone_from(error);
                    if error.is_none() {
                        ui.form = None;
                    }
                }
            }
            ServerMsg::CommandDone { id, posted, error } => self.command_done(server, *id, *posted, error.as_deref()),
            _ => {}
        }
    }

    /// The connection to `server` ended, so whatever it hadn't answered never will be.
    fn integrations_lost(&mut self, server: u64) {
        let ui = &mut self.integrations;
        if ui.waiting.take_if(|(s, _)| *s == server).is_some() {
            ui.problem = Some("the connection dropped, so that may not have been saved".into());
        }
        let lost: Vec<u32> = ui.running.iter().filter(|r| r.server == server).map(|r| r.id).collect();
        for id in lost {
            self.command_done(server, id, false, Some("the connection dropped before it was done"));
        }
    }

    /// You're someone else now. Nothing the last identity typed, was shown or was waiting for here is
    /// yours, nor is a command left in the message box, which could run as you.
    pub fn reset_integrations(&mut self) {
        self.hold_command();
        if self.integrations.held.is_some() {
            self.draft.clear();
        }
        self.voice_drafts.forget_commands();
        // Numbers go on, so a late answer to the last identity isn't taken for one to you.
        self.integrations = Integrations { last_id: self.integrations.last_id, ..Default::default() };
    }

    // -----------------------------------------------------------------------------------------
    // Settings

    /// The settings page opened: fetch what's on it, since others may have changed it.
    pub fn open_integrations(&mut self) {
        let ui = &mut self.integrations;
        (ui.form, ui.confirm, ui.problem, ui.waiting) = (None, None, None, None);
        // You've seen these and left. Pressing the tab you're on isn't leaving.
        if self.page != Page::ServerSettings(ServerTab::Integrations) {
            ui.secrets.retain(|n| !n.shown.get());
        }
        // Otherwise it's fetched on connecting.
        if self.integrations_ready() {
            self.send(ClientMsg::FetchIntegrations);
        }
    }

    /// Whether changes can be sent. What's sent while reconnecting waits for the new connection, and
    /// would be taken for something the old one never answered.
    fn integrations_ready(&self) -> bool {
        self.current().is_some_and(|s| s.status == Status::Online)
    }

    fn change_integration(&mut self, action: IntegrationAction) {
        let Some(server) = self.current().map(|s| s.bookmark.id) else { return };
        let ui = &mut self.integrations;
        let id = ui.next_id();
        (ui.waiting, ui.problem, ui.confirm) = (Some((server, id)), None, None);
        self.admin(AdminAction::Integration { id, action });
    }

    pub fn edit_integration(&mut self, what: Editing, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let id = server.bookmark.id;
        let mut form = Form::new(id, what);
        let listing = self.integrations.listings.get(&id);
        // Where you were. From a voice channel's chat, the text channel before it, or the first.
        let open = server.text_channel.filter(|id| server.text_channels().iter().any(|c| c.id == *id));
        let here = open.or_else(|| server.landing_channel());
        match what {
            Editing::Webhook(None) => form.channels = here.into_iter().collect(),
            Editing::App(None) => {
                form.channels = here.into_iter().collect();
                form.commands = vec![(TextEdit::new(""), TextEdit::new(""))];
            }
            Editing::Webhook(Some(webhook)) => {
                let Some(w) = listing.and_then(|l| l.webhooks.iter().find(|w| w.id == webhook)) else { return };
                (form.name, form.avatar, form.channels) = (TextEdit::new(&w.name), w.avatar, vec![w.channel]);
            }
            Editing::App(Some(app)) => {
                let Some(a) = listing.and_then(|l| l.apps.iter().find(|a| a.id == app)) else { return };
                let AppSetup { name, avatar, endpoint, channels, commands } = &a.setup;
                (form.name, form.avatar, form.channels) = (TextEdit::new(name), *avatar, channels.clone());
                form.endpoint = TextEdit::new(endpoint);
                form.commands =
                    commands.iter().map(|c| (TextEdit::new(&c.name), TextEdit::new(&c.description))).collect();
            }
        }
        let ui = &mut self.integrations;
        (ui.form, ui.confirm, ui.problem) = (Some(form), None, None);
        // The list may be from before one of its channels went.
        if let Some(server) = self.selected.and_then(|i| self.servers.get(i)) {
            ui.check_channels(id, &server.channels, &server.channels);
        }
        tx.focus_when_shown(crate::ui::integrations::NAME, false);
    }

    pub fn cancel_integration(&mut self) {
        let ui = &mut self.integrations;
        // Whatever becomes of a change that was already sent, it isn't about the next form.
        (ui.form, ui.problem, ui.waiting) = (None, None, None);
    }

    /// The form, for its text fields. Always there while they show.
    pub fn integration_form(&mut self) -> &mut Form {
        self.integrations.form.get_or_insert_with(|| Form::new(0, Editing::Webhook(None)))
    }

    pub fn save_integration(&mut self) {
        let Some(form) = &self.integrations.form else { return };
        // The form stays while you look at another server.
        if self.integrations.waiting.is_some()
            || !self.integrations_ready()
            || self.current().is_none_or(|s| s.bookmark.id != form.server)
        {
            return;
        }
        let (name, avatar) = (form.name.text.clone(), form.avatar);
        let action = match form.what {
            Editing::Webhook(Some(webhook)) => IntegrationAction::UpdateWebhook { webhook, name, avatar },
            Editing::Webhook(None) => {
                let Some(&channel) = form.channels.first() else {
                    self.integrations.problem = Some("pick a channel for it first".into());
                    return;
                };
                IntegrationAction::CreateWebhook { channel, name, avatar }
            }
            Editing::App(app) => {
                let (endpoint, channels) = (form.endpoint.text.clone(), form.channels.clone());
                let commands = form
                    .commands
                    .iter()
                    .filter(|(name, description)| !(name.text.trim().is_empty() && description.text.trim().is_empty()))
                    .map(|(name, description)| CommandInfo {
                        name: name.text.clone(),
                        description: description.text.clone(),
                    })
                    .collect();
                IntegrationAction::SaveApp { app, setup: AppSetup { name, avatar, endpoint, channels, commands } }
            }
        };
        self.change_integration(action);
    }

    /// Does what was asked about.
    pub fn confirm_integration(&mut self) {
        let Some(confirm) = self.integrations.confirm.filter(|_| self.integrations_ready()) else { return };
        let action = match confirm {
            Confirm::Renew(SecretFor::Webhook(webhook)) => IntegrationAction::RegenerateWebhook { webhook },
            Confirm::Renew(SecretFor::App(app)) => IntegrationAction::RegenerateApp { app },
            Confirm::Delete(SecretFor::Webhook(webhook)) => IntegrationAction::DeleteWebhook { webhook },
            Confirm::Delete(SecretFor::App(app)) => IntegrationAction::DeleteApp { app },
        };
        if let (Confirm::Delete(of), Some(server)) = (confirm, self.current().map(|s| s.bookmark.id)) {
            self.integrations.drop_secret(server, of);
        }
        self.change_integration(action);
    }

    pub fn pick_integration_avatar(&mut self, tx: &mut Tx) {
        let Some(asked) = self.integrations.form.as_ref().map(|f| (f.server, f.what)) else { return };
        let limits = (fireside_proto::MAX_IMAGE_BYTES, crate::state::ICON_SIDE);
        self.pick_server_image(tx, "Choose a picture", limits, move |s, hash| {
            // Another form may be open by now.
            if let Some(form) = s.integrations.form_for(asked) {
                form.avatar = Some(hash);
            }
        });
    }

    /// The menu of channels a new webhook can post in.
    pub fn webhook_channel_menu(&mut self, tx: &mut Tx) {
        let (Some(server), Some(form)) = (self.current(), &self.integrations.form) else { return };
        let asked = (form.server, form.what);
        let mut menu = PopupMenu::new();
        for c in server.text_channels() {
            let picked = form.channels.contains(&c.id);
            menu = menu.item(PopupItem::new(c.id.to_string(), format!("#{}", c.name)).checked(picked));
        }
        tx.popup_menu(menu, crate::ui::integrations::CHANNEL.to_owned(), move |s: &mut State, pick, _| {
            // It may have gone while the menu was open, and so may the form.
            let there = |id: &ChannelId| s.current().is_some_and(|sv| sv.text_channels().iter().any(|c| c.id == *id));
            if let Some(id) = pick.and_then(|p| p.parse().ok()).filter(there)
                && let Some(form) = s.integrations.form_for(asked)
            {
                form.channels = vec![id];
            }
        });
    }

    pub fn toggle_app_channel(&mut self, channel: ChannelId) {
        let channels = &mut self.integration_form().channels;
        match channels.iter().position(|c| *c == channel) {
            Some(i) => drop(channels.remove(i)),
            None => channels.push(channel),
        }
    }

    pub fn add_app_command(&mut self, tx: &mut Tx) {
        let commands = &mut self.integration_form().commands;
        if commands.len() < MAX_COMMANDS {
            commands.push((TextEdit::new(""), TextEdit::new("")));
            tx.focus_when_shown(crate::ui::integrations::command_key(commands.len() - 1), false);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Commands

    /// The commands to offer for the draft: those in this channel that start with what's typed,
    /// while it's a `/` and part of a name.
    pub fn command_list(&self) -> Option<CommandList> {
        let server = self.current().filter(|s| s.status == Status::Online)?;
        let channel = server.text_channel?;
        let prefix = self.draft.text.strip_prefix('/')?;
        if !self.draft.focused || self.integrations.dismissed || prefix.contains(char::is_whitespace) {
            return None;
        }
        let prefix = prefix.to_ascii_lowercase();
        let commands = self.integrations.commands_in(server.bookmark.id, channel);
        let mut items: Vec<AppCommand> = commands.filter(|c| c.name.starts_with(&prefix)).cloned().collect();
        items.sort_by(|a, b| a.name.cmp(&b.name));
        let picked = match &self.integrations.pick {
            (typed, i) if *typed == prefix => (*i).min(items.len().saturating_sub(1)),
            _ => 0,
        };
        (!items.is_empty()).then_some(CommandList { prefix, items, picked })
    }

    /// Keys in the message box while the command list shows. True when the key was used.
    pub fn command_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        if matches!(event.key, Key::Text(_)) {
            self.integrations.outcome = None;
        }
        if !self.draft.text.starts_with('/') {
            self.integrations.dismissed = false;
        }
        let m = event.mods;
        let plain = !(m.ctrl || m.alt || m.logo || m.cmd);
        let Some(CommandList { prefix, items, picked }) = self.command_list() else { return false };
        let n = items.len();
        let mut go = |s: &mut Self, index: usize| {
            s.integrations.pick = (prefix.clone(), index);
            tx.scroll_into_view(crate::ui::integrations::option_key(index));
        };
        match event.key {
            Key::Up if plain => go(self, (picked + n - 1) % n),
            Key::Down if plain => go(self, (picked + 1) % n),
            // Typed in full: Enter runs it.
            Key::Enter if items[picked].name == prefix => return false,
            Key::Tab | Key::Enter if plain && !m.shift => self.accept_command(&items[picked].name),
            Key::Escape => self.integrations.dismissed = true,
            _ => return false,
        }
        true
    }

    /// Puts a command in the message box, ready for what goes after it.
    pub fn accept_command(&mut self, name: &str) {
        let text = format!("/{name} ");
        self.draft.set_selection(0, self.draft.text.len());
        self.draft.insert(&text);
    }

    /// The draft was edited by hand. Emptying the box lets go of a command that was in it, and undo
    /// can't bring that back.
    pub fn draft_edited(&mut self) {
        // While something's being composed, stopping that puts back what it was replacing.
        if self.draft.text.trim().is_empty() && !self.draft.is_composing() && self.integrations.held.take().is_some() {
            self.draft.clear();
        }
    }

    /// Remembers that the draft is a command, if it is one where you are. Call this before that
    /// may stop being so.
    pub fn hold_command(&mut self) {
        let Some((server, channel)) = self.current().and_then(|s| Some((s.bookmark.id, s.text_channel?))) else {
            return;
        };
        let commands: Vec<&AppCommand> = self.integrations.commands_in(server, channel).collect();
        if commands.is_empty() {
            return;
        }
        let typed = self.draft.text.trim_start().strip_prefix('/').map(str::to_ascii_lowercase);
        let is_one = typed.is_some_and(|typed| match typed.split_once(char::is_whitespace) {
            Some((name, _)) => commands.iter().any(|c| c.name == name),
            // It could still become one.
            None => commands.iter().any(|c| c.name.starts_with(&typed)),
        });
        if is_one {
            self.integrations.held = Some(Held::default());
        } else {
            // It may have been one before the last edits, and undo mustn't bring that back later as
            // if it were any other text.
            self.draft.clear_history();
        }
    }

    /// True, saying why, if the draft was a command that doesn't work here now. It can be posted once
    /// it's changed after that.
    fn held_back(&mut self, server: u64, channel: ChannelId) -> bool {
        let text = self.draft.text.trim();
        let Some(held) = &mut self.integrations.held else { return false };
        if held.told.as_ref().is_some_and(|told| told != text) {
            self.integrations.held = None;
            return false;
        }
        held.told = Some(text.to_owned());
        let text = "This started as a command that doesn't work here now, so nothing was posted. To send it as a \
                    message anyway, change it first."
            .to_owned();
        self.integrations.outcome = Some(Outcome { server, channel, text, failed: true });
        true
    }

    /// Runs the draft, if it's one of this channel's commands; any other text starting with a `/`
    /// is a message like the rest, unless it was a command until now. True if there's nothing to
    /// post, which includes a command that can't run as it is: the draft stays, with why over it.
    pub fn run_draft(&mut self, send_at: Option<i64>) -> bool {
        let Some(server) = self.current().filter(|s| s.status == Status::Online) else { return false };
        let (Some(channel), server) = (server.text_channel, server.bookmark.id) else { return false };
        let command = split_command(&self.draft.text).and_then(|(name, arguments)| {
            let app = self.integrations.commands_in(server, channel).find(|c| c.name == name)?.app;
            Some((app, name, arguments))
        });
        let Some((app, name, arguments)) = command else { return self.held_back(server, channel) };
        let files = self
            .channel_spot()
            .is_some_and(|spot| self.attach.reading(&spot) > 0 || !self.attach.drafts(&spot).is_empty());
        let refusal = if send_at.is_some() {
            Some("Commands can't be scheduled. Press Enter to run it now.".to_owned())
        } else if files {
            Some("Commands can't take files. Remove them to run it.".to_owned())
        } else if arguments.len() > MAX_ARGUMENTS {
            Some(format!("That's too long: at most {MAX_ARGUMENTS} bytes can follow a command."))
        } else {
            None
        };
        if let Some(text) = refusal {
            self.integrations.outcome = Some(Outcome { server, channel, text, failed: true });
            return true;
        }
        // As for a message, Enter waits for the countdown.
        if self.slow_mode_wait(crate::slow_mode::now_ms()).is_some() {
            return true;
        }
        let arguments = arguments.to_owned();
        let ui = &mut self.integrations;
        let id = ui.next_id();
        ui.outcome = None;
        ui.held = None;
        ui.dismissed = false;
        ui.running.push(Running {
            id,
            server,
            channel,
            app,
            command: name.clone(),
            arguments: arguments.clone(),
            draft: self.draft.text.clone(),
        });
        self.send(ClientMsg::RunCommand { id, channel, app, command: name, arguments });
        self.typing_sent = None;
        self.draft.clear();
        self.show_latest();
        true
    }

    fn command_done(&mut self, server: u64, id: u32, posted: bool, error: Option<&str>) {
        let running = &mut self.integrations.running;
        let Some(i) = running.iter().position(|r| (r.server, r.id) == (server, id)) else { return };
        let Running { channel, command, draft, .. } = running.remove(i);
        let here = self.current().is_some_and(|s| s.bookmark.id == server && s.text_channel == Some(channel));
        let text = match error {
            Some(why) => format!("/{command} didn't work: {why}."),
            // It has nothing to show for itself otherwise.
            None if !posted => format!("/{command} ran. It had nothing to say."),
            None => return,
        };
        // Never over something you're typing.
        if error.is_some() && here && self.draft.text.trim().is_empty() {
            let focused = self.draft.focused;
            self.draft = TextEdit::new(&draft);
            self.draft.set_caret(draft.len());
            self.draft.focused = focused;
            self.integrations.dismissed = true;
            // It may have failed because it's gone.
            self.integrations.held = Some(Held::default());
        }
        self.integrations.outcome = Some(Outcome { server, channel, text, failed: error.is_some() });
    }

    pub fn dismiss_outcome(&mut self) {
        self.integrations.outcome = None;
    }
}

impl crate::state::Server {
    /// Text channels in the order the sidebar has them.
    pub fn text_channels(&self) -> Vec<&fireside_proto::Channel> {
        self.channels.iter().filter(|c| c.kind == ChannelKind::Text).collect()
    }

    /// Whether you may set up webhooks and apps here.
    pub fn can_integrate(&self) -> bool {
        self.supports(SINCE) && self.can(Permissions::MANAGE_WEBHOOKS)
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::store::Bookmark;
    use fireside_core::{Command, Event};
    use rune::{Env, Mods, Runtime};

    use super::*;
    use crate::state::Server;
    use crate::ui::emoji_picker::COMPOSER;

    /// On #general, with /roll there and the other app's commands in #announcements too.
    fn state() -> State {
        let mut s = crate::offline_state();
        crate::webhook_chat(&mut s);
        s
    }

    fn hear(s: &mut State, msg: ServerMsg) {
        s.apply(Event::Server { server: 1, event: ServerEvent::Message(msg) });
    }

    fn done(s: &mut State, id: u32, error: Option<&str>, secret: Option<(SecretFor, Secret)>) {
        hear(s, ServerMsg::IntegrationDone { id, error: error.map(str::to_owned), secret });
    }

    fn fail(s: &mut State, id: u32, why: &str) {
        hear(s, ServerMsg::CommandDone { id, posted: false, error: Some(why.into()) });
    }

    fn write(s: &mut State, text: &str) {
        s.draft = TextEdit::new(text);
        s.draft.set_caret(text.len());
        s.draft.focused = true;
        s.draft_edited();
    }

    fn press(s: &mut State, key: Key) -> bool {
        s.command_key(&KeyEvent { key, mods: Mods::default() }, &mut Tx::default())
    }

    fn offered(s: &State) -> Vec<String> {
        s.command_list().map_or_else(Vec::new, |l| l.items.into_iter().map(|c| c.name).collect())
    }

    #[test]
    fn commands_are_offered_where_they_work() {
        let mut s = state();
        write(&mut s, "/");
        assert_eq!(offered(&s), ["deploy", "deploy-status", "remind-everyone-about-the-raid-x", "roll"]);
        write(&mut s, "/DEP");
        assert_eq!(offered(&s), ["deploy", "deploy-status"]);
        for text in ["/deploy ", "/nothing", "see /deploy", ""] {
            write(&mut s, text);
            assert!(offered(&s).is_empty(), "{text}");
        }
        // Campfire's /roll isn't in #announcements, and nothing is in #rules.
        write(&mut s, "/");
        s.servers[0].text_channel = Some(7);
        assert!(!offered(&s).contains(&"roll".to_owned()) && offered(&s).len() == 3);
        s.servers[0].text_channel = Some(6);
        assert!(offered(&s).is_empty());
    }

    #[test]
    fn keys_pick_a_command_and_enter_runs_a_finished_one() {
        let mut s = state();
        write(&mut s, "/dep");
        assert!(press(&mut s, Key::Down));
        assert!(press(&mut s, Key::Enter));
        assert_eq!(s.draft.text, "/deploy-status ");
        // Typed in full, so Enter is left for the message box to send.
        write(&mut s, "/deploy");
        assert!(!press(&mut s, Key::Enter));
        assert!(press(&mut s, Key::Tab));
        assert_eq!(s.draft.text, "/deploy ");
        // Escape closes the list until the next command.
        write(&mut s, "/dep");
        assert!(press(&mut s, Key::Escape));
        assert!(offered(&s).is_empty());
        write(&mut s, "");
        press(&mut s, Key::Text("/".into()));
        write(&mut s, "/");
        assert!(!offered(&s).is_empty());
    }

    #[test]
    fn a_command_is_run_instead_of_posted() {
        let mut s = state();
        write(&mut s, "/Roll  2d6 ");
        s.send_draft();
        let run = s.integrations.running_in(1, 1).expect("running");
        assert_eq!((run.app, run.command.as_str(), run.arguments.as_str()), (1, "roll", "2d6"));
        assert!(s.draft.text.is_empty());
        // The answer came as a message, so there's nothing to add.
        hear(&mut s, ServerMsg::CommandDone { id: 1, posted: true, error: None });
        assert!(s.integrations.running_in(1, 1).is_none() && s.integrations.outcome_in(1, 1).is_none());
        // One that says nothing is still seen to have run, whatever else the app says meanwhile.
        write(&mut s, "/roll");
        s.send_draft();
        let answer = crate::chat_message(100, "Campfire", 1_700_001_000, "> Juniper used /roll\n9", None);
        hear(&mut s, ServerMsg::Text(fireside_proto::TextMessage { author_uid: "app.1".into(), ..answer }));
        hear(&mut s, ServerMsg::CommandDone { id: 2, posted: false, error: None });
        assert!(s.integrations.outcome_in(1, 1).is_some_and(|o| !o.failed));
        // Any other text with a slash is a message.
        for text in ["/shrug", "/etc/hosts", "/ roll"] {
            write(&mut s, text);
            assert!(!s.run_draft(None), "{text}");
        }
    }

    #[test]
    fn a_failed_command_comes_back_unless_you_are_typing() {
        let mut s = state();
        let fail = |s: &mut State, id| fail(s, id, "it didn't answer");
        write(&mut s, "/deploy lantern");
        s.send_draft();
        fail(&mut s, 1);
        assert_eq!(s.draft.text, "/deploy lantern");
        let outcome = s.integrations.outcome_in(1, 1).expect("says why");
        assert!(outcome.failed);
        assert_eq!(outcome.text, "/deploy didn't work: it didn't answer.");
        s.send_draft();
        write(&mut s, "meanwhile");
        fail(&mut s, 2);
        assert_eq!(s.draft.text, "meanwhile");
        // A dropped connection ends them too.
        write(&mut s, "/roll");
        s.send_draft();
        s.integrations_event(0, &ServerEvent::Disconnected { reason: "gone".into() });
        assert!(s.integrations.running.is_empty());
        assert_eq!(s.draft.text, "/roll");
    }

    #[test]
    fn a_command_cant_be_scheduled_or_too_long() {
        let mut s = state();
        let long = format!("/roll {}", "x".repeat(MAX_ARGUMENTS + 1));
        for (text, at) in [("/roll", Some(1_900_000_000)), (long.as_str(), None)] {
            write(&mut s, text);
            s.submit_draft(at);
            assert_eq!(s.draft.text, text);
            assert!(s.integrations.running.is_empty());
            assert!(s.integrations.outcome_in(1, 1).is_some_and(|o| o.failed));
        }
    }

    #[test]
    fn a_refused_change_keeps_the_form_and_a_done_one_closes_it() {
        let mut s = state();
        s.open_server_settings(ServerTab::Integrations);
        s.edit_integration(Editing::Webhook(None), &mut Tx::default());
        s.integration_form().name = TextEdit::new("Juniper");
        s.save_integration();
        assert_eq!(s.integrations.waiting, Some((1, 1)));
        // The server sends the list after a refusal as well.
        let listing = s.integrations.listing(1).unwrap().clone();
        done(&mut s, 1, Some("that's a member's name"), None);
        hear(&mut s, ServerMsg::Integrations(listing.clone()));
        assert_eq!(s.integrations.problem.as_deref(), Some("that's a member's name"));
        assert_eq!(s.integrations.form.as_ref().unwrap().name.text, "Juniper");

        s.save_integration();
        let secret = Secret("https://fireside.example/api/webhooks/9/EXAMPLE".into());
        done(&mut s, 2, None, Some((SecretFor::Webhook(9), secret)));
        hear(&mut s, ServerMsg::Integrations(listing));
        assert!(s.integrations.form.is_none() && s.integrations.problem.is_none());
        assert_eq!(s.integrations.secrets.len(), 1);
    }

    /// Two servers, with the page of the first one open on a form.
    fn editing(what: Editing) -> State {
        let mut s = state();
        let other = Bookmark { id: 2, name: "Other".into(), address: "other.example".into(), fingerprint: None };
        s.servers.truncate(1);
        s.servers.push(Server::new(other));
        (s.servers[1].status, s.servers[1].session) = (Status::Online, Some(1));
        s.open_server_settings(ServerTab::Integrations);
        s.edit_integration(what, &mut Tx::default());
        s.integration_form().name = TextEdit::new("Pager");
        s
    }

    fn shown(s: State) -> Runtime<State> {
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 2400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    #[test]
    fn a_picture_picked_for_one_form_doesnt_land_on_another() {
        let png = crate::sunset_png(40, 40);
        let hash = fireside_proto::image::hash(&png);
        let mine = Editing::Webhook(Some(1));
        for (then, lands) in [(mine, true), (Editing::Webhook(Some(2)), false), (Editing::App(None), false)] {
            let mut rt = shown(editing(mine));
            rt.update(|s, tx| s.pick_integration_avatar(tx));
            rt.update(|s, tx| s.edit_integration(then, tx));
            rt.frame(0.1);
            let file = rune::FileHandle::from_bytes("face.png", png.clone());
            rt.resolve_file_dialog_handles(Some(vec![file])).unwrap();
            rt.frame(0.2);
            let form = rt.state.integrations.form.as_ref().unwrap();
            assert_eq!(form.avatar == Some(hash), lands, "{then:?}");
        }
    }

    #[test]
    fn a_channel_picked_after_the_form_closed_opens_no_other() {
        let mut rt = shown(editing(Editing::Webhook(None)));
        rt.click(crate::ui::integrations::CHANNEL);
        rt.resolve_popup(Some("7")).unwrap();
        assert_eq!(rt.state.integrations.form.as_ref().unwrap().channels, [7]);
        rt.frame(0.1);
        rt.click(crate::ui::integrations::CHANNEL);
        // The server's answer closes it.
        rt.update(|s, _| s.integrations.form = None);
        rt.resolve_popup(Some("1")).unwrap();
        assert!(rt.state.integrations.form.is_none());
    }

    #[test]
    fn only_its_own_answer_ends_the_wait_for_a_change() {
        let mut s = editing(Editing::Webhook(Some(1)));
        let listing = s.integrations.listing(1).unwrap().clone();
        s.save_integration();
        // An answer to an earlier refresh, an error about something else, and all of it from
        // another server.
        let error = || ServerMsg::Error { message: "you can't pin that".into() };
        for msg in [ServerMsg::Integrations(listing.clone()), error()] {
            hear(&mut s, msg);
        }
        let from_other = |event| Event::Server { server: 2, event };
        for msg in [
            ServerMsg::Integrations(Listing::default()),
            error(),
            ServerMsg::IntegrationDone { id: 1, error: None, secret: None },
        ] {
            s.apply(from_other(ServerEvent::Message(msg)));
        }
        s.apply(from_other(ServerEvent::Disconnected { reason: "gone".into() }));
        done(&mut s, 7, None, None);
        assert_eq!((s.integrations.waiting, &s.integrations.problem), (Some((1, 1)), &None));
        assert_eq!(s.integrations.form.as_ref().unwrap().name.text, "Pager");
        done(&mut s, 1, Some("no"), None);
        assert_eq!((s.integrations.waiting, s.integrations.problem.as_deref()), (None, Some("no")));
        assert!(s.integrations.form.is_some());

        // Its own server going away does end it, and keeps what you wrote.
        s.save_integration();
        s.integrations_event(0, &ServerEvent::Disconnected { reason: "gone".into() });
        assert!(s.integrations.waiting.is_none() && s.integrations.form.is_some());
        assert!(s.integrations.problem.as_ref().unwrap().contains("may not have been saved"));

        // One you cancelled has nothing to do with the next form.
        s.save_integration();
        s.cancel_integration();
        s.edit_integration(Editing::Webhook(None), &mut Tx::default());
        done(&mut s, 3, None, None);
        assert!(s.integrations.form.is_some());
    }

    /// A webhook's new URL, made up.
    fn url() -> Option<(SecretFor, Secret)> {
        Some((SecretFor::Webhook(1), Secret("https://fireside.example/api/webhooks/1/EXAMPLE".into())))
    }

    /// Draws the page that's open, and returns how many secrets are kept and how many have been seen.
    fn secrets(s: &State) -> (usize, usize) {
        if s.page == Page::ServerSettings(ServerTab::Integrations) {
            let _ = crate::ui::integrations::settings(s, &crate::theme::palette());
        }
        let kept = &s.integrations.secrets;
        (kept.len(), kept.iter().filter(|n| n.shown.get()).count())
    }

    #[test]
    fn a_secret_waits_until_its_been_seen() {
        // Asked for on the first server, and answered after leaving the page.
        let hidden = || {
            let mut s = editing(Editing::Webhook(Some(1)));
            let listing = s.integrations.listing(1).unwrap().clone();
            s.integrations.listings.insert(2, listing);
            s.save_integration();
            s.close_settings();
            done(&mut s, 1, None, url());
            assert_eq!(secrets(&s), (1, 0));
            s
        };
        let mut s = hidden();
        // Another server has a webhook with the same id.
        s.select(1);
        s.open_server_settings(ServerTab::Integrations);
        assert_eq!(secrets(&s), (1, 0), "not on another server");
        s.select(0);
        s.open_server_settings(ServerTab::Integrations);
        assert_eq!(secrets(&s), (1, 1));
        s.open_server_settings(ServerTab::Integrations);
        assert_eq!(secrets(&s), (1, 1), "you're still there");
        s.open_server_settings(ServerTab::Overview);
        s.open_server_settings(ServerTab::Integrations);
        assert_eq!(secrets(&s), (0, 0));

        // One from each server at once, and putting one away.
        let mut s = hidden();
        let msg = ServerMsg::IntegrationDone { id: 5, error: None, secret: url() };
        s.apply(Event::Server { server: 2, event: ServerEvent::Message(msg) });
        assert_eq!(secrets(&s), (2, 0));
        s.integrations.drop_secret(1, SecretFor::Webhook(1));
        assert_eq!(s.integrations.secrets[0].server, 2);

        // Leaving the server, or becoming someone else.
        let mut s = hidden();
        s.remove_server(1);
        assert_eq!(secrets(&s), (0, 0));
        let mut s = hidden();
        s.apply(Event::IdentitySwitched);
        assert_eq!(secrets(&s), (0, 0));
        done(&mut s, 2, None, url());
        assert_eq!(secrets(&s), (0, 0), "nor one that was on its way");
    }

    #[test]
    fn a_channel_that_goes_leaves_the_form() {
        let without =
            |s: &State, id| -> Vec<Channel> { s.servers[0].channels.iter().filter(|c| c.id != id).cloned().collect() };
        let problem = |s: &State| s.integrations.problem.clone().unwrap_or_default();
        let update = |s: &mut State, id| {
            let now = without(s, id);
            hear(s, ServerMsg::ChannelsUpdated(now));
        };

        // No new listing comes with these.
        let mut s = editing(Editing::App(Some(2)));
        assert_eq!(s.integration_form().channels, [1, 2, 7]);
        update(&mut s, 6);
        assert!(s.integrations.problem.is_none(), "one it isn't in");
        update(&mut s, 7);
        assert_eq!(s.integration_form().channels, [1, 2]);
        assert!(problem(&s).contains("#announcements"), "{}", problem(&s));
        s.save_integration();
        assert!(s.integrations.waiting.is_some());

        // Or it went while the connection was down.
        let mut s = editing(Editing::App(Some(2)));
        let at = &s.servers[0];
        let back = ServerEvent::Connected {
            version: at.protocol,
            session: 1,
            info: at.info.clone().unwrap(),
            roles: at.roles.clone(),
            channels: without(&s, 7),
            users: at.users.clone(),
            categories: at.categories.clone(),
        };
        s.apply(Event::Server { server: 1, event: back });
        assert_eq!(s.integration_form().channels, [1, 2]);
        assert!(problem(&s).contains("#announcements"));

        // Or before the form opened, after the listing came.
        let mut s = editing(Editing::Webhook(None));
        update(&mut s, 7);
        s.edit_integration(Editing::App(Some(2)), &mut Tx::default());
        assert_eq!(s.integration_form().channels, [1, 2]);
        assert!(problem(&s).contains("a channel was deleted"));

        // A new webhook needs another one.
        let mut s = editing(Editing::Webhook(None));
        assert_eq!(s.integration_form().channels, [1]);
        update(&mut s, 1);
        assert!(s.integration_form().channels.is_empty() && problem(&s).contains("#general"));
        s.save_integration();
        assert!(s.integrations.waiting.is_none() && problem(&s).contains("pick a channel"));
        assert_eq!(s.integration_form().name.text, "Pager");

        // An old one went with its channel.
        let mut s = editing(Editing::Webhook(Some(1)));
        update(&mut s, 1);
        assert!(s.integrations.form.is_none() && problem(&s).contains("Build alerts"));
    }

    #[test]
    fn a_form_goes_with_what_its_for() {
        for (what, name) in [(Editing::Webhook(Some(1)), "Build alerts"), (Editing::App(Some(1)), "Campfire")] {
            let mut s = editing(what);
            let mut listing = s.integrations.listing(1).unwrap().clone();
            hear(&mut s, ServerMsg::Integrations(listing.clone()));
            assert!(s.integrations.form.is_some() && s.integrations.problem.is_none());
            listing.webhooks.retain(|w| w.id != 1);
            listing.apps.retain(|a| a.id != 1);
            hear(&mut s, ServerMsg::Integrations(listing.clone()));
            assert!(s.integrations.form.is_none(), "{what:?}");
            let why = s.integrations.problem.clone().unwrap();
            assert!(why.contains(name) && why.contains("deleted") && why.contains("can't see"), "{why}");
            // A new one isn't in the list yet.
            s.edit_integration(Editing::Webhook(None), &mut Tx::default());
            hear(&mut s, ServerMsg::Integrations(listing));
            assert!(s.integrations.form.is_some());
        }
    }

    /// What Enter posts, if anything.
    fn posted(s: &mut State) -> Option<String> {
        let draft = s.draft.text.clone();
        s.send_draft();
        s.draft.text.is_empty().then_some(draft)
    }

    fn refused(s: &mut State) {
        let draft = s.draft.text.clone();
        s.integrations.outcome = None;
        assert_eq!(posted(s), None);
        assert_eq!(s.draft.text, draft);
        let id = s.servers[s.selected.unwrap()].bookmark.id;
        let why = s.integrations.outcome_in(id, s.servers[s.selected.unwrap()].text_channel.unwrap());
        assert!(why.is_some_and(|o| o.failed && o.text.contains("doesn't work here now")), "{draft}");
        assert!(s.integrations.running.is_empty());
    }

    #[test]
    fn a_command_is_never_posted_as_a_message_when_its_app_goes() {
        let gone = || ServerMsg::Available(Available::default());
        // It failed because the app was deleted, whichever of that is heard first.
        for before in [true, false] {
            let mut s = state();
            write(&mut s, "/deploy hunter2");
            s.send_draft();
            if before {
                hear(&mut s, gone());
            }
            fail(&mut s, 1, "there's no such command here any more");
            if !before {
                hear(&mut s, gone());
            }
            assert_eq!(s.draft.text, "/deploy hunter2");
            refused(&mut s);
            refused(&mut s);
            // Changing it says you've read that.
            write(&mut s, "/deploy is broken again");
            assert_eq!(posted(&mut s).as_deref(), Some("/deploy is broken again"));
        }
        // It goes while you're typing the name, or what goes after it.
        for typed in ["/", "/dep", "/deploy", "/Deploy hun"] {
            let mut s = state();
            write(&mut s, typed);
            hear(&mut s, gone());
            write(&mut s, "/deploy hunter2");
            refused(&mut s);
            s.submit_draft(Some(crate::state::unix_now() + 3600));
            assert_eq!(s.draft.text, "/deploy hunter2", "nor later");
        }
        // One that's back runs.
        let mut s = state();
        let available = s.integrations.available[&1].clone();
        write(&mut s, "/deploy lantern");
        hear(&mut s, gone());
        refused(&mut s);
        hear(&mut s, ServerMsg::Available(available));
        s.send_draft();
        assert!(s.integrations.running_in(1, 1).is_some());
        // What never was one is a message, as is a new one of the same name.
        for typed in ["/shrug", "/etc/hosts is wrong"] {
            let mut s = state();
            write(&mut s, typed);
            hear(&mut s, gone());
            assert_eq!(posted(&mut s).as_deref(), Some(typed));
        }
        let mut s = state();
        write(&mut s, "/deploy");
        hear(&mut s, gone());
        write(&mut s, "");
        write(&mut s, "/deploy");
        assert_eq!(posted(&mut s).as_deref(), Some("/deploy"));
    }

    #[test]
    fn editing_a_command_that_stopped_working_doesnt_make_it_a_message() {
        for edited in [
            "/deplo hunter2",
            "/deploys hunter2",
            "/de.ploy hunter2",
            "/ hunter2",
            "deploy hunter2",
            "hunter2",
            "so /deploy hunter2",
            "pasted over it",
        ] {
            let mut s = state();
            let available = s.integrations.available[&1].clone();
            write(&mut s, "/deploy hunter2");
            s.send_draft();
            // Its app goes, and the other one stays.
            let commands = available.commands.iter().filter(|c| c.app == 1).cloned().collect();
            hear(&mut s, ServerMsg::Available(Available { commands, ..available }));
            fail(&mut s, 1, "there's no such command here any more");
            write(&mut s, edited);
            press(&mut s, Key::Left);
            s.submit_draft(Some(crate::state::unix_now() + 3600));
            assert_eq!(s.draft.text, edited, "nor later");
            refused(&mut s);
            refused(&mut s);
            write(&mut s, &format!(" {edited} "));
            refused(&mut s);
            write(&mut s, "never mind");
            assert_eq!(posted(&mut s).as_deref(), Some("never mind"), "{edited}");

            // A command that works still runs.
            write(&mut s, "/roll 2d6");
            s.integrations.held = Some(Held::default());
            s.send_draft();
            assert!(s.integrations.running_in(1, 1).is_some_and(|r| r.command == "roll"));
            write(&mut s, "good luck");
            assert_eq!(posted(&mut s).as_deref(), Some("good luck"));
        }
    }

    #[test]
    fn undo_and_paste_cant_get_a_command_posted() {
        let mut rt = Runtime::new(state(), crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        let draw = |rt: &mut Runtime<State>| {
            rt.invalidate();
            rt.frame(0.0);
        };
        let key = |rt: &mut Runtime<State>, key, ctrl| {
            rt.key(KeyEvent { key, mods: Mods { ctrl, cmd: ctrl, ..Mods::default() } });
            draw(rt);
        };
        let paste = |rt: &mut Runtime<State>, text: &str| {
            rt.paste(text);
            draw(rt);
        };
        let letter = |rt: &mut Runtime<State>, c: &str| key(rt, Key::Text(c.into()), true);
        let gone = |rt: &mut Runtime<State>| hear(&mut rt.state, ServerMsg::Available(Available::default()));
        let available = rt.state.integrations.available[&1].clone();
        draw(&mut rt);
        rt.click(COMPOSER);
        draw(&mut rt);

        paste(&mut rt, "/deploy hunter2");
        gone(&mut rt);
        draw(&mut rt);
        letter(&mut rt, "a");
        paste(&mut rt, "hello");
        assert_eq!(rt.state.draft.text, "hello");
        refused(&mut rt.state);
        // Emptied, it's done with: what's written next is a message, and undo can't bring it back.
        letter(&mut rt, "a");
        key(&mut rt, Key::Backspace, false);
        assert_eq!(rt.state.draft.text, "");
        letter(&mut rt, "z");
        assert_eq!(rt.state.draft.text, "");
        paste(&mut rt, "hello");
        assert_eq!(posted(&mut rt.state).as_deref(), Some("hello"));

        // It was replaced before its app went.
        for replaced in ["", "hello"] {
            hear(&mut rt.state, ServerMsg::Available(available.clone()));
            draw(&mut rt);
            paste(&mut rt, "/deploy hunter2");
            letter(&mut rt, "a");
            key(&mut rt, Key::Backspace, false);
            paste(&mut rt, replaced);
            gone(&mut rt);
            draw(&mut rt);
            for _ in 0..3 {
                letter(&mut rt, "z");
            }
            assert_eq!(rt.state.draft.text, replaced);
            rt.state.draft.clear();
        }
        // With the app still there, undo works as ever, and so does the command.
        hear(&mut rt.state, ServerMsg::Available(available));
        draw(&mut rt);
        paste(&mut rt, "/roll 2d6");
        letter(&mut rt, "a");
        key(&mut rt, Key::Backspace, false);
        letter(&mut rt, "z");
        assert_eq!(rt.state.draft.text, "/roll 2d6");
        rt.state.send_draft();
        assert!(rt.state.integrations.running_in(1, 1).is_some());
    }

    #[test]
    fn a_command_goes_with_its_channel() {
        let mut s = state();
        write(&mut s, "/roll 2d6");
        s.integrations.held = Some(Held::default());
        let others = s.servers[0].channels.iter().filter(|c| c.id != 1).cloned().collect();
        hear(&mut s, ServerMsg::ChannelsUpdated(others));
        assert_eq!(s.draft.text, "");
        write(&mut s, "hello");
        assert_eq!(posted(&mut s).as_deref(), Some("hello"));
    }

    #[test]
    fn a_command_is_never_posted_as_a_message_somewhere_else() {
        // Nothing is a command in #rules.
        let mut s = state();
        write(&mut s, "/roll 2d6");
        s.select_text_channel(6);
        refused(&mut s);
        s.select_text_channel(1);
        s.send_draft();
        assert!(s.integrations.running_in(1, 1).is_some());

        // On another server, by going there or by leaving this one.
        for leave in [false, true] {
            let mut s = state();
            let mut other = Server::new(Bookmark { id: 2, ..s.servers[0].bookmark.clone() });
            other.status = Status::Online;
            (other.channels, other.text_channel) = (s.servers[0].channels.clone(), Some(1));
            s.servers.truncate(1);
            s.servers.push(other);
            write(&mut s, "/roll 2d6");
            if leave {
                s.remove_server(1)
            } else {
                s.select(1)
            }
            assert_eq!(s.current().unwrap().bookmark.id, 2);
            refused(&mut s);
        }

        // The connection drops and comes back without the app, with the command running, typed
        // before that, or typed while it was down.
        for (running, before) in [(true, true), (false, true), (false, false)] {
            let mut s = state();
            if before {
                write(&mut s, "/roll 2d6");
            }
            if running {
                s.send_draft();
            }
            let at = &s.servers[0];
            let back = ServerEvent::Connected {
                version: at.protocol,
                session: 1,
                info: at.info.clone().unwrap(),
                roles: at.roles.clone(),
                channels: at.channels.clone(),
                users: at.users.clone(),
                categories: at.categories.clone(),
            };
            s.apply(Event::Server { server: 1, event: ServerEvent::Disconnected { reason: "gone".into() } });
            if !before {
                write(&mut s, "/roll 2d6");
            }
            assert_eq!((posted(&mut s), s.draft.text.as_str()), (None, "/roll 2d6"));
            s.apply(Event::Server { server: 1, event: back });
            refused(&mut s);
        }
    }

    fn drop_connection(s: &mut State) {
        s.apply(Event::Server { server: 1, event: ServerEvent::Disconnected { reason: "gone".into() } });
    }

    fn reconnect(s: &mut State) {
        let back = signed_in(s);
        s.apply(back);
    }

    /// What would connect you to the first server as it is now.
    fn signed_in(s: &State) -> Event {
        let event = crate::reads::tests::signed_in(s, s.servers[0].protocol);
        Event::Server { server: 1, event }
    }

    #[test]
    fn another_identity_gets_nothing_of_a_running_command() {
        let running = || {
            let mut s = state();
            write(&mut s, "/deploy hunter2");
            s.send_draft();
            assert!(s.integrations.running_in(1, 1).is_some());
            s
        };
        let clean = |s: &State| {
            assert!(s.integrations.running_in(1, 1).is_none() && s.integrations.outcome_in(1, 1).is_none());
            assert_eq!(s.draft.text, "");
        };
        // Answered late, while connecting or after, and then the connection drops.
        for late_after in [false, true] {
            let mut s = running();
            let (available, back) = (s.integrations.available[&1].clone(), signed_in(&s));
            s.apply(Event::IdentitySwitched);
            clean(&s);
            if !late_after {
                fail(&mut s, 1, "it didn't answer");
                clean(&s);
            }
            s.apply(back);
            clean(&s);
            if late_after {
                fail(&mut s, 1, "it didn't answer");
                clean(&s);
            }
            // The next one's own command has a number of its own.
            hear(&mut s, ServerMsg::Available(available));
            write(&mut s, "/roll");
            s.send_draft();
            fail(&mut s, 1, "it didn't answer");
            assert!(s.integrations.running_in(1, 1).is_some_and(|r| r.command == "roll"));
            hear(&mut s, ServerMsg::CommandDone { id: 2, posted: true, error: None });
            drop_connection(&mut s);
            clean(&s);
        }
        // Or it drops before anything else.
        let mut s = running();
        s.apply(Event::IdentitySwitched);
        drop_connection(&mut s);
        clean(&s);
        // It had failed already, and was back in the message box.
        let mut s = running();
        fail(&mut s, 1, "it didn't answer");
        assert_eq!(s.draft.text, "/deploy hunter2");
        s.apply(Event::IdentitySwitched);
        clean(&s);
        // Leaving the server does the same, but for the draft.
        let mut s = running();
        s.remove_server(1);
        assert!(s.integrations.running.is_empty());
        let mut s = running();
        fail(&mut s, 1, "it didn't answer");
        s.remove_server(1);
        assert!(s.integrations.outcome.is_none());
    }

    #[test]
    fn another_identity_gets_none_of_what_was_being_typed_or_set_up() {
        // A command still being written, or refused because its app went.
        for (typed, gone) in [("/dep", false), ("/deploy hunter2", false), ("/deploy hunter2", true)] {
            let mut s = state();
            write(&mut s, typed);
            press(&mut s, Key::Down);
            if gone {
                hear(&mut s, ServerMsg::Available(Available::default()));
                refused(&mut s);
                write(&mut s, "deploy hunter2");
            }
            s.apply(Event::IdentitySwitched);
            assert_eq!(s.draft.text, "", "{typed}");
            let ui = &s.integrations;
            assert!(ui.held.is_none() && ui.outcome.is_none() && !ui.dismissed && ui.pick == Default::default());
        }
        // The settings: a form that's being saved, why one was refused, and what's being asked.
        let mut s = editing(Editing::App(Some(2)));
        let (listing, available) = (s.integrations.listing(1).unwrap().clone(), s.integrations.available[&1].clone());
        s.save_integration();
        s.integrations.problem = Some("no".into());
        s.integrations.confirm = Some(Confirm::Delete(SecretFor::App(2)));
        s.apply(Event::IdentitySwitched);
        // What's still on its way from before is dropped too.
        hear(&mut s, ServerMsg::Integrations(listing));
        hear(&mut s, ServerMsg::Available(available));
        done(&mut s, 1, Some("no"), None);
        let ui = &s.integrations;
        assert!(ui.form.is_none() && ui.waiting.is_none() && ui.problem.is_none() && ui.confirm.is_none());
        assert!(ui.listings.is_empty() && ui.available.is_empty());
    }

    /// What the old connection still says comes before the switch is done, or after.
    #[test]
    fn late_listings_and_commands_dont_reach_another_identity() {
        let mut s = state();
        let back = signed_in(&s);
        let (listing, available) = (s.integrations.listing(1).unwrap().clone(), s.integrations.available[&1].clone());
        let late = |s: &mut State| {
            hear(s, ServerMsg::Integrations(listing.clone()));
            hear(s, ServerMsg::Available(available.clone()));
            done(s, 9, None, url());
        };
        let nothing = |s: &State| {
            let ui = &s.integrations;
            ui.listings.is_empty() && ui.available.is_empty() && ui.secrets.is_empty()
        };
        s.integrations.listings.clear();
        s.integrations.available.clear();
        let me = fireside_core::Identity::generate("Next").unwrap();
        s.apply(Event::Identity(fireside_core::IdentitySummary::of(&me, None)));
        late(&mut s);
        assert!(nothing(&s));
        s.apply(Event::IdentitySwitched);
        late(&mut s);
        s.apply(Event::Server { server: 1, event: ServerEvent::Connecting });
        late(&mut s);
        assert!(nothing(&s));
        // Its own connection's do.
        s.apply(back);
        late(&mut s);
        assert!(!nothing(&s));
    }

    #[test]
    fn reconnecting_ends_what_the_old_connection_was_asked() {
        let mut s = state();
        write(&mut s, "/deploy hunter2");
        s.send_draft();
        s.connect(0);
        reconnect(&mut s);
        assert!(s.integrations.running_in(1, 1).is_none());
        assert_eq!(s.draft.text, "/deploy hunter2");
        refused(&mut s);
    }

    /// The settings page in a window, and what's been sent to its server since the last call, less
    /// what's always asked for on connecting. Its second webhook has a URL that hasn't been copied.
    fn window() -> (Runtime<State>, impl FnMut() -> Vec<ClientMsg>) {
        let mut s = crate::offline_state();
        crate::webhook_settings(&mut s);
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 3000.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let sent = move || {
            let all = std::iter::from_fn(|| commands.try_recv().ok());
            all.filter_map(|c| match c {
                // Connecting always asks for these.
                Command::Send {
                    msg: ClientMsg::FetchMembers | ClientMsg::FetchReadState | ClientMsg::FetchHistory { .. },
                    ..
                } => None,
                Command::Send { server: 1, msg } => Some(msg),
                _ => None,
            })
            .collect()
        };
        (rt, sent)
    }

    fn update(rt: &mut Runtime<State>, change: impl FnOnce(&mut State)) {
        rt.update(|s, _| change(s));
        rt.frame(1.0);
    }

    fn click(rt: &mut Runtime<State>, key: &str) {
        assert!(rt.find(key).is_some(), "{key} is shown");
        rt.click(key);
        rt.frame(1.0);
    }

    fn element(rt: &Runtime<State>, key: &str) -> Option<rune::ElementInfo> {
        rt.elements().into_iter().find(|e| e.key.as_deref() == Some(key) && !e.exiting)
    }

    fn off(rt: &Runtime<State>, key: &str) -> bool {
        element(rt, key).unwrap_or_else(|| panic!("{key} is shown")).disabled
    }

    fn says(rt: &Runtime<State>) -> String {
        element(rt, "integrations/problem").and_then(|e| e.text).unwrap_or_default()
    }

    /// The only change in `sent`.
    fn change(sent: Vec<ClientMsg>) -> (u32, IntegrationAction) {
        match sent.as_slice() {
            [ClientMsg::Admin(AdminAction::Integration { id, action })] => (*id, action.clone()),
            other => panic!("{other:?}"),
        }
    }

    const NOT_CONNECTED: &str = "You're not connected to this server right now. You can do this once you are.";

    #[test]
    fn saving_waits_until_youre_connected() {
        for what in [Editing::Webhook(None), Editing::App(None), Editing::Webhook(Some(1))] {
            let (mut rt, mut sent) = window();
            update(&mut rt, |s| {
                s.edit_integration(what, &mut Tx::default());
                s.integration_form().name = TextEdit::new("Pager");
            });
            assert!(!off(&rt, "integrations/save") && says(&rt).is_empty());
            sent();
            update(&mut rt, State::reconnect_current);
            assert!(off(&rt, "integrations/save"));
            assert_eq!(says(&rt), NOT_CONNECTED);
            rt.click("integrations/save");
            click(&mut rt, crate::ui::integrations::NAME);
            rt.key(KeyEvent { key: Key::Enter, mods: Mods::default() });
            update(&mut rt, State::save_integration);
            assert!(sent().is_empty(), "{what:?}");
            assert!(rt.state.integrations.waiting.is_none());
            assert_eq!(rt.state.integration_form().name.text, "Pager");
            assert_eq!(says(&rt), NOT_CONNECTED);

            // Then the same click works, once, and its answer closes the form.
            update(&mut rt, reconnect);
            assert!(matches!(sent().as_slice(), [ClientMsg::FetchIntegrations]));
            assert_eq!(rt.state.integration_form().name.text, "Pager");
            assert_eq!(says(&rt), "");
            click(&mut rt, "integrations/save");
            click(&mut rt, "integrations/save");
            let (id, action) = change(sent());
            let named = match action {
                IntegrationAction::CreateWebhook { name, .. } | IntegrationAction::UpdateWebhook { name, .. } => name,
                IntegrationAction::SaveApp { setup, .. } => setup.name,
                other => panic!("{other:?}"),
            };
            assert_eq!(named, "Pager");
            update(&mut rt, |s| done(s, id, None, None));
            assert!(rt.state.integrations.form.is_none() && says(&rt).is_empty());
        }
    }

    #[test]
    fn enter_in_the_name_saves_only_while_connected() {
        let (mut rt, mut sent) = window();
        update(&mut rt, |s| s.edit_integration(Editing::Webhook(Some(1)), &mut Tx::default()));
        let enter = |rt: &mut Runtime<State>| {
            click(rt, crate::ui::integrations::NAME);
            rt.key(KeyEvent { key: Key::Enter, mods: Mods::default() });
            rt.frame(1.0);
        };
        update(&mut rt, State::reconnect_current);
        enter(&mut rt);
        assert!(sent().is_empty() && rt.state.integrations.waiting.is_none());
        update(&mut rt, reconnect);
        sent();
        enter(&mut rt);
        assert!(matches!(change(sent()).1, IntegrationAction::UpdateWebhook { webhook: 1, .. }));
    }

    #[test]
    fn confirming_waits_until_youre_connected() {
        let of = SecretFor::Webhook(2);
        for (ask, expected) in [
            ("integrations/webhook-2/delete", IntegrationAction::DeleteWebhook { webhook: 2 }),
            ("integrations/webhook-2/renew", IntegrationAction::RegenerateWebhook { webhook: 2 }),
        ] {
            const YES: &str = "integrations/webhook-2/confirm";
            let (mut rt, mut sent) = window();
            click(&mut rt, ask);
            assert!(!off(&rt, YES) && says(&rt).is_empty());
            let asked = rt.state.integrations.confirm;
            sent();
            update(&mut rt, State::reconnect_current);
            assert!(off(&rt, YES));
            assert_eq!(says(&rt), NOT_CONNECTED);
            click(&mut rt, YES);
            update(&mut rt, State::confirm_integration);
            assert!(sent().is_empty(), "{ask}");
            let ui = &rt.state.integrations;
            assert!(ui.waiting.is_none() && ui.confirm == asked && ui.show_secret(1, of).is_some());

            update(&mut rt, reconnect);
            sent();
            assert!(says(&rt).is_empty() && rt.state.integrations.show_secret(1, of).is_some());
            click(&mut rt, YES);
            let (id, action) = change(sent());
            assert_eq!(action, expected);
            update(&mut rt, |s| done(s, id, None, None));
            assert!(rt.state.integrations.confirm.is_none() && says(&rt).is_empty());
        }
    }

    #[test]
    fn a_change_sent_before_reconnecting_may_not_have_been_saved() {
        let (mut rt, mut sent) = window();
        update(&mut rt, |s| {
            s.edit_integration(Editing::Webhook(Some(1)), &mut Tx::default());
            s.save_integration();
        });
        let (id, _) = change(sent());
        update(&mut rt, State::reconnect_current);
        update(&mut rt, |s| done(s, id, None, None));
        assert!(rt.state.integrations.form.is_some(), "an answer from the old connection");
        update(&mut rt, reconnect);
        assert_eq!(says(&rt), "The connection dropped, so that may not have been saved.");
        assert!(matches!(sent().as_slice(), [ClientMsg::FetchIntegrations]), "not sent again");
        assert!(!off(&rt, "integrations/save"));

        // Why one was refused is still said while reconnecting.
        update(&mut rt, State::save_integration);
        let (id, _) = change(sent());
        update(&mut rt, |s| {
            done(s, id, Some("that's a member's name"), None);
            s.reconnect_current();
        });
        assert_eq!(says(&rt), format!("That's a member's name. {NOT_CONNECTED}"));

        // Nor is anything sent once the connection is gone, when the page isn't there to say so.
        update(&mut rt, drop_connection);
        rt.state.save_integration();
        rt.state.integrations.confirm = Some(Confirm::Delete(SecretFor::Webhook(2)));
        rt.state.confirm_integration();
        assert!(sent().is_empty() && rt.state.integrations.confirm.is_some());
        assert_eq!(secrets(&rt.state).0, 1);
    }

    #[test]
    fn nothing_else_is_sent_while_reconnecting() {
        let (mut rt, mut sent) = window();
        // The page, whether it's opened or pressed again.
        update(&mut rt, |s| {
            s.reconnect_current();
            s.open_server_settings(ServerTab::Integrations);
            s.open_server_settings(ServerTab::Overview);
            s.open_server_settings(ServerTab::Integrations);
        });
        assert!(sent().is_empty());
        update(&mut rt, reconnect);
        assert!(matches!(sent().as_slice(), [ClientMsg::FetchIntegrations]));

        // A command, now or later: it stays in the message box, and runs once.
        let available = {
            let mut s = state();
            s.integrations.available.remove(&1).unwrap()
        };
        update(&mut rt, |s| {
            s.close_settings();
            s.select_text_channel(1);
            hear(s, ServerMsg::Available(available.clone()));
            write(s, "/roll 2d6");
            s.reconnect_current();
        });
        sent();
        update(&mut rt, |s| {
            s.send_draft();
            s.submit_draft(Some(crate::state::unix_now() + 3600));
        });
        assert!(sent().is_empty() && rt.state.integrations.running.is_empty());
        assert_eq!(rt.state.draft.text, "/roll 2d6");
        update(&mut rt, |s| {
            reconnect(s);
            hear(s, ServerMsg::Available(available));
        });
        sent();
        update(&mut rt, |s| {
            s.send_draft();
            s.send_draft();
        });
        assert!(matches!(sent().as_slice(), [ClientMsg::RunCommand { command, .. }] if command == "roll"));
    }

    /// The voice channel Lounge.
    const LOUNGE: ChannelId = 3;

    #[test]
    fn a_voice_channels_chat_has_no_commands() {
        let mut s = crate::offline_state();
        crate::voice_chat::scenes::beside_call(&mut s);
        hear(&mut s, ServerMsg::Available(state().integrations.available.remove(&1).unwrap()));
        assert!(s.call_chat_open());
        write(&mut s, "/");
        assert!(offered(&s).is_empty());
        // Not in its narrower box either.
        let mut rt = Runtime::new(s, crate::ui::view, (940.0, 560.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find(COMPOSER).is_some() && rt.find("chat/commands").is_none());
        // It's text there.
        write(&mut rt.state, "/roll 2d6");
        assert_eq!(posted(&mut rt.state).as_deref(), Some("/roll 2d6"));
        assert!(rt.state.integrations.running.is_empty());
        // Back in the text channel they're offered.
        rt.state.select_text_channel(1);
        write(&mut rt.state, "/");
        rt.invalidate();
        rt.frame(1.0);
        assert!(rt.find("chat/commands").is_some());
    }

    /// As the notification settings in its menu do.
    #[test]
    fn choosing_the_server_youre_on_leaves_the_draft_alone() {
        let mut s = state();
        write(&mut s, "/roll 2d6");
        s.choose(0);
        assert!(s.integrations.held.is_none());
        s.choose(1);
        assert!(s.integrations.held.is_some());
    }

    #[test]
    fn a_command_put_away_for_a_voice_channels_chat_is_still_one() {
        let away = |typed: &str| {
            let mut s = state();
            write(&mut s, typed);
            s.select_text_channel(LOUNGE);
            assert_eq!(s.draft.text, "");
            // What's written there has nothing to do with it.
            write(&mut s, "hello");
            assert_eq!(posted(&mut s).as_deref(), Some("hello"));
            s
        };
        // It works once you're back.
        let mut s = away("/roll 2d6");
        s.select_text_channel(1);
        s.send_draft();
        assert!(s.integrations.running_in(1, 1).is_some_and(|r| r.arguments == "2d6"));
        // Its app went meanwhile, or the connection dropped and came back without it.
        let mut s = away("/deploy hunter2");
        hear(&mut s, ServerMsg::Available(Available::default()));
        s.select_text_channel(1);
        refused(&mut s);
        let mut s = away("/deploy hunter2");
        reconnect(&mut s);
        s.select_text_channel(1);
        refused(&mut s);
        // Any other text is a message as ever.
        let mut s = away("good luck");
        hear(&mut s, ServerMsg::Available(Available::default()));
        s.select_text_channel(1);
        assert_eq!(posted(&mut s).as_deref(), Some("good luck"));

        // Another identity doesn't get it, but does get that.
        for (typed, left) in [("/deploy hunter2", ""), ("good luck", "good luck")] {
            let mut s = away(typed);
            s.apply(Event::IdentitySwitched);
            s.select_text_channel(1);
            assert_eq!(s.draft.text, left);
        }
    }

    #[test]
    fn a_form_opened_from_a_voice_channels_chat_starts_on_a_text_channel() {
        for (before, what) in [(7, Editing::Webhook(None)), (2, Editing::App(None))] {
            let mut s = state();
            s.select_text_channel(before);
            s.select_text_channel(LOUNGE);
            s.open_server_settings(ServerTab::Integrations);
            s.edit_integration(what, &mut Tx::default());
            assert_eq!(s.integration_form().channels, [before]);
        }
    }

    #[test]
    fn the_settings_need_the_permission_and_a_new_enough_server() {
        let mut s = state();
        assert!(s.servers[0].can_open_tab(ServerTab::Integrations));
        s.servers[0].protocol = SINCE - 1;
        assert!(!s.servers[0].can_open_tab(ServerTab::Integrations));
        s.servers[0].protocol = SINCE;
        s.servers[0].users.iter_mut().find(|u| u.session == 1).unwrap().roles.clear();
        assert!(!s.servers[0].can_open_tab(ServerTab::Integrations));
    }

    #[test]
    fn replying_to_a_webhook_pings_nobody() {
        let mut s = state();
        s.reply_to(1, 2, &mut Tx::default());
        assert!(!s.current_reply().unwrap().ping);
        s.reply_to(1, 1, &mut Tx::default());
        assert!(s.current_reply().unwrap().ping);
    }
}
