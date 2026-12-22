//! Webhooks and apps, drawn: the server settings page they're set up on, how their messages are
//! marked, and the list of commands over the message box. State is in `integrations.rs`.

use fireside_proto::integration::{
    App, AppSetup, MAX_APPS, MAX_COMMAND_DESCRIPTION, MAX_COMMANDS, MAX_WEBHOOKS, SecretFor, Webhook, author_kind,
};
use fireside_proto::{ChannelId, ImageHash};
use rune::{Color, El, Tx, col, el, icon, row, text};

use super::server::{POPUP_ROW, popup_card};
use super::settings::card;
use super::widgets::{self, Kind, button, dropdown, field, icon_button, input, separator};
use crate::icons;
use crate::integrations::{CommandList, Confirm, Editing, Form};
use crate::schedule;
use crate::state::{Server, State, Status};
use crate::theme::{self, Palette};

/// The form's name field and channel menu.
pub const NAME: &str = "integrations/name";
pub const CHANNEL: &str = "integrations/channel";

/// The name field of the form's command `i`.
pub fn command_key(i: usize) -> String {
    format!("integrations/command-{i}")
}

/// Row `i` of the list of commands.
pub fn option_key(i: usize) -> String {
    format!("chat/command-{i}")
}

// ---------------------------------------------------------------------------------------------
// Messages

/// The picture by a message whose author isn't online: a webhook's or app's own, or initials.
pub fn author_picture(s: &State, server: &Server, uid: &str, name: &str, size: f32, p: &Palette) -> El {
    widgets::picture(s, s.integrations.avatar(server.bookmark.id, uid), name, uid, size, false, p)
}

/// The mark by the name of an author that isn't a person.
pub fn badge(uid: &str, p: &Palette) -> Option<El> {
    let kind = author_kind(uid)?;
    Some(
        el().h(16.0)
            .px(5.0)
            .radius(4.0)
            .center()
            .fill(p.mention)
            .help(format!("Posted by {} {}, not a person", if kind.noun() == "app" { "an" } else { "a" }, kind.noun()))
            .child(text(kind.badge()).font(theme::SECTION).color(p.mention_text).single_line()),
    )
}

/// A name with the author's badge after it, if they have one, cut short to keep it in sight.
pub fn badged(name: El, uid: &str, p: &Palette) -> El {
    match badge(uid, p) {
        Some(badge) => row().w_full().gap(6.0).center_y().child(name.truncate_fade().shrink()).child(badge),
        None => name,
    }
}

// ---------------------------------------------------------------------------------------------
// Commands

/// The commands that fit what's typed, to pick from.
pub fn command_list(list: &CommandList, p: &Palette) -> El {
    let words =
        if list.prefix.is_empty() { "Commands".to_owned() } else { format!("Commands matching /{}", list.prefix) };
    let heading = text(words).font(theme::SECTION).color(p.faint).px(8.0).py(4.0).truncate_fade();
    let mut rows = Vec::new();
    for (i, c) in list.items.iter().enumerate() {
        let picked = i == list.picked;
        let name = c.name.clone();
        rows.push(
            row()
                .key(option_key(i))
                .role("option")
                .label(format!("/{}: {}", c.name, c.description))
                .help(format!("/{}: {} ({})", c.name, c.description, c.app_name))
                .w_full()
                .h(POPUP_ROW)
                .px(8.0)
                .gap(10.0)
                .center_y()
                .radius(6.0)
                .fill(if picked { p.selected } else { Color::TRANSPARENT })
                .hover_fill(if picked { p.selected } else { p.hover })
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .child(text(format!("/{}", c.name)).font(theme::BODY_STRONG).color(p.text).truncate_fade())
                        .child(text(c.description.clone()).font(theme::LABEL).color(p.muted).truncate_fade()),
                )
                .child(text(c.app_name.clone()).font(theme::LABEL).color(p.faint).max_w(110.0).truncate_fade().shrink())
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.accept_command(&name);
                    tx.focus(super::emoji_picker::COMPOSER, false);
                }),
        );
    }
    // As wide as the message box is in the smallest window.
    popup_card("chat/commands", "Commands", heading, rows, p).w(352.0)
}

