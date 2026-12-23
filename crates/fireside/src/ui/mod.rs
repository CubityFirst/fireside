//! The window: app-drawn title bar on top, then server rail | page.

mod add;
mod attachments;
mod audit;
pub(crate) mod automod;
mod bans;
pub mod call;
mod call_stats;
mod channel_dialog;
mod channel_links;
mod channel_perms;
pub(crate) mod cropper;
pub mod custom_emoji;
mod dms;
pub(crate) mod embeds;
pub mod emoji;
pub mod emoji_picker;
pub mod gif_picker;
pub mod integrations;
mod leave_dialog;
mod live;
pub mod markdown;
mod members;
mod mentions;
mod names;
mod notifications;
mod owner;
mod pins;
#[cfg(target_os = "linux")]
pub mod popup;
mod profile_card;
mod profile_edit;
mod reactions;
mod recovery;
mod reply;
mod role_icon;
mod roles;
pub mod rows;
mod schedule;
#[cfg(not(target_arch = "wasm32"))]
mod screen_share;
#[cfg(target_arch = "wasm32")]
#[path = "screen_share_web.rs"]
mod screen_share;
mod search;
mod server;
mod server_settings;
mod settings;
mod settings_privacy;
mod sign_in;
mod slow_mode;
pub mod soundboard;
mod timeouts;
mod timestamp;
mod voice_chat;
pub mod voice_messages;
mod waiting;
mod welcome;
mod widgets;

pub use widgets::{date, sentence};

use crate::VERSION as CURRENT_VERSION;
use fireside_core::UpdateEvent;
use fireside_proto::ChannelId;
use rune::{Color, Cx, El, SurfaceFit, Tx, col, el, icon, row, spacer, text};

use crate::icons;
use crate::state::{Page, ServerTab, State, Status, UserTab};
use crate::theme::{self, Palette, palette};
use widgets::{Kind, button};

/// Height of the app-drawn title bar. The window's own minimize/maximize/close buttons are
/// drawn over its right end at this height.
pub const TITLEBAR_HEIGHT: f32 = 36.0;

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let window = window(s, cx);
    // Over whatever is on screen, dialogs included.
    #[cfg(target_os = "linux")]
    let window = window.children(popup::overlay(s, &palette()));
    window
}