/// How the last command went, over the message box: still running, or what became of it.
pub fn status(s: &State, server: &Server, p: &Palette) -> Option<El> {
    let (id, channel) = (server.bookmark.id, server.text_channel?);
    let line = |words: String, color: Color| {
        row()
            .key("chat/command-status")
            .role("status")
            .label(words.clone())
            .w_full()
            .px(16.0)
            .pb(6.0)
            .gap(8.0)
            .center_y()
            .child(text(words).font(theme::LABEL).color(color).grow(1.0).shrink().wrap_anywhere())
    };
    if let Some(running) = s.integrations.running_in(id, channel) {
        return Some(line(format!("Running /{}\u{2026}", running.command), p.muted));
    }
    let outcome = s.integrations.outcome_in(id, channel)?;
    let close = icon_button("chat/command-status/close", &icons::CLOSE, "Dismiss", p.muted, p)
        .size(22.0, 22.0)
        .on_press(|s: &mut State| s.dismiss_outcome());
    Some(line(outcome.text.clone(), if outcome.failed { p.warn } else { p.muted }).child(close))
}

// ---------------------------------------------------------------------------------------------
// Server settings

/// Server settings → Webhooks and apps (needs Manage webhooks).
pub fn settings(s: &State, p: &Palette) -> El {
    let Some(server) = s.current() else { return col() };
    let Some(list) = s.integrations.listing(server.bookmark.id) else {
        return card(p).child(text("Loading\u{2026}").font(theme::BODY).color(p.faint));
    };
    let form = s.integrations.form.as_ref().filter(|f| f.server == server.bookmark.id);
    let busy = form.is_some() || s.integrations.waiting.is_some();

    let mut webhooks = card(p).child(section(
        Section {
            title: "Webhooks",
            about: "A webhook lets a program post in one channel by sending a message to its secret URL.",
            used: list.webhooks.len(),
            most: MAX_WEBHOOKS,
            add: ("integrations/new-webhook", "New webhook", Editing::Webhook(None)),
            busy: busy || !list.webhooks_available,
        },
        p,
    ));
    if !list.webhooks_available {
        webhooks = webhooks.child(warning(
            "Webhook URLs don't work yet, because this server's website is off. Whoever runs the server can turn it \
             on under [web] in config.toml.",
            p,
        ));
    }
    webhooks = webhooks.child(separator(p));
    if let Some(form) = form.filter(|f| f.what == Editing::Webhook(None)) {
        webhooks = webhooks.child(editor(s, server, form, p));
    }
    let mut rows = col().w_full().gap(4.0);
    if list.webhooks.is_empty() {
        rows = rows.child(text("No webhooks yet.").font(theme::BODY).color(p.faint).py(8.0));
    }
    for w in &list.webhooks {
        rows = rows.child(match form.filter(|f| f.what == Editing::Webhook(Some(w.id))) {
            Some(form) => editor(s, server, form, p),
            None => webhook_row(s, server, w, p),
        });
    }

    let mut apps = card(p).child(section(
        Section {
            title: "Apps",
            about: "An app adds slash commands. When someone runs one, this server asks the app's address and posts \
                    the answer. The app learns who ran it, where, and what they typed after it, and nothing else.",
            used: list.apps.len(),
            most: MAX_APPS,
            add: ("integrations/new-app", "New app", Editing::App(None)),
            busy,
        },
        p,
    ));
    if !list.commands_available {
        apps = apps.child(warning(
            "Commands don't work, because whoever runs this server has turned apps off under [apps] in config.toml.",
            p,
        ));
    }
    apps = apps.child(separator(p));
    if let Some(form) = form.filter(|f| f.what == Editing::App(None)) {
        apps = apps.child(editor(s, server, form, p));
    }
    let mut app_rows = col().w_full().gap(4.0);
    if list.apps.is_empty() {
        app_rows = app_rows.child(text("No apps yet.").font(theme::BODY).color(p.faint).py(8.0));
    }
    for a in &list.apps {
        app_rows = app_rows.child(match form.filter(|f| f.what == Editing::App(Some(a.id))) {
            Some(form) => editor(s, server, form, p),
            None => app_row(s, server, a, p),
        });
    }

    let mut page = col().w_full().gap(16.0);
    // What a form was refused for is in the form.
    if form.is_none() {
        page = page.children(problem(s, server, p));
    }
    page.child(webhooks.child(rows)).child(apps.child(app_rows))
}

/// Why nothing can be saved or confirmed right now, if it can't.
fn offline(server: &Server) -> Option<&'static str> {
    (server.status != Status::Online)
        .then_some("You're not connected to this server right now. You can do this once you are.")
}

/// Why the last change was refused, and why the one being made can't be sent yet.
fn problem(s: &State, server: &Server, p: &Palette) -> Option<El> {
    let ui = &s.integrations;
    let refused = ui.problem.as_deref().map(sentence);
    let offline = offline(server).filter(|_| ui.form.is_some() || ui.confirm.is_some()).map(str::to_owned);
    let words: Vec<String> = refused.into_iter().chain(offline).collect();
    (!words.is_empty()).then(|| warning(&words.join(" "), p).key("integrations/problem"))
}

struct Section {
    title: &'static str,
    about: &'static str,
    used: usize,
    most: usize,
    /// The button's key and words, and what it starts.
    add: (&'static str, &'static str, Editing),
    /// Nothing can be added now.
    busy: bool,
}

fn section(about: Section, p: &Palette) -> El {
    let (key, words, what) = about.add;
    row()
        .w_full()
        .gap(16.0)
        .center_y()
        .child(
            col().grow(1.0).shrink().gap(6.0).child(text(about.title).font(theme::TITLE).color(p.text)).child(
                text(format!("{} {} of {} used.", about.about, about.used, about.most))
                    .font(theme::LABEL)
                    .color(p.faint)
                    .wrap(),
            ),
        )
        .child(
            off_if(about.busy || about.used >= about.most, button(key, words, Kind::Primary, p))
                .on_press(move |s: &mut State, tx: &mut Tx| s.edit_integration(what, tx)),
        )
}

/// Greyed out, and not to be pressed, while `off`.
fn off_if(off: bool, control: El) -> El {
    if off { control.disabled(true).dim(0.45) } else { control }
}

fn warning(words: &str, p: &Palette) -> El {
    text(words.to_owned()).font(theme::LABEL).color(p.warn).w_full().wrap()
}

/// The server's reasons are parts of sentences.
fn sentence(why: &str) -> String {
    let mut chars = why.chars();
    let first: String = chars.next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
    format!("{first}{}{}", chars.as_str(), if why.ends_with(['.', '?', '!']) { "" } else { "." })
}

fn channel_name(server: &Server, id: ChannelId) -> String {
    server.channel(id).map_or_else(|| "a deleted channel".to_owned(), |c| format!("#{}", c.name))
}

fn webhook_row(s: &State, server: &Server, w: &Webhook, p: &Palette) -> El {
    let used = match w.last_used {
        Some(at) => format!("Last used {}", schedule::describe(&schedule::local(at), &schedule::now())),
        None => "Never used".to_owned(),
    };
    let about = vec![format!("{} \u{b7} by {}", channel_name(server, w.channel), w.owner_nickname), used];
    item(s, SecretFor::Webhook(w.id), &w.name, w.avatar, about, w.paused.as_deref(), p)
}

fn app_row(s: &State, server: &Server, a: &App, p: &Palette) -> El {
    let AppSetup { name, avatar, endpoint, channels, commands } = &a.setup;
    let names = |list: Vec<String>| list.join(", ");
    let about = vec![
        names(commands.iter().map(|c| format!("/{}", c.name)).collect()),
        format!(
            "{} \u{b7} by {}",
            names(channels.iter().map(|c| channel_name(server, *c)).collect()),
            a.owner_nickname
        ),
        endpoint.clone(),
    ];
    item(s, SecretFor::App(a.id), name, *avatar, about, a.paused.as_deref(), p)
}