fn window(s: &State, cx: &mut Cx<State>) -> El {
    // Pictures drawn from here on are the ones on screen, which aren't let go of.
    s.images.begin_view();
    s.attach.begin_view();
    s.rows.begin_view(cx.system_text_scale());
    #[cfg(target_arch = "wasm32")]
    fireside_core::video::set_shows_canvas(cx.renderer_kind().is_gpu());
    let p = palette();
    cx.caption_color(p.muted);
    let insets = cx.chrome_insets();
    // A browser's first visit asks for a name before anything else.
    if let Some(w) = &s.welcome {
        return col()
            .w_full()
            .h_full()
            .fill(p.bg)
            .child(titlebar(s, insets.leading, insets.trailing, &p))
            .child(welcome::page(w, &p).grow(1.0).shrink());
    }
    // A stream watched full screen takes the whole window.
    if let Some(stage) = call::theater(s, cx.window_size().0, insets.trailing, &p) {
        return stage;
    }
    crate::notify::wake(s, cx);
    crate::timeouts::wake(s, cx);
    let page = match s.page {
        Page::Server if s.current().is_some() => {
            slow_mode::wake(s, cx);
            crate::typing::wake(s, cx);
            crate::reconnect::wake(s, cx);
            flash_wake(s, cx);
            schedule::wake(s, cx);
            server::page(s, cx.window_size(), &p)
        }
        Page::Server | Page::Add => add::page(s, &p),
        Page::UserSettings(tab) => settings::page(s, tab, cx.window_size().0, &p),
        Page::ServerSettings(tab) => server_settings::page(s, tab, &p),
        Page::CallStats => call_stats::page(s, cx.window_size().0, &p),
        Page::Dms => {
            flash_wake(s, cx);
            dms::page(s, cx.window_size().0, &p)
        }
    };
    let mut body = col().grow(1.0).shrink().h_full();
    if let Some(err) = &s.error {
        body = body.child(error_bar("error", err, |s| s.error = None, &p));
    }
    // Why the server refused a change to its settings, in view however far down the page is.
    if let (Page::ServerSettings(_), Some(form)) = (s.page, &s.server_form) {
        if let Some(notice) = &form.notice {
            body = body.child(error_bar("server-settings/notice", notice, |s| s.form_mut().notice = None, &p));
        }
        if let Some(lost) = &form.lost_edits {
            body = body.child(error_bar("server-settings/lost-edits", lost, |s| s.form_mut().lost_edits = None, &p));
        }
    }
    // The page gets what the error bar leaves, so its bottom stays on screen.
    body = body.child(col().w_full().grow(1.0).shrink().child(page));
    col()
        .w_full()
        .h_full()
        .fill(p.bg)
        .child(titlebar(s, insets.leading, insets.trailing, &p))
        .child(row().w_full().grow(1.0).shrink().child(rail(s, &p)).child(body))
        .children(profile_card::overlay(s, &p))
        .children(role_icon::picker(s, &p))
        .children(channel_dialog::overlay(s, cx.window_size().1, &p))
        .children(bans::overlay(s, cx.window_size().1, &p))
        .children(leave_dialog::overlay(s, &p))
        .children(recovery::overlay(s, &p))
        .children(cropper::overlay(s, &p))
        .children(attachments::viewer(s, cx.window_size(), &p))
        .children(screen_share::picker(s, cx.window_size(), &p))
        .children(call::camera_picker(s, &p))
        .children(soundboard::overlay(s, &p))
        .children(waiting::overlay(s, &p))
        .on_window_focus(|s: &mut State, focused, _: &mut Tx| s.window_focus(focused))
}

/// Rebuilds the view when the highlight on a message you jumped to runs out.
fn flash_wake(s: &State, cx: &mut Cx<State>) {
    if let Some((_, until)) = s.replies.flash
        && until > crate::slow_mode::now_ms()
    {
        cx.wake_at_unix(until);
    }
}

fn status_color(status: &Status, p: &Palette) -> Color {
    match status {
        Status::Online => p.live,
        Status::Connecting => p.warn,
        Status::Offline => p.faint,
        Status::Failed(_) => p.danger,
    }
}

// ---------------------------------------------------------------------------------------------
// Title bar

fn titlebar(s: &State, leading: f32, trailing: f32, p: &Palette) -> El {
    let mut bar = row()
        .key("titlebar")
        .w_full()
        .h(TITLEBAR_HEIGHT)
        .pl(leading.max(14.0))
        .pr(trailing + 8.0)
        .gap(4.0)
        .center_y()
        .fill(p.chrome)
        .window_drag()
        .child(el().size(10.0, 10.0).radius(5.0).fill(p.accent))
        .child(el().px(6.0).child(text("Fireside").font(theme::LABEL).color(p.muted).single_line()));
    if let Some(label) = &s.label {
        bar = bar.child(
            el().h(20.0)
                .px(8.0)
                .center()
                .radius(5.0)
                .fill(p.hover)
                .shrink()
                .child(text(label.clone()).font(theme::LABEL).color(p.accent).single_line()),
        );
    }
    let crumbs = breadcrumbs(s);
    let last = crumbs.len().saturating_sub(1);
    for (i, (label, go)) in crumbs.into_iter().enumerate() {
        let current = i == last;
        let label = text(label).font(theme::LABEL).color(if current { p.text } else { p.muted }).single_line();
        // Everything but the page you're on takes you there.
        let crumb = match go {
            Some(go) if !current => el()
                .key(format!("titlebar/crumb-{i}"))
                .role("link")
                .h(24.0)
                .px(6.0)
                .center()
                .radius(6.0)
                .hover_fill(p.hover)
                .no_window_drag()
                .shrink()
                .child(label)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    go.open(s);
                }),
            _ => el().h(24.0).px(6.0).center().shrink().child(label),
        };
        bar = bar.child(text("/").font(theme::LABEL).color(p.faint)).child(crumb);
    }
    bar = bar.child(spacer());
    let update = match &s.update {
        Some(UpdateEvent::Installed { version }) => {
            Some(format!("Fireside {version} is installed. Restart to use it."))
        }
        Some(UpdateEvent::Available { version, .. }) => Some(format!("Fireside {version} is available")),
        _ => None,
    };
    if let Some(help) = update {
        bar = bar.child(
            el().key("titlebar/update")
                .role("button")
                .label(help.clone())
                .help(help)
                .h(26.0)
                .px(8.0)
                .gap(6.0)
                .center()
                .radius(6.0)
                .hover_fill(p.hover)
                .no_window_drag()
                .child(
                    row()
                        .gap(6.0)
                        .center_y()
                        .child(icon(&icons::DOWNLOAD, 16.0).color(p.live))
                        .child(text("Update").font(theme::LABEL).color(p.live)),
                )
                .on_press(|s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    s.open_user_settings(UserTab::Updates)
                }),
        );
    }
    bar
}

/// Where a breadcrumb leads.
#[derive(Clone, Copy)]
enum Crumb {
    /// A server's page (by index), optionally on one of its text channels.
    Server(usize, Option<ChannelId>),
    UserSettings,
    ServerSettings,
    Dms,
}

impl Crumb {
    fn open(self, s: &mut State) {
        match self {
            Crumb::Server(index, channel) => {
                s.select(index);
                if let Some(channel) = channel {
                    s.select_text_channel(channel);
                }
            }
            Crumb::UserSettings => s.open_user_settings(UserTab::Profile),
            Crumb::ServerSettings => {
                let tab = s.current().map_or(ServerTab::Local, |sv| sv.default_settings_tab());
                s.open_server_settings(tab);
            }
            Crumb::Dms => s.open_dms(),
        }
    }
}

/// Where you are, after "Fireside": server / channel / page, each with where clicking it goes.
fn breadcrumbs(s: &State) -> Vec<(String, Option<Crumb>)> {
    // Nowhere yet: the first-visit name prompt covers every page.
    if s.welcome.is_some() {
        return Vec::new();
    }
    // The server and text channel you're looking at.
    let here = |s: &State| -> Vec<(String, Option<Crumb>)> {
        let (Some(index), Some(server)) = (s.selected, s.current()) else { return Vec::new() };
        let mut crumbs = vec![(server.bookmark.name.clone(), Some(Crumb::Server(index, None)))];
        if let Some(channel) = server.text_channel.and_then(|id| server.channel(id)) {
            crumbs.push((crate::voice_chat::name(channel), Some(Crumb::Server(index, Some(channel.id)))));
        }
        crumbs
    };
    let page = |label: &str| (label.to_owned(), None);
    match s.page {
        Page::Server => here(s),
        Page::Add => vec![page("Join a server")],
        Page::UserSettings(tab) => {
            let mut crumbs = here(s);
            crumbs.push(("Settings".to_owned(), Some(Crumb::UserSettings)));
            crumbs.push(page(match tab {
                UserTab::Profile => "Profile",
                UserTab::Identity => "Identity",
                UserTab::Voice => "Voice",
                UserTab::Keybinds => "Keybinds",
                UserTab::Updates => "Updates",
                UserTab::Privacy => "Privacy",
            }));
            crumbs
        }
        Page::ServerSettings(tab) => {
            let mut crumbs = Vec::new();
            if let (Some(index), Some(server)) = (s.selected, s.current()) {
                crumbs.push((server.bookmark.name.clone(), Some(Crumb::Server(index, None))));
            }
            crumbs.push(("Server settings".to_owned(), Some(Crumb::ServerSettings)));
            crumbs.push(page(match s.current().map_or(tab, |sv| sv.shown_tab(tab)) {
                ServerTab::Overview => "Overview",
                ServerTab::Channels => "Channels",
                ServerTab::Emoji => "Emoji",
                ServerTab::Soundboard => "Soundboard",
                ServerTab::Integrations => "Webhooks and apps",
                ServerTab::Roles => "Roles",
                ServerTab::Members => "Members",
                ServerTab::Bans => "Bans",
                ServerTab::Audit => "Audit log",
                ServerTab::Automod => "AutoMod",
                ServerTab::Notifications => "Notifications",
                ServerTab::Local => "This device",
            }));
            crumbs
        }
        // Stats are about the voice call, so name its server and channel.
        Page::CallStats => {
            let mut crumbs = Vec::new();
            if let Some(server) = s.voice_server()
                && let Some(index) = s.servers.iter().position(|sv| sv.bookmark.id == server.bookmark.id)
            {
                crumbs.push((server.bookmark.name.clone(), Some(Crumb::Server(index, None))));
                if let Some(channel) = server.my_voice_channel().and_then(|id| server.channel(id)) {
                    crumbs.push((channel.name.clone(), Some(Crumb::Server(index, None))));
                }
            }
            crumbs.push(page("Call stats"));
            crumbs
        }
        Page::Dms => {
            let mut crumbs = vec![("Direct messages".to_owned(), Some(Crumb::Dms))];
            if let Some(c) = s.dms.current() {
                crumbs.push((c.contact.nickname.clone(), None));
            }
            crumbs
        }
    }
}