/// One webhook or app, with what can be done to it, and under it whatever that's asking or has
/// just made.
fn item(
    s: &State,
    of: SecretFor,
    name: &str,
    avatar: Option<ImageHash>,
    about: Vec<String>,
    paused: Option<&str>,
    p: &Palette,
) -> El {
    let (key, uid, what, renew, renew_words) = match of {
        SecretFor::Webhook(id) => {
            let uid = fireside_proto::integration::AuthorKind::Webhook.uid(id);
            (format!("integrations/webhook-{id}"), uid, Editing::Webhook(Some(id)), "New URL", "webhook")
        }
        SecretFor::App(id) => {
            let uid = fireside_proto::integration::AuthorKind::App.uid(id);
            (format!("integrations/app-{id}"), uid, Editing::App(Some(id)), "New signing secret", "app")
        }
    };
    let busy = s.integrations.waiting.is_some() || s.integrations.form.is_some();
    let mut words = col()
        .grow(1.0)
        .shrink()
        .gap(2.0)
        .child(text(name.to_owned()).font(theme::BODY_STRONG).color(p.text).truncate_fade());
    for line in about {
        words = words.child(text(line.clone()).font(theme::LABEL).color(p.muted).truncate_fade().help(line));
    }
    if let Some(why) = paused {
        let again = match of {
            SecretFor::Webhook(_) => "Give it a new URL to take it over.",
            SecretFor::App(_) => "Save it to take it over.",
        };
        words = words.child(warning(&format!("Paused: {why}. {again}"), p));
    }
    let ask = |confirm| move |s: &mut State| s.integrations.confirm = Some(confirm);
    let line = row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(widgets::picture(s, avatar, name, &uid, 36.0, false, p))
        .child(words)
        .child(
            off_if(busy, row())
                .child(
                    icon_button(&format!("{key}/edit"), &icons::EDIT, "Edit", p.muted, p)
                        .disabled(busy)
                        .on_press(move |s: &mut State, tx: &mut Tx| s.edit_integration(what, tx)),
                )
                .child(
                    icon_button(&format!("{key}/renew"), &icons::KEY, renew, p.muted, p)
                        .disabled(busy)
                        .on_press(ask(Confirm::Renew(of))),
                )
                .child(
                    icon_button(&format!("{key}/delete"), &icons::TRASH, "Delete", p.danger, p)
                        .disabled(busy)
                        .on_press(ask(Confirm::Delete(of))),
                ),
        );
    let mut out = col().key(key.clone()).w_full().px(8.0).py(8.0).gap(10.0).radius(8.0).hover_fill(p.hover).child(line);
    if let Some(server) = s.current().map(|sv| sv.bookmark.id)
        && let Some(secret) = s.integrations.show_secret(server, of)
    {
        out = out.child(new_secret(&key, server, of, &secret.0, p));
    }
    let question = match s.integrations.confirm {
        Some(Confirm::Renew(which)) if which == of => {
            let old = if renew_words == "app" {
                "The old signing secret stops being used at once, so the app has to be given the new one."
            } else {
                "The old URL stops working at once, so whatever posts to it has to be given the new one."
            };
            Some((format!("{old} You become its owner."), renew, Kind::Primary))
        }
        Some(Confirm::Delete(which)) if which == of => Some((
            format!("Delete this {renew_words}? It stops working at once. What it posted stays."),
            "Delete",
            Kind::Danger,
        )),
        _ => None,
    };
    if let Some((words, yes, kind)) = question {
        out = out.child(
            col().w_full().gap(10.0).child(text(words).font(theme::LABEL).color(p.text).w_full().wrap()).child(
                row()
                    .gap(8.0)
                    .child(match s.current().and_then(offline) {
                        // What the page says about it may be scrolled away.
                        Some(why) => off_if(true, button(&format!("{key}/confirm"), yes, kind, p)).help(why),
                        None => button(&format!("{key}/confirm"), yes, kind, p)
                            .on_press(|s: &mut State| s.confirm_integration()),
                    })
                    .child(
                        button(&format!("{key}/keep"), "Cancel", Kind::Ghost, p)
                            .on_press(|s: &mut State| s.integrations.confirm = None),
                    ),
            ),
        );
    }
    out
}

/// A secret that was just made, to copy while it's here.
fn new_secret(key: &str, server: u64, of: SecretFor, secret: &str, p: &Palette) -> El {
    let (words, copy) = match of {
        SecretFor::Webhook(_) => {
            ("Copy the URL now: it isn't shown again. Anyone who has it can post as this webhook.", "Copy URL")
        }
        SecretFor::App(_) => (
            "Copy the signing secret now: it isn't shown again. The app checks requests with it, to know they're from \
             this server.",
            "Copy secret",
        ),
    };
    let copied = secret.to_owned();
    col()
        .key(format!("{key}/secret"))
        .w_full()
        .padding(12.0)
        .gap(10.0)
        .radius(8.0)
        .fill(p.chrome)
        .border(1.0, p.accent)
        .child(text(words).font(theme::LABEL).color(p.text).w_full().wrap())
        .child(text(secret.to_owned()).font(theme::MONO).color(p.muted).w_full().wrap_anywhere().selectable(true))
        .child(
            row()
                .gap(8.0)
                .child(
                    button(&format!("{key}/copy"), copy, Kind::Primary, p)
                        .on_press(move |_: &mut State, tx: &mut Tx| tx.copy(copied.clone())),
                )
                .child(
                    button(&format!("{key}/done"), "Done", Kind::Ghost, p)
                        .on_press(move |s: &mut State| s.integrations.drop_secret(server, of)),
                ),
        )
}

/// A webhook or app being set up.
fn editor(s: &State, server: &Server, form: &Form, p: &Palette) -> El {
    let (is_app, new) = match form.what {
        Editing::Webhook(id) => (false, id.is_none()),
        Editing::App(id) => (true, id.is_none()),
    };
    let picture = row()
        .gap(12.0)
        .center_y()
        .child(widgets::picture(s, form.avatar, &form.name.text, &form.name.text, 56.0, false, p))
        .child(
            button("integrations/avatar", "Upload picture", Kind::Secondary, p)
                .on_press(|s: &mut State, tx: &mut Tx| s.pick_integration_avatar(tx)),
        )
        .child(
            off_if(form.avatar.is_none(), button("integrations/avatar-clear", "Remove", Kind::Ghost, p))
                .on_press(|s: &mut State| s.integration_form().avatar = None),
        );
    let name = input(&form.name, NAME, "Name", if is_app { "Deploy bot" } else { "Build alerts" }, p)
        .single_line()
        .on_edit(|s: &mut State| &mut s.integration_form().name)
        .on_submit(|s: &mut State, _: &mut Tx| s.save_integration())
        .on_escape(|s: &mut State, _: &mut Tx| s.cancel_integration());
    let mut out = col()
        .key("integrations/editor")
        .w_full()
        .padding(14.0)
        .gap(16.0)
        .radius(10.0)
        .fill(p.bg)
        .border(1.0, p.separator)
        .child(picture)
        .child(field("Name", Some("Shown on its messages. It can't be a member's or a role's name."), name, p));
    if is_app {
        out = app_fields(server, form, out, p);
    } else {
        let channel = form.channels.first().map_or("Pick a channel".to_owned(), |c| channel_name(server, *c));
        let hint = if new { None } else { Some("A webhook stays in its channel. Make another to post elsewhere.") };
        let menu = dropdown(CHANNEL, &channel, p);
        let menu = if new {
            menu.on_press(|s: &mut State, tx: &mut Tx| s.webhook_channel_menu(tx))
        } else {
            menu.disabled(true).dim(0.5)
        };
        out = out.child(field("Channel", hint, menu, p));
    }
    out = out.children(problem(s, server, p));
    let save = match (new, is_app) {
        (true, false) => "Create webhook",
        (true, true) => "Create app",
        _ => "Save changes",
    };
    out.child(
        row()
            .gap(8.0)
            .child(
                off_if(
                    s.integrations.waiting.is_some() || offline(server).is_some(),
                    button("integrations/save", save, Kind::Primary, p),
                )
                .on_press(|s: &mut State| s.save_integration()),
            )
            .child(
                button("integrations/cancel", "Cancel", Kind::Ghost, p)
                    .on_press(|s: &mut State| s.cancel_integration()),
            ),
    )
}