fn error_bar(key: &str, message: &str, dismiss: fn(&mut State), p: &Palette) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .px(16.0)
        .py(8.0)
        .gap(12.0)
        .center_y()
        .fill(rune::oklcha(0.65, 0.20, 25.0, 0.16))
        .child(text(message.to_owned()).font(theme::LABEL).color(p.text).grow(1.0).shrink().wrap())
        .child(button(&format!("{key}/dismiss"), "Dismiss", Kind::Ghost, p).on_press(dismiss))
}

// ---------------------------------------------------------------------------------------------
// Server rail

fn rail(s: &State, p: &Palette) -> El {
    let mut rail = col()
        .key("rail")
        .w(72.0)
        .h_full()
        .pt(10.0)
        .gap(8.0)
        .items_center()
        .fill(p.chrome)
        .child(dms_button(s, p))
        .child(el().w(32.0).h(2.0).radius(1.0).fill(p.separator));
    for (i, server) in s.servers.iter().enumerate() {
        let selected = s.selected == Some(i) && matches!(s.page, Page::Server | Page::ServerSettings(_));
        let radius = if selected { 16.0 } else { 24.0 };
        let pings = server.ping_total();
        let help = match pings {
            0 if server.reads.any_unread() => format!("{} · unread messages", server.bookmark.name),
            0 => server.bookmark.name.clone(),
            1 => format!("{} · 1 unread mention", server.bookmark.name),
            n => format!("{} · {n} unread mentions", server.bookmark.name),
        };
        let mut tile = el()
            .key(format!("rail/server-{}", server.bookmark.id))
            .role("button")
            .label(help.clone())
            .help(help)
            .size(48.0, 48.0)
            .radius(radius)
            .center();
        tile = match s.image(server.icon()) {
            Some(image) => tile.fill(p.surface).pixels_fit(image.pixels(), SurfaceFit::Fill).clip_rounded(radius),
            None => tile
                .fill(if selected { p.accent } else { p.surface })
                .hover_fill(if selected { p.accent } else { p.raised })
                .child(text(widgets::initials(&server.bookmark.name)).font(theme::TITLE).color(if selected {
                    p.on_accent
                } else {
                    p.text
                })),
        };
        // Selection pill on the left edge, like Discord; a short one for unread messages.
        let height = match (selected, server.reads.any_unread()) {
            (true, _) => 36.0,
            (false, true) => 8.0,
            (false, false) => 0.0,
        };
        let pill = el().w(4.0).h(height).radius(2.0).fill(p.text);
        // Unread mentions take the status dot's corner, like Discord's red count.
        let corner = if pings > 0 {
            el().h(22.0)
                .padding(3.0)
                .radius(11.0)
                .fill(p.chrome)
                .child(widgets::ping_badge(pings, p))
                .absolute(if pings > 9 { 26.0 } else { 31.0 }, 31.0)
        } else {
            el().size(14.0, 14.0)
                .radius(7.0)
                .fill(p.chrome)
                .center()
                .child(el().size(10.0, 10.0).radius(5.0).fill(status_color(&server.status, p)))
                .absolute(36.0, 36.0)
        };
        rail = rail.child(
            row().w(72.0).h(48.0).center_y().child(pill).child(
                el().size(48.0, 48.0)
                    .ml(8.0)
                    .child(
                        tile.on_press(move |s: &mut State, tx: &mut Tx| {
                            tx.instant();
                            s.select(i);
                            s.retry_now(i);
                        })
                        .on_secondary_press(move |s: &mut State, at, tx: &mut Tx| s.server_menu(i, at, tx)),
                    )
                    .child(corner),
            ),
        );
    }
    if !s.servers.is_empty() {
        rail = rail.child(el().w(32.0).h(2.0).radius(1.0).fill(p.separator));
    }
    let adding = s.page == Page::Add;
    rail.child(
        el().key("rail/add")
            .role("button")
            .label("Join a server")
            .help("Join a server")
            .size(48.0, 48.0)
            .radius(if adding { 16.0 } else { 24.0 })
            .center()
            .fill(if adding { p.live } else { p.surface })
            .hover_fill(if adding { p.live } else { p.raised })
            .child(icon(&icons::PLUS, 24.0).color(if adding { p.on_accent } else { p.live }))
            .on_press(|s: &mut State, tx: &mut Tx| {
                tx.instant();
                tx.focus_when_shown(add::INPUT, false);
                s.open_add()
            }),
    )
    .child(spacer())
    .child(
        el().key("rail/version")
            .role("button")
            .label(format!("Fireside {CURRENT_VERSION}"))
            .help("Updates")
            .w(64.0)
            .h(26.0)
            .mb(10.0)
            .center()
            .radius(6.0)
            .hover_fill(p.hover)
            .child(text(format!("v{CURRENT_VERSION}")).font(theme::SECTION).color(p.faint).single_line())
            .on_press(|s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.open_user_settings(UserTab::Updates)
            }),
    )
}