fn app_fields(server: &Server, form: &Form, out: El, p: &Palette) -> El {
    let endpoint = input(&form.endpoint, "integrations/endpoint", "Address", "https://bot.example/fireside", p)
        .single_line()
        .on_edit(|s: &mut State| &mut s.integration_form().endpoint);

    let mut channels = row().w_full().flex_wrap().gap(6.0);
    for c in server.text_channels() {
        let (id, on) = (c.id, form.channels.contains(&c.id));
        channels = channels.child(
            row()
                .key(format!("integrations/channel-{id}"))
                .role("checkbox")
                .label(format!("#{}", c.name))
                .h(28.0)
                .max_w_full()
                .px(10.0)
                .gap(4.0)
                .center_y()
                .radius(14.0)
                .fill(if on { p.mention } else { p.chrome })
                .border(1.0, if on { p.accent } else { p.separator })
                .hover_fill(if on { p.mention } else { p.hover })
                .child(icon(if on { &icons::CHECK } else { &icons::HASH }, 14.0).color(p.muted))
                .child(
                    text(c.name.clone())
                        .font(theme::LABEL)
                        .color(if on { p.text } else { p.muted })
                        .truncate_fade()
                        .shrink(),
                )
                .on_press(move |s: &mut State| s.toggle_app_channel(id)),
        );
    }

    let mut commands = col().w_full().gap(8.0);
    for (i, (name, description)) in form.commands.iter().enumerate() {
        commands = commands.child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    el().w(140.0).child(
                        input(name, &command_key(i), "Command", "/deploy", p)
                            .single_line()
                            .on_edit(move |s: &mut State| &mut s.integration_form().commands[i].0),
                    ),
                )
                .child(
                    el().grow(1.0).shrink().child(
                        input(
                            description,
                            &format!("integrations/command-{i}/about"),
                            "What it does",
                            "What it does",
                            p,
                        )
                        .single_line()
                        .on_edit(move |s: &mut State| &mut s.integration_form().commands[i].1),
                    ),
                )
                .child(
                    icon_button(&format!("integrations/command-{i}/remove"), &icons::CLOSE, "Remove", p.muted, p)
                        .on_press(move |s: &mut State| drop(s.integration_form().commands.remove(i))),
                ),
        );
    }
    commands = commands.child(
        row().child(
            off_if(
                form.commands.len() >= MAX_COMMANDS,
                button("integrations/command-add", "Add command", Kind::Secondary, p),
            )
            .on_press(|s: &mut State, tx: &mut Tx| s.add_app_command(tx)),
        ),
    );
    let about = format!(
        "Letters, digits, - and _, and up to {MAX_COMMAND_DESCRIPTION} characters on what it does. Up to \
         {MAX_COMMANDS} commands."
    );
    out.child(field(
        "Address",
        Some("Where this server sends a signed request each time a command runs. It has to be https and on the public internet."),
        endpoint,
        p,
    ))
    .child(field("Channels", Some("Where its commands work."), channels, p))
    .child(field("Commands", Some(&about), commands, p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_read_as_sentences() {
        assert_eq!(sentence("that webhook is gone"), "That webhook is gone.");
        assert_eq!(sentence(""), ".");
    }

    /// Everything on the page stays inside it, at the narrowest the window gets.
    #[test]
    fn the_page_fits_a_narrow_window() {
        type Scene = (fn(&mut State), &'static [&'static str]);
        let scenes: [Scene; 3] = [
            (
                crate::webhook_settings,
                &[
                    "integrations/new-webhook",
                    "integrations/webhook-2/delete",
                    "integrations/webhook-2/copy",
                    "integrations/webhook-2/secret",
                    "integrations/webhook-3/delete",
                    "integrations/new-app",
                    "integrations/app-2/delete",
                ],
            ),
            (crate::webhook_new, &[NAME, CHANNEL, "integrations/problem", "integrations/save"]),
            (
                crate::app_edit,
                &[
                    NAME,
                    "integrations/endpoint",
                    "integrations/channel-7",
                    "integrations/command-1/about",
                    "integrations/command-1/remove",
                    "integrations/command-add",
                    "integrations/save",
                ],
            ),
        ];
        const W: f32 = 484.0;
        for (scene, keys) in scenes {
            let mut s = crate::offline_state();
            scene(&mut s);
            let view = |s: &State, _: &mut rune::Cx<State>| col().w_full().child(settings(s, &theme::palette()));
            let mut rt = rune::Runtime::new(s, view, (W, 2400.0), rune::Env::new(true, 1.0));
            rt.frame(0.0);
            for key in keys {
                let [x, _, w, h] = rt.presented(key).unwrap_or_else(|| panic!("no {key}")).0;
                assert!(x >= 18.0 && x + w <= W - 18.0 && w >= 28.0 && h >= 14.0, "{key}: {x} + {w}, {h} high");
            }
        }
    }
}