/// Top of the rail: direct messages, with the unread count.
fn dms_button(s: &State, p: &Palette) -> El {
    let selected = s.page == Page::Dms;
    let unread = s.dms.total_unread();
    let radius = if selected { 16.0 } else { 24.0 };
    let label = match unread {
        0 => "Direct messages".to_owned(),
        n => format!("Direct messages, {n} unread"),
    };
    let tile = el()
        .key("rail/dms")
        .role("button")
        .label(label.clone())
        .help(label)
        .size(48.0, 48.0)
        .radius(radius)
        .center()
        .fill(if selected { p.accent } else { p.surface })
        .hover_fill(if selected { p.accent } else { p.raised })
        .child(icon(&icons::CHAT, 22.0).color(if selected { p.on_accent } else { p.text }))
        .on_press(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.open_dms()
        });
    let pill = el().w(4.0).h(if selected { 36.0 } else { 0.0 }).radius(2.0).fill(p.text);
    let mut holder = el().size(48.0, 48.0).ml(8.0).child(tile);
    if unread > 0 {
        // Ringed in the rail colour so it reads as sitting on top of the tile.
        let badge = el().padding(3.0).radius(12.0).fill(p.chrome).child(dms::unread_pill(unread, p));
        let x = if unread > 9 { 22.0 } else { 27.0 };
        holder = holder.child(badge.absolute(x, 27.0));
    }
    row().w(72.0).h(48.0).center_y().child(pill).child(holder)
}
