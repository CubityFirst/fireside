//! Fireside desktop client.
//!
//! ```text
//! cargo run -p fireside                                        # open the app
//! cargo run -p fireside -- --snap snaps/demo.png --scene demo  # render headless (debug builds)
//! FIRESIDE_HOME=./alt cargo run -p fireside                    # second identity on one machine
//! ```
//!
//! `FIRESIDE_LABEL` names the window (e.g. the branch a dev build came from) and
//! `FIRESIDE_INVITE` joins a server, or redeems the invite's privilege key, at startup.
//! `tools/fireside-launcher` sets both.

#![forbid(unsafe_code)]
// No console window behind the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// For its features alone (see tools/shared-deps.py).
#[cfg(windows)]
use fireside_deps as _;

mod attach;
mod audit;
mod automod;
mod bans;
#[cfg(not(target_arch = "wasm32"))]
mod camera;
mod channel_admin;
mod channel_links;
mod compose;
mod demo_role_gradients;
mod demo_timeouts;
mod demo_voice_messages;
mod dms;
mod editing;
mod files;
mod icons;
mod identities;
mod integrations;
mod keybinds;
mod mentions;
mod mic_test;
mod notify;
mod owner;
mod photo_previews;
mod picture;
mod pictures;
mod pins;
mod profile;
mod reactions;
mod reads;
mod reconnect;
mod recovery;
mod replies;
mod schedule;
#[cfg(not(target_arch = "wasm32"))]
mod screen_share;
mod search;
mod sign_in;
mod slow_mode;
mod state;
#[cfg(test)]
mod test_support;
mod theme;
mod timeouts;
mod typing;
mod ui;
mod video;
mod voice_chat;
mod voice_messages;
mod welcome;

use std::collections::HashMap;

use fireside_core::store::{self, Bookmark, Settings};
use fireside_core::{IdentitySummary, ImproveEvent, ServerEvent};
use fireside_proto::audit::AuditFilter;
use fireside_proto::{
    Category, Channel, ChannelKind, EVERYONE_NAME, EVERYONE_ROLE, Permissions, Presence, ProfileLink, Role, RoleId,
    ServerInfo, ServerMsg, TextMessage, UserInfo, UserProfile, VoiceSettings, VoiceState,
};
use rune::{App, AppSpec, ImageCache, MessageDialog, Titlebar};

use crate::state::{ServerTab, State, Status, UserTab};

/// Twemoji (https://github.com/discord/twemoji, graphics CC-BY 4.0) as a COLR colour font, built by
/// `assets/twemoji/build_font.py`. Emoji draw with it rather than the system's emoji font, so they
/// look the same everywhere and flags show on Windows, whose font has none.
static TWEMOJI: &[u8] = include_bytes!("../assets/twemoji/Twemoji.ttf");

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What Linux desktops know the app's windows by. A `.desktop` file for it has to have this name.
#[cfg(target_os = "linux")]
const APP_ID: &str = "io.github.cubityfirst.fireside";

/// Starts the app afresh: a new process natively, a reload in the browser.
pub fn restart() {
    #[cfg(not(target_arch = "wasm32"))]
    fireside_core::update::restart();
    #[cfg(target_arch = "wasm32")]
    if let Some(window) = web_sys::window() {
        let _ = window.location().reload();
    }
}

/// What the browser came back from signing in with, if this page was loaded with that, and the
/// site's host. It's taken out of the address: it works once, and isn't for a bookmark.
#[cfg(target_arch = "wasm32")]
fn signed_in_page() -> Option<(String, fireside_core::sign_in::Answer)> {
    let window = web_sys::window()?;
    let location = window.location();
    let answer = fireside_core::sign_in::returned(&location.href().ok()?)?;
    let path = location.pathname().ok()?;
    let bare = window.history().and_then(|h| h.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&path)));
    if bare.is_err() {
        tracing::warn!("couldn't take the sign-in out of the page's address");
    }
    Some((location.host().ok()?, answer))
}

/// Headless scenes (`--scene <name>`): fixed data, no network, no disk.
type Scene = (&'static str, fn(&mut State));
const SCENES: &[Scene] = &[
    ("demo", demo),
    ("add", add_page),
    ("failed", failed),
    ("reconnecting", reconnecting),
    ("update", update_available),
    ("profile", profile_settings),
    ("avatar-crop", avatar_crop),
    ("avatar-saving", avatar_saving),
    ("avatar-crop-zoomed", avatar_crop_zoomed),
    ("identity", identity_settings),
    ("identity-high", identity_settings_high),
    ("identities", identities),
    ("identity-delete", identity_delete),
    ("voice-settings", voice_settings),
    ("voice-strong", voice_strong),
    ("voice-strong-too-slow", voice_strong_too_slow),
    ("voice-strong-too-slow-elsewhere", voice_strong_too_slow_elsewhere),
    ("mic-test", mic_test),
    ("mic-test-failed", mic_test_failed),
    ("mic-test-silent", mic_test_silent),
    ("voice-ptt", voice_ptt),
    ("keybinds", keybinds),
    ("call-stats", call_stats),
    ("call-stats-alone", call_stats_alone),
    ("server-overview", server_overview),
    ("leave-server", leave_server),
    ("channels", channel_settings),
    ("channel-edit", channel_edit),
    ("channel-edit-voice", channel_edit_voice),
    ("channel-new", channel_new),
    ("channel-drag", channel_drag),
    ("embeds", chat_embeds),
    ("privacy", privacy_settings),
    ("profile-card", profile_card),
    ("profile-card-chat", profile_card_chat),
    ("my-card", my_card),
    ("profile-card-offline", profile_card_offline),
    ("profile-card-pending", profile_card_pending),
    ("chat", chat_formatting),
    ("message-stack", message_stack),
    ("message-stack-hover", message_stack_hover),
    ("reply-text", reply_text),
    ("reply-attachment", reply_attachment),
    ("reply-deleted", reply_deleted),
    ("reply-composer", reply_composer),
    ("reply-jump", reply_jump),
    ("dms-reply", dms_reply),
    ("search", search_results),
    ("search-filters", search_filters),
    ("search-none", search_none),
    ("search-jumped", search_jumped),
    ("message-link", message_link),
    ("message-link-refused", message_link_refused),
    ("dms-search", dms_search),
    ("attachments", attachments),
    ("attachments-compose", attachments_compose),
    ("attachments-stopping", attachments_stopping),
    ("attachments-drop", attachments_drop),
    ("attachments-viewer", attachments_viewer),
    ("attachments-viewer-loading", attachments_viewer_loading),
    ("attachments-denied", attachments_denied),
    ("dms-attachments", dms_attachments),
    ("voice-messages", demo_voice_messages::voice_messages),
    ("voice-messages-loading", demo_voice_messages::voice_messages_loading),
    ("voice-messages-many", demo_voice_messages::voice_messages_many),
    ("voice-recording", demo_voice_messages::voice_recording),
    ("voice-recording-silent", demo_voice_messages::voice_recording_silent),
    ("voice-preview", demo_voice_messages::voice_preview),
    ("voice-preview-full", demo_voice_messages::voice_preview_full),
    ("voice-call-recording", demo_voice_messages::call_recording),
    ("voice-call-preview", demo_voice_messages::call_preview),
    ("voice-call-playing", demo_voice_messages::call_playing),
    ("voice-call-taken", demo_voice_messages::call_taken),
    ("voice-commands", demo_voice_messages::voice_commands),
    ("voice-no-microphone", demo_voice_messages::voice_no_microphone),
    ("voice-sending", demo_voice_messages::voice_sending),
    ("dms-voice", demo_voice_messages::dms_voice),
    ("emoji-suggest", emoji_suggest),
    ("slow-mode", slow_mode),
    ("slow-mode-dialog", slow_mode_dialog),
    ("typing", typing_one),
    ("typing-three", typing_three),
    ("multi-device", multi_device),
    ("voice-moved", voice_moved),
    ("channel-gone", channel_gone),
    ("custom-emoji", custom_emoji_chat),
    ("emoji-saved", emoji_saved),
    ("reactions", reactions_chat),
    ("reaction-picker", reaction_picker),
    ("reactions-join-only", reactions_join_only),
    ("server-emoji", server_emoji_settings),
    ("soundboard", soundboard),
    ("soundboard-long", soundboard_long),
    ("soundboard-full", soundboard_full),
    ("soundboard-empty", soundboard_empty),
    ("soundboard-empty-member", soundboard_empty_member),
    ("server-soundboard", server_soundboard_settings),
    ("webhooks", webhook_settings),
    ("webhook-new", webhook_new),
    ("app-edit", app_edit),
    ("app-channel-gone", app_channel_gone),
    ("webhook-gone", webhook_gone),
    ("webhook-offline", webhook_offline),
    ("webhook-delete-offline", webhook_delete_offline),
    ("webhook-chat", webhook_chat),
    ("webhook-pins", webhook_pins),
    ("commands", command_list),
    ("command-failed", command_failed),
    ("command-gone", command_gone),
    ("gifs", gifs_trending),
    ("gifs-search", gifs_search),
    ("gifs-empty", gifs_empty),
    ("gifs-error", gifs_error),
    ("gifs-privacy", gifs_privacy),
    ("gifs-sent", gifs_sent),
    ("share-picker", share_picker),
    ("share-picker-sound", share_picker_sound),
    ("share-picker-screen", share_picker_screen),
    ("share-sound", share_sound),
    ("share-sound-waiting", share_sound_waiting),
    ("share-sound-failed", share_sound_failed),
    ("share-sound-blocked", share_sound_blocked),
    ("watching", watching),
    ("watching-sound", watching_sound),
    ("watching-sound-muted", watching_sound_muted),
    ("watching-full", watching_full),
    ("call", call_grid),
    ("call-mirrored", call_mirrored),
    ("call-focus", call_focus),
    ("call-focus-share", call_focus_share),
    ("call-focus-camera", call_focus_camera),
    // `--window stream-1` (the screen) or `stream-2` (the camera) for the windows themselves.
    ("call-popouts", call_popouts),
    ("share-chat", share_chat),
    ("share-call", share_call),
    ("share-call-camera", share_call_camera),
    ("camera-picker", camera_picker),
    ("camera-picker-on", camera_picker_on),
    ("camera-picker-mirrored", camera_picker_mirrored),
    ("dms", dms),
    ("dms-queued", dms_queued),
    ("dms-empty", dms_empty),
    ("roles", roles),
    ("roles-edit", roles_edit),
    ("role-icon-none", role_icon_none),
    ("role-icon-emoji", role_icon_emoji),
    ("role-icon-picker", role_icon_picker),
    ("role-icon-upload", role_icon_upload),
    ("role-icon-refused", role_icon_refused),
    ("role-icon-names", role_icon_names),
    ("role-gradient-none", demo_role_gradients::none),
    ("role-gradient-solid", demo_role_gradients::solid),
    ("role-gradient", demo_role_gradients::gradient),
    ("role-gradient-edited", demo_role_gradients::edited),
    ("role-gradient-refused", demo_role_gradients::refused),
    ("role-gradient-locked", demo_role_gradients::locked),
    ("role-gradient-names", demo_role_gradients::names),
    ("role-gradient-crowd", demo_role_gradients::crowd),
    ("roles-mod", roles_mod),
    ("emoji-keeper", emoji_keeper),
    ("sound-keeper", sound_keeper),
    ("roles-emoji-keeper", roles_emoji_keeper),
    ("roles-sound-keeper", roles_sound_keeper),
    ("roles-top", roles_top),
    ("roles-top-owner", roles_top_owner),
    ("roles-top-owner-plain", roles_top_owner_plain),
    ("roles-lost-owner", roles_lost_owner),
    ("roles-refused", roles_refused),
    ("roles-reconnecting", roles_reconnecting),
    ("roles-everyone", roles_everyone),
    ("roles-long", roles_long),
    ("roles-long-locked", roles_long_locked),
    ("roles-long-refused", roles_long_refused),
    ("members-owner", members_owner),
    ("members-owner-plain", members_owner_plain),
    ("owner-transfer", owner_transfer),
    ("owner-lost", owner_lost),
    ("role-delete", role_delete),
    ("members", members),
    ("members-hidden", members_hidden),
    ("members-offline", members_offline),
    ("members-offline-folded", members_offline_folded),
    ("readonly", readonly),
    ("members-tab", members_tab),
    ("members-mod", members_mod),
    ("members-bulk", members_bulk),
    ("members-prune", members_prune),
    ("kick-dialog", kick_dialog),
    ("ban-offline-card", ban_offline_card),
    ("ban-dialog", ban_dialog),
    ("ban-dialog-long", ban_dialog_long),
    ("ban-dialog-refused", ban_dialog_refused),
    ("unban-dialog", unban_dialog),
    ("bans", ban_list),
    ("bans-empty", ban_list_empty),
    ("bans-loading", ban_list_loading),
    ("bans-many", ban_list_many),
    ("bans-no-match", ban_list_no_match),
    ("audit", audit_log),
    ("audit-more", audit_log_more),
    ("audit-more-failed", audit_log_more_failed),
    ("audit-members", audit_log_members),
    ("audit-channels", audit_log_channels),
    ("audit-empty", audit_log_empty),
    ("audit-automod", audit_log_automod),
    ("audit-loading", audit_log_loading),
    ("audit-failed", audit_log_failed),
    ("automod", automod_held),
    ("automod-author", automod_author),
    ("automod-bar", automod_bar),
    ("automod-words", automod_words),
    ("automod-words-empty", automod_words_empty),
    ("automod-words-loading", automod_words_loading),
    ("automod-words-failed", automod_words_failed),
    ("kicked", kicked),
    ("banned", banned),
    ("banned-long", banned_long),
    ("banned-elsewhere", banned_elsewhere),
    ("sign-in", sign_in_needed),
    ("sign-in-waiting", sign_in_waiting),
    ("sign-in-failed", sign_in_failed),
    ("sign-in-account", sign_in_account),
    ("sign-in-account-in", sign_in_account_in),
    ("recovery-made", recovery_made),
    ("recovery-save", recovery_save),
    ("recovery-trust", recovery_trust),
    ("recovery-found", recovery_found),
    ("recovery-found-wrong", recovery_found_wrong),
    ("recovery-profile", recovery_profile),
    ("timeout-dialog", demo_timeouts::dialog),
    ("timeout-dialog-other", demo_timeouts::dialog_other),
    ("timeout-dialog-change", demo_timeouts::dialog_change),
    ("timeout-dialog-end", demo_timeouts::dialog_end),
    ("timeout-members", demo_timeouts::some_timed_out),
    ("timeout-card", demo_timeouts::card),
    ("timeout-members-tab", demo_timeouts::members_tab),
    ("timed-out", demo_timeouts::timed_out),
    ("timed-out-long", demo_timeouts::timed_out_long),
    ("timed-out-held", demo_timeouts::timed_out_held),
    #[cfg(not(target_arch = "wasm32"))]
    ("timed-out-call", demo_timeouts::timed_out_call),
    ("server-update", server_update),
    ("message-delete", message_delete),
    ("message-hover", message_hover),
    ("message-edit", message_edit),
    ("mentions", mentions),
    ("mentions-list", mentions_list),
    ("mentions-unread", mentions_unread),
    ("mentions-none", mentions_none),
    ("unread", unread),
    ("unread-line", unread_line),
    ("unread-far", unread_far),
    ("unread-jumped", unread_jumped),
    ("notifications", notifications),
    ("notifications-muted", notifications_muted),
    ("notifications-channels", notifications_channels),
    ("notifications-chat", notifications_chat),
    ("notifications-catch-up", notifications_catch_up),
    ("mention-suggest", mention_suggest),
    ("mention-who", mention_who),
    ("send-later", send_later),
    ("scheduled", scheduled),
    ("pins", pins),
    ("pins-empty", pins_empty),
    ("message-pinned", message_pinned),
    ("presence", presence),
    ("presence-picker", presence_picker),
    ("presence-dms", presence_dms),
    ("channel-perms", channel_perms),
    ("channel-perms-voice", channel_perms_voice),
    ("channel-perms-many", channel_perms_many),
    ("channel-readonly", channel_readonly),
    ("no-channels", no_channels),
    ("no-text-channels", no_text_channels),
    ("voice-chat", voice_chat::scenes::beside_call),
    ("voice-chat-unread", voice_chat::scenes::unread),
    ("voice-chat-watching", voice_chat::scenes::watching),
    ("voice-chat-watching-sound", voice_chat::scenes::watching_sound),
    ("voice-chat-watching-cameras", voice_chat::scenes::watching_cameras),
    ("voice-chat-read-only", voice_chat::scenes::read_only),
    ("voice-chat-long", voice_chat::scenes::long_names),
    ("voice-chat-slow", voice_chat::scenes::slow_mode),
    ("voice-chat-search", voice_chat::scenes::search),
    ("voice-chat-pins", voice_chat::scenes::pins),
    ("voice-chat-gifs", voice_chat::scenes::gifs),
    ("voice-chat-alone", voice_chat::scenes::outside_call),
    ("voice-chat-empty", voice_chat::scenes::empty),
    ("voice-chat-muted", voice_chat::scenes::muted),
    ("voice-chat-notifications", voice_chat::scenes::notifications),
    ("channel-links", channel_links::scenes::messages),
    ("channel-links-list", channel_links::scenes::list),
    ("channel-links-filtered", channel_links::scenes::filtered),
    ("channel-links-edit", channel_links::scenes::editing),
    ("channel-links-call", channel_links::scenes::beside_call),
    ("welcome", welcome),
    ("welcome-error", welcome_error),
];

fn main() {
    #[cfg(not(target_arch = "wasm32"))]
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,wgpu=warn,naga=warn".into()),
        )
        .init();

    let paths = store::Paths::locate().expect("no config directory");
    #[cfg(unix)]
    paths.make_private();
    let identity = store::load_or_create_identity(&paths.identity()).unwrap_or_else(|e| {
        // Release builds on Windows have no console to say it in.
        MessageDialog::error("Fireside can't open your identity")
            .title("Fireside")
            .detail(format!(
                "{e:#}\n\nIf the file is damaged, put a backup of it in its place. Without one, move it \
                 somewhere else and start Fireside again: you'll get a new identity, and can import an exported copy \
                 or use your recovery code."
            ))
            .show();
        panic!("no identity: {e:#}");
    });
    let me = IdentitySummary::of(&identity, None);
    let mut unloaded = Vec::new();
    let bookmarks = store::load_bookmarks(&paths.servers()).unwrap_or_else(|e| {
        unloaded.push(("server list", paths.servers(), e));
        Vec::new()
    });
    let settings = Settings::load(&paths.settings()).unwrap_or_else(|e| {
        unloaded.push(("settings", paths.settings(), e));
        Settings::default()
    });

    #[cfg(target_os = "linux")]
    rune::set_app_id(APP_ID);
    rune::text::add_static_font(TWEMOJI);
    let label = std::env::var("FIRESIDE_LABEL").ok().map(|l| l.trim().to_owned()).filter(|l| !l.is_empty());
    let startup_invite = std::env::var("FIRESIDE_INVITE").ok().filter(|l| !l.trim().is_empty());
    // In the browser, the server whose site this is.
    #[cfg(target_arch = "wasm32")]
    let startup_invite = startup_invite.or_else(|| web_sys::window()?.location().host().ok());
    let title = match &label {
        Some(label) => format!("Fireside \u{b7} {label}"),
        None => "Fireside".to_owned(),
    };

    let app = App::new(AppSpec {
        scenes: SCENES,
        min_size: Some((940.0, 560.0)),
        setup: Some(|s: &mut State, waker| s.image_cache = Some(ImageCache::new(waker))),
        on_key: Some(|s: &mut State, event, tx| s.key(event, tx)),
        // Not `||`: both run every time. What's on screen decides which streams to receive first.
        poll: Some(|s: &mut State, _, tx| {
            s.sync_feeds();
            s.images.settle();
            s.reads_due(tx);
            s.notify_clock() | s.gif_poll() | s.reconnect_due(tx) | s.voice_left() | s.settle_copies()
        }),
        ..AppSpec::new(title, (1240.0, 780.0), || unreachable!("state comes from App::init"), ui::view)
    })
    .emoji_family("Twemoji")
    .titlebar(Titlebar::new(ui::TITLEBAR_HEIGHT));
    // Without this, every right-click menu and dropdown would do nothing there.
    #[cfg(target_os = "linux")]
    let app = app.on_popup_menu(ui::popup::open);
    // A browser has no global shortcuts, so the page hears its keybinds itself while it has
    // focus, and lets go of held ones when it loses focus.
    #[cfg(target_arch = "wasm32")]
    let app = app
        .on_key_capture(|s: &mut State, event, tx| s.page_key_down(event, tx))
        .on_key_up_capture(|s: &mut State, _, tx| s.page_key_up(tx))
        .on_focus(|s: &mut State, focused, _| {
            if !focused {
                s.release_page_keys();
            }
        });
    // Core events land on the UI thread through the app handle.
    let handle = app.handle();
    let shortcuts = app.handle();
    #[cfg(not(target_arch = "wasm32"))]
    let window_state = app.handle();
    // Browsers always load the site's current version.
    #[cfg(target_arch = "wasm32")]
    let auto_update = false;
    #[cfg(not(target_arch = "wasm32"))]
    let auto_update = settings.auto_update_check && fireside_core::update::auto_check_enabled();
    let config = fireside_core::CoreConfig {
        identity,
        paths: paths.clone(),
        auto_update_check: auto_update,
        self_mute: settings.self_mute || settings.self_deaf,
        self_deaf: settings.self_deaf,
        audio: fireside_core::AudioConfig::from_settings(&settings),
    };
    let core = fireside_core::start(config, move |event| {
        handle.update(move |s: &mut State, tx| {
            // Headless scenes swap in an offline state; keep live events out of it.
            if s.core.is_some() {
                s.apply(event);
                // A dropped connection schedules its retry here.
                s.reconnect_due(tx);
                // What was just read may have to wait a moment to be sent.
                s.reads_due(tx);
                // A jump to an older message may have just loaded it.
                s.reveal_pending(tx);
                s.open_sign_in_links(tx);
            }
        });
    });
    core.send(fireside_core::Command::SetHardwareEncoding(settings.hardware_encoding));
    core.send(fireside_core::Command::SetHardwareDecoding(settings.hardware_decoding));
    let app = app.init(move || {
        let mut state = State::new(me, bookmarks, settings, Some(core), Some(paths.servers()), Some(paths.settings()));
        state.identities.paths = Some(paths);
        state.load_notifications();
        state.load_recovery();
        for (what, path, e) in unloaded {
            state.couldnt_load(what, path, &e);
        }
        // Global shortcuts register once the app is running.
        shortcuts.update(|s: &mut State, _| s.sync_keybinds());
        state.app = Some(shortcuts);
        state.label = label;
        if let Some(link) = startup_invite {
            state.add_startup_invite(&link);
        }
        #[cfg(target_arch = "wasm32")]
        state.take_kept_keys();
        #[cfg(target_arch = "wasm32")]
        if let Some((host, answer)) = signed_in_page() {
            state.returned_from_sign_in(&host, answer);
        }
        // A browser's first visit asks for a name first, and connects once it has one.
        if state.wants_welcome() {
            state.open_welcome();
            if let Some(app) = &state.app {
                app.update(|_: &mut State, tx| tx.focus_when_shown(welcome::INPUT, false));
            }
        } else {
            state.connect_all();
        }
        if auto_update {
            state.check_for_update();
        }
        state
    });
    // A browser page has no native window to hold on to.
    #[cfg(not(target_arch = "wasm32"))]
    let app = app.on_window(move |window: &rune::WindowHandle| {
        let window = window.clone();
        window_state.update(move |s: &mut State, _| s.window = Some(window));
    });
    // Pop-outs on their own would keep the app, and the call, going.
    let app = app.on_close(|s: &mut State, _| s.close_popouts());
    // The window is gone by then, and the process stays until the servers have heard what was read.
    #[cfg(not(target_arch = "wasm32"))]
    let app = app.on_quit_cleanup(std::time::Duration::from_secs(2), |s: &mut State, cleanup, _| {
        let core = s.last_words();
        std::thread::spawn(move || {
            if let Some(core) = core {
                core.finish();
            }
            cleanup.finish();
        });
    });
    app.run();
}

// ---------------------------------------------------------------------------------------------
// Headless scenes

fn offline_state() -> State {
    let me = IdentitySummary {
        uid: "q3Xv9LmT2kPa7RfZ0bNc4eYwHs1".into(),
        nickname: "ember".into(),
        security_level: 12,
        avatar: None,
        profile: Default::default(),
    };
    State::new(me, Vec::new(), Settings::default(), None, None, None)
}

fn add_page(s: &mut State) {
    let cache = s.image_cache.take();
    *s = offline_state();
    s.image_cache = cache;
}

fn failed(s: &mut State) {
    add_page(s);
    s.servers.push(state::Server::new(Bookmark {
        id: 1,
        name: "The Workshop".into(),
        address: "workshop.example:7710".into(),
        fingerprint: None,
    }));
    s.servers[0].status = Status::Failed("couldn't reach workshop.example:7710: timed out".into());
    s.select(0);
}

/// Dropped a few times in a row: waiting to try again in the background.
fn reconnecting(s: &mut State) {
    failed(s);
    s.servers[0].status = Status::Failed("connection lost: i/o error: connection lost".into());
    for _ in 0..5 {
        s.servers[0].retry.ended("connection lost", slow_mode::now_ms());
    }
}

fn demo(s: &mut State) {
    add_page(s);
    let names = ["Night Owls", "The Workshop", "Raid Group"];
    for (i, name) in names.iter().enumerate() {
        s.servers.push(state::Server::new(Bookmark {
            id: i as u64 + 1,
            name: (*name).into(),
            address: format!("host{i}.example:7710"),
            fingerprint: None,
        }));
    }
    s.servers[1].status = Status::Connecting;
    s.servers[2].status = Status::Failed("timed out".into());

    let channel = |id, name: &str, kind, voice, category: i64, position| Channel {
        id,
        name: name.into(),
        kind,
        position,
        voice,
        topic: String::new(),
        category: Some(category),
        slow_mode_secs: 0,
        overwrites: Vec::new(),
    };
    let music = VoiceSettings::new(128_000);
    let plain = VoiceSettings::default();
    let mut channels = vec![
        channel(6, "rules", ChannelKind::Text, plain, 10, 0),
        channel(7, "announcements", ChannelKind::Text, plain, 10, 1),
        channel(1, "general", ChannelKind::Text, plain, 11, 0),
        channel(2, "screenshots", ChannelKind::Text, plain, 11, 1),
        channel(3, "Lounge", ChannelKind::Voice, plain, 12, 0),
        channel(4, "Listening Party", ChannelKind::Voice, music, 12, 1),
        channel(5, "AFK", ChannelKind::Voice, VoiceSettings { bitrate: 16_000, ..plain }, 12, 2),
    ];
    channels[2].topic = "Anything goes. Be kind.".into();
    let category = |id, name: &str, position| Category { id, name: name.into(), position };
    let categories = vec![category(10, "Info", 0), category(11, "Chat", 1), category(12, "Voice", 2)];
    let user = |session, nick: &str, voice_channel, roles: &[RoleId], voice: VoiceState| UserInfo {
        session,
        uid: demo_uid(nick),
        nickname: nick.into(),
        avatar: None,
        roles: roles.to_vec(),
        // Spread over the last year or so, so join dates differ.
        first_seen: 1_735_689_600 + i64::from(session) * 41 * 86_400,
        voice_channel,
        voice,
        security_level: 8 + session as u8 * 3,
        profile: Default::default(),
        public_key: [0; 32],
        presence: Default::default(),
        idle: false,
        entry_sound: None,
    };
    let quiet = VoiceState::default();
    let mut users = vec![
        user(1, "ember", Some(3), &[ADMIN, MEMBER], quiet),
        user(2, "Juniper", Some(3), &[MODERATOR, MEMBER], quiet),
        user(3, "kestrel", Some(3), &[MEMBER], VoiceState { self_mute: true, ..quiet }),
        user(4, "Moss", Some(4), &[], VoiceState { self_mute: true, self_deaf: true, ..quiet }),
        user(6, "Bramble", Some(4), &[MEMBER], VoiceState { server_mute: true, ..quiet }),
        user(5, "Wren", None, &[MODERATOR], quiet),
        user(7, "Fennel", None, &[MEMBER], quiet),
    ];
    users[1].profile = UserProfile {
        bio: "Night shift nurse, day shift gardener. Usually in Lounge after 10.\nAsk me about tomatoes.".into(),
        banner: Some([0x2F, 0xA8, 0x8F]),
        links: vec![
            ProfileLink { label: "Garden diary".into(), url: "https://juniper.example/garden".into() },
            ProfileLink { label: String::new(), url: "https://github.com/juniper-example".into() },
        ],
    };
    users[0].profile = ember_profile();
    let message = |id, nick: &str, body: &str| chat_message(id, nick, 0, body, None);
    let event = ServerEvent::Connected {
        version: fireside_proto::PROTOCOL_VERSION,
        session: 1,
        info: ServerInfo {
            name: "Night Owls".into(),
            motd: "Pull up a chair.".into(),
            min_security_level: 8,
            icon: None,
            emoji: Vec::new(),
            direct_messages: true,
            sounds: Vec::new(),
            attachments: Some(fireside_proto::AttachmentLimits { max_bytes: 25 * 1024 * 1024 }),
        },
        roles: demo_roles(),
        channels,
        users,
        categories,
    };
    s.apply(fireside_core::Event::Server { server: 1, event });
    s.apply(fireside_core::Event::Server { server: 1, event: ServerEvent::Speaking { session: 2, speaking: true } });
    s.local_speaking = true;
    let mut history = HashMap::new();
    history.insert(
        1,
        vec![
            message(1, "Juniper", "anyone up for a round later?"),
            message(2, "kestrel", "Yes. Give me 20 minutes, patching the server first."),
            message(3, "Moss", "the new invite links are nice, it just knew it was the right box"),
            message(
                4,
                "ember",
                "That's the certificate fingerprint in the link. No more \"is this the real server\" in chat.",
            ),
            message(5, "Wren", "brb, raising my security level so I can get into the raid server"),
        ],
    );
    s.servers[0].messages = history;
    s.select(0);
}

/// The demo server's word on something.
fn demo_says(s: &mut State, msg: ServerMsg) {
    s.apply(fireside_core::Event::Server { server: 1, event: ServerEvent::Message(msg) });
}

fn demo_uid(nick: &str) -> String {
    format!("{nick}-uid-0000000000000000000")
}

/// The local user's profile details in the demo.
fn ember_profile() -> UserProfile {
    UserProfile {
        bio: "Runs this server. Breaks it on Tuesdays.".into(),
        banner: Some([0xE0, 0x7A, 0x3B]),
        links: vec![ProfileLink { label: "Fireside".into(), url: "https://github.com/CubityFirst/fireside".into() }],
    }
}

const ADMIN: RoleId = 1;
const MODERATOR: RoleId = 2;
const MEMBER: RoleId = 3;

/// Admin (gold, listed separately), Moderator (blue, listed separately), Member (green) and
/// @everyone.
fn demo_roles() -> Vec<Role> {
    let role = |id, name: &str, color, permissions, position, hoist| Role {
        id,
        name: name.into(),
        color,
        permissions,
        position,
        hoist,
        // Members can ping Moderators for help.
        mentionable: id == MODERATOR,
        icon: None,
        color_end: None,
    };
    vec![
        role(EVERYONE_ROLE, EVERYONE_NAME, None, Permissions::DEFAULT_EVERYONE, 0, false),
        role(ADMIN, "Admin", Some(0xE8B04B), Permissions::ADMINISTRATOR, 3, true),
        role(
            MODERATOR,
            "Moderator",
            Some(0x4FA3E8),
            Permissions::TEXT_MANAGEMENT | Permissions::VOICE_MANAGEMENT | Permissions::KICK_MEMBERS,
            2,
            true,
        ),
        role(MEMBER, "Member", Some(0x4CC38A), Permissions::NONE, 1, false),
    ]
}

/// Swaps the roles and your own roles on the demo server, as the server would announce them.
fn set_roles(s: &mut State, roles: Vec<Role>, mine: &[RoleId]) {
    let server = &mut s.servers[0];
    if let Some(me) = server.users.iter_mut().find(|u| u.session == 1) {
        me.roles = mine.to_vec();
    }
    demo_says(s, ServerMsg::RolesUpdated(roles));
}

/// Roles tab on Moderator: Text and Voice management on, so their children show as granted.
fn roles(s: &mut State) {
    demo(s);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(MODERATOR);
}

/// The demo with icons on its roles: Admin has one of the server's emoji, Moderator an uploaded
/// picture and Member another emoji.
fn role_icons(s: &mut State) {
    use fireside_proto::RoleIcon;
    demo(s);
    demo_custom_emoji(s);
    let upload = demo_picture(s, &sunset_png(96, 96));
    let mut roles = demo_roles();
    roles[1].icon = Some(RoleIcon::Emoji(3));
    roles[2].icon = Some(RoleIcon::Image(upload));
    roles[3].icon = Some(RoleIcon::Emoji(2));
    set_roles(s, roles, &[ADMIN, MEMBER]);
}

/// The Roles tab on a role whose icon is one of the server's emoji.
fn role_icon_emoji(s: &mut State) {
    role_icons(s);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(MEMBER);
}

/// The same with the emoji to choose from open.
fn role_icon_picker(s: &mut State) {
    role_icon_emoji(s);
    s.toggle_role_icon_picker();
}

/// One with an uploaded picture.
fn role_icon_upload(s: &mut State) {
    role_icon_emoji(s);
    s.select_role(MODERATOR);
}

/// One with no icon.
fn role_icon_none(s: &mut State) {
    role_icon_upload(s);
    let mut roles = s.servers[0].roles.clone();
    roles[2].icon = None;
    set_roles(s, roles, &[ADMIN, MEMBER]);
}

/// The server refused a new icon, which is unsaved again.
fn role_icon_refused(s: &mut State) {
    role_icon_none(s);
    s.set_role_icon(Some(fireside_proto::RoleIcon::Emoji(1)));
    s.save_role();
    for msg in [
        ServerMsg::Error { message: "that emoji isn't on this server, so it can't be a role's icon".into() },
        ServerMsg::RoleUpdateDone { role: MODERATOR },
    ] {
        demo_says(s, msg);
    }
}

/// Icons after names in chat and the member list, on and offline: short names, names as long as
/// they go, and people without one.
fn role_icon_names(s: &mut State) {
    role_icons(s);
    let long = [("Wren", "Wintersong of the Northern Reach"), ("Bramble", "InternationalTournamentOrganizer")];
    let server = &mut s.servers[0];
    for (from, to) in long {
        let user = server.users.iter_mut().find(|u| u.nickname == from).expect("demo user");
        user.nickname = to.into();
    }
    let mut list = server.messages[&1].clone();
    let last = list.last().expect("demo messages").clone();
    for (id, uid, body) in
        [(6, "Wren", "back"), (7, "Wren", "level 23 now, let me in"), (8, "Bramble", "nice, see you in Lounge")]
    {
        let author_uid = demo_uid(uid);
        list.push(TextMessage { id, author_uid, author_nickname: uid.into(), body: body.into(), ..last.clone() });
    }
    server.messages.insert(1, list);
    s.select_text_channel(1);
    demo_says(s, ServerMsg::Members(demo_members()));
}

/// Unsaved edits to Moderator: a new colour and Ban members, so the save bar shows.
fn roles_edit(s: &mut State) {
    roles(s);
    s.toggle_role_permission(Permissions::BAN_MEMBERS);
    s.set_role_color(Some(0x7C8CF0));
}

/// A moderator who may manage roles: Admin is locked, and permissions they lack can't be given.
fn roles_mod(s: &mut State) {
    demo(s);
    let mut roles = demo_roles();
    roles[2].permissions = roles[2].permissions | Permissions::MANAGE_ROLES | Permissions::ASSIGN_ROLES;
    set_roles(s, roles, &[MODERATOR]);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(MEMBER);
}

/// The demo with emoji and sounds, a Keeper role holding `permissions`, and `mine` as your role.
fn keeper(s: &mut State, permissions: Permissions, mine: RoleId) {
    demo(s);
    demo_custom_emoji(s);
    demo_sounds(s);
    let mut roles = demo_roles();
    roles[3].name = "Keeper".into();
    roles[3].permissions = permissions;
    set_roles(s, roles, &[mine]);
}

/// Server settings for someone who may only manage emojis.
fn emoji_keeper(s: &mut State) {
    keeper(s, Permissions::MANAGE_EMOJI, MEMBER);
    s.open_server_settings(ServerTab::Emoji);
}

/// Server settings for someone who may only manage the soundboard.
fn sound_keeper(s: &mut State) {
    keeper(s, Permissions::MANAGE_SOUNDBOARD, MEMBER);
    s.open_server_settings(ServerTab::Soundboard);
}

/// The Roles tab on a role that only manages emojis.
fn roles_emoji_keeper(s: &mut State) {
    keeper(s, Permissions::MANAGE_EMOJI, ADMIN);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(MEMBER);
}

/// The Roles tab on a role that only manages the soundboard.
fn roles_sound_keeper(s: &mut State) {
    keeper(s, Permissions::MANAGE_SOUNDBOARD, ADMIN);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(MEMBER);
}

/// The top role as one of the administrators holding it: locked.
fn roles_top(s: &mut State) {
    demo(s);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(ADMIN);
}

/// The top role for someone holding no roles: the tab isn't there.
#[cfg(test)]
fn roles_top_plain(s: &mut State) {
    demo(s);
    set_roles(s, demo_roles(), &[]);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(ADMIN);
}

/// The server refused an edit to Moderator, which is unsaved again.
fn roles_refused(s: &mut State) {
    roles_edit(s);
    s.save_role();
    let message = "that would leave nobody with the Administrator permission, and nobody could manage the server; \
                   give it to someone else first"
        .to_owned();
    demo_says(s, ServerMsg::Error { message });
}

/// Reconnecting with a role edit unsaved, which has to wait.
fn roles_reconnecting(s: &mut State) {
    roles_top_owner(s);
    s.toggle_role_permission(Permissions::ADMINISTRATOR);
    s.reconnect_current();
}

/// An owner who may also manage roles added Ban members, which they lack, then lost the server.
fn roles_lost_owner(s: &mut State) {
    roles_mod(s);
    own_server(s);
    s.toggle_role_permission(Permissions::BAN_MEMBERS);
    s.set_role_color(Some(0x7C8CF0));
    lose_server(s);
}

/// The owner on @everyone, which has no name or colour to edit.
fn roles_everyone(s: &mut State) {
    demo(s);
    own_server(s);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(EVERYONE_ROLE);
}

/// Names as long as they go, with and without spaces, and one of them open with unsaved changes.
fn roles_long(s: &mut State) {
    demo(s);
    let mut roles = demo_roles();
    roles[1].name = "Community Administrators & Hosts".into();
    roles[2].name = "InternationalTournamentOrganizer".into();
    demo_custom_emoji(s);
    roles[2].icon = Some(fireside_proto::RoleIcon::Emoji(1));
    set_roles(s, roles, &[ADMIN]);
    own_server(s);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(MODERATOR);
    s.toggle_role_permission(Permissions::BAN_MEMBERS);
}

/// The top one of those, for someone who no longer owns the server: locked.
fn roles_long_locked(s: &mut State) {
    roles_long(s);
    lose_server(s);
    s.select_role(ADMIN);
}

/// The longest the save bar's message gets: every permission given as the owner, by someone who's
/// left with Manage roles alone.
fn roles_long_refused(s: &mut State) {
    demo(s);
    let mut roles = demo_roles();
    roles[0].permissions = Permissions::NONE;
    roles[2].permissions = Permissions::MANAGE_ROLES;
    set_roles(s, roles, &[MODERATOR]);
    own_server(s);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(MEMBER);
    for info in fireside_proto::PERMISSIONS.iter().filter(|i| !i.is_parent) {
        s.toggle_role_permission(info.perm);
    }
    lose_server(s);
}

/// An owner with no roles lost the server while handing it on, with a role edit unsaved.
fn owner_lost(s: &mut State) {
    roles_top_owner_plain(s);
    for msg in [
        ServerMsg::Error { message: "only the server's owner can transfer ownership".into() },
        ServerMsg::ServerOwner { uid: None },
    ] {
        demo_says(s, msg);
    }
}

/// Makes the local user the demo server's owner, as the server would announce it.
fn own_server(s: &mut State) {
    let uid = s.servers[0].me().map(|me| me.uid.clone());
    demo_says(s, ServerMsg::ServerOwner { uid });
}

/// Takes the server from its owner.
fn lose_server(s: &mut State) {
    demo_says(s, ServerMsg::ServerOwner { uid: None });
}

/// The top role for the server's owner: theirs to edit.
fn roles_top_owner(s: &mut State) {
    roles_top(s);
    own_server(s);
}

/// The owner with no roles at all, taking Administrator off the top role.
fn roles_top_owner_plain(s: &mut State) {
    demo(s);
    set_roles(s, demo_roles(), &[]);
    own_server(s);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(ADMIN);
    s.toggle_role_permission(Permissions::ADMINISTRATOR);
}

/// Server settings → Members with the owner marked.
fn members_owner(s: &mut State) {
    members_tab(s);
    own_server(s);
}

/// The same for an owner with no roles, who can only hand the server on.
fn members_owner_plain(s: &mut State) {
    members_owner(s);
    set_roles(s, demo_roles(), &[]);
    if let Some(me) = s.servers[0].members.iter_mut().flatten().next() {
        me.roles.clear();
    }
}

/// Handing the server to someone else.
fn owner_transfer(s: &mut State) {
    members_owner(s);
    s.confirm_transfer("Hazel-uid-0000000000000000000");
}

fn role_delete(s: &mut State) {
    roles(s);
    s.confirm_delete_role(MODERATOR);
}

/// The member list split into hoisted role sections, names in role colours.
fn members(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
}

/// The member list collapsed from the chat header: the chat takes its room.
fn members_hidden(s: &mut State) {
    members(s);
    s.settings.show_members = false;
}

/// The member list with everyone who's been here before under Offline, faded, by name.
fn members_offline(s: &mut State) {
    members(s);
    demo_says(s, ServerMsg::Members(demo_members()));
}

/// The same with the Offline section folded shut.
fn members_offline_folded(s: &mut State) {
    members_offline(s);
    s.toggle_offline_members();
}

/// A plain member on a server where @everyone may not post or join voice: no management
/// controls, and the composer explains why it's off.
fn readonly(s: &mut State) {
    demo(s);
    let mut roles = demo_roles();
    roles[0].permissions = Permissions::VIEW_CHANNELS | Permissions::SPEAK;
    set_roles(s, roles, &[MEMBER]);
    s.select_text_channel(1);
}

/// The demo's channels with overrides: #announcements read-only except for Moderators (who also
/// skip its slow mode), and a #staff channel only Moderators can see.
fn demo_overrides(s: &mut State) {
    use fireside_proto::Overwrite;
    let ow = |role, allow, deny| Overwrite { role, allow, deny };
    let mut channels = s.servers[0].channels.clone();
    for c in &mut channels {
        if c.name == "announcements" {
            c.slow_mode_secs = 300;
            c.overwrites = vec![
                ow(EVERYONE_ROLE, Permissions::NONE, Permissions::SEND_MESSAGES),
                ow(MODERATOR, Permissions::SEND_MESSAGES | Permissions::BYPASS_SLOW_MODE, Permissions::NONE),
            ];
        }
    }
    let mut staff = channels.iter().find(|c| c.name == "screenshots").cloned().expect("demo channel");
    staff.id = 8;
    staff.name = "staff".into();
    staff.position = 2;
    staff.overwrites = vec![
        ow(EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS),
        ow(MODERATOR, Permissions::VIEW_CHANNELS, Permissions::NONE),
    ];
    channels.push(staff);
    demo_says(s, ServerMsg::ChannelsUpdated(channels));
}

/// The permissions dialog on #announcements, showing Moderator's overrides.
fn channel_perms(s: &mut State) {
    demo(s);
    demo_overrides(s);
    s.open_channel_dialog(channel_admin::DialogKind::ChannelPermissions(7));
    s.select_override_role(MODERATOR);
}

/// The permissions dialog with more roles overridden than fit, so the role list scrolls.
fn channel_perms_many(s: &mut State) {
    use fireside_proto::Overwrite;
    demo(s);
    demo_overrides(s);
    let names = ["Artists", "Builders", "Coaches", "Designers", "Editors", "Friends", "Guests", "Helpers", "Interns"];
    let mut roles = demo_roles();
    let mut channels = s.servers[0].channels.clone();
    let announcements = channels.iter_mut().find(|c| c.id == 7).expect("demo channel");
    for (i, name) in names.into_iter().enumerate() {
        let id = 100 + i as RoleId;
        let color = [Some(0xC77DFF), None, Some(0xF28C6B)][i % 3];
        let position = 10 + i as i32;
        roles.push(Role {
            id,
            name: name.into(),
            color,
            permissions: Permissions::NONE,
            position,
            hoist: false,
            mentionable: false,
            icon: None,
            color_end: None,
        });
        announcements.overwrites.push(Overwrite {
            role: id,
            allow: Permissions::SEND_MESSAGES,
            deny: Permissions::NONE,
        });
    }
    set_roles(s, roles, &[ADMIN]);
    demo_says(s, ServerMsg::ChannelsUpdated(channels));
    s.open_channel_dialog(channel_admin::DialogKind::ChannelPermissions(7));
    s.select_override_role(MODERATOR);
}

/// The permissions dialog on a voice channel, as a moderator who can't manage Admin.
fn channel_perms_voice(s: &mut State) {
    demo(s);
    let mut roles = demo_roles();
    roles[2].permissions |= Permissions::EDIT_CHANNELS;
    set_roles(s, roles, &[MODERATOR]);
    s.open_channel_dialog(channel_admin::DialogKind::ChannelPermissions(3));
    s.select_override_role(ADMIN);
}

/// A plain member in #announcements, which only Moderators may post in.
fn channel_readonly(s: &mut State) {
    demo(s);
    demo_overrides(s);
    set_roles(s, demo_roles(), &[MEMBER]);
    // The server only sends what they can see: no #staff.
    let server = &s.servers[0];
    let me = server.users.iter().find(|u| u.session == 1).expect("demo user").clone();
    let seen: Vec<_> = server
        .channels
        .iter()
        .filter(|c| me.channel_permissions(&server.roles, c).has(Permissions::VIEW_CHANNELS))
        .cloned()
        .collect();
    demo_says(s, ServerMsg::ChannelsUpdated(seen));
    s.select_text_channel(7);
}

/// A member who can't see a single channel here.
fn no_channels(s: &mut State) {
    demo(s);
    set_roles(s, demo_roles(), &[MEMBER]);
    demo_says(s, ServerMsg::ChannelsUpdated(Vec::new()));
}

/// A browser's first visit: what do you want to be known as?
fn welcome(s: &mut State) {
    add_page(s);
    s.open_welcome();
}

/// The same, after Continue with nothing typed.
fn welcome_error(s: &mut State) {
    welcome(s);
    s.submit_welcome();
}

/// A member who can only see voice channels.
fn no_text_channels(s: &mut State) {
    demo(s);
    set_roles(s, demo_roles(), &[MEMBER]);
    let voice: Vec<_> =
        s.servers[0].channels.iter().filter(|c| c.kind == fireside_proto::ChannelKind::Voice).cloned().collect();
    demo_says(s, ServerMsg::ChannelsUpdated(voice));
}

/// Server settings → Members as an admin: online people first, then the offline ones by rank.
fn members_tab(s: &mut State) {
    demo(s);
    s.open_server_settings(ServerTab::Members);
    demo_says(s, ServerMsg::Members(demo_members()));
}

/// Thirty members, seven of them online (the demo's users), with mixed roles, join methods and
/// security levels: enough for the Members table to page.
fn demo_members() -> Vec<fireside_proto::Member> {
    use fireside_proto::JoinMethod;
    let now = state::unix_now();
    let day = 86_400;
    let key = |key: &str, group: &str| JoinMethod::PrivilegeKey { key: key.into(), group: group.into() };
    let member =
        |nick: &str, roles: &[RoleId], ago: i64, joined: i64, level: u8, how: JoinMethod| fireside_proto::Member {
            uid: demo_uid(nick),
            nickname: nick.into(),
            avatar: None,
            roles: roles.to_vec(),
            first_seen: joined,
            last_seen: now - ago,
            banned: false,
            security_level: level,
            joined_via: how,
        };
    let invite = || JoinMethod::Invite;
    let unknown = || JoinMethod::Unknown;
    vec![
        member("ember", &[ADMIN, MEMBER], 0, 1_735_689_600 + 41 * day, 24, key("f3a9c1d0", "admin")),
        member("Juniper", &[MODERATOR, MEMBER], 0, 1_735_689_600 + 82 * day, 16, key("7be2045a", "moderator")),
        member("kestrel", &[MEMBER], 0, 1_735_689_600 + 123 * day, 12, invite()),
        member("Moss", &[], 0, 1_735_689_600 + 164 * day, 8, invite()),
        member("Bramble", &[MEMBER], 0, 1_735_689_600 + 246 * day, 10, invite()),
        member("Wren", &[MODERATOR], 0, 1_735_689_600 + 205 * day, 14, key("c09d7e31", "moderator")),
        member("Hazel", &[ADMIN], 26 * 3600, 1_704_067_200, 20, unknown()),
        member("Thistle", &[MODERATOR, MEMBER], 3 * 3600, 1_717_200_000, 9, unknown()),
        member("Rook", &[MEMBER], 2 * day, now - 40 * day, 8, invite()),
        member("Sorrel", &[], 19 * day, now - 21 * day, 8, invite()),
        member("Fennel", &[MEMBER], 5 * day, now - 9 * day, 11, invite()),
        member("Alder", &[MEMBER], 12 * 3600, now - 300 * day, 15, invite()),
        member("Briar", &[], 45 * day, now - 120 * day, 8, invite()),
        member("Cedar", &[MEMBER], 3 * day, now - 200 * day, 13, key("5a11e0bb", "member")),
        member("Dunlin", &[], 95 * day, now - 400 * day, 8, unknown()),
        member("Elderberry Wintersong of the Northern Reaches", &[MEMBER], 7 * day, now - 60 * day, 9, invite()),
        member("Finch", &[MEMBER], 20 * 60, now - 30 * day, 10, invite()),
        member("Gorse", &[], 200 * day, now - 500 * day, 8, unknown()),
        member("Heron", &[MODERATOR], 4 * 3600, now - 250 * day, 18, key("9e8d7c6b", "moderator")),
        member("Ivy", &[MEMBER], 33 * day, now - 90 * day, 8, invite()),
        member("Jay", &[], 380 * day, now - 700 * day, 8, unknown()),
        member("Kite", &[MEMBER], 6 * day, now - 15 * day, 12, invite()),
        member("Larch", &[], 14 * day, now - 16 * day, 8, invite()),
        member("Merlin", &[MEMBER], 2 * 3600, now - 330 * day, 21, invite()),
        member("Nettle", &[], 150 * day, now - 160 * day, 8, invite()),
        member("Osprey", &[MEMBER], 9 * day, now - 45 * day, 10, key("3f2e1d0c", "member")),
        member("Plover", &[], 60 * day, now - 61 * day, 8, invite()),
        member("Quail", &[MEMBER], day + 3600, now - 75 * day, 9, invite()),
        member("Rowan", &[], 240 * day, now - 260 * day, 8, unknown()),
        member("Sedge", &[MEMBER], 11 * day, now - 100 * day, 11, invite()),
    ]
}

/// The Members tab for a moderator who may assign roles: admins and fellow moderators are
/// read-only, and only Member can be given. Sorted by last seen, on page two.
fn members_mod(s: &mut State) {
    members_tab(s);
    let mut roles = demo_roles();
    roles[2].permissions |= Permissions::ASSIGN_ROLES;
    set_roles(s, roles, &[MODERATOR]);
    let mut me = demo_members().remove(0);
    me.roles = vec![MODERATOR];
    demo_says(s, ServerMsg::MemberUpdated(me));
    s.sort_members_by(state::MemberColumn::LastSeen);
    s.set_member_page(1);
}

/// A few members ticked, so the bulk bar shows, and a prune notice.
fn members_bulk(s: &mut State) {
    members_tab(s);
    for nick in ["kestrel", "Moss", "Bramble", "Rook"] {
        s.toggle_member_selected(&demo_uid(nick));
    }
    demo_says(s, ServerMsg::PruneResult { count: 3, dry_run: false });
}

/// The prune dialog with a count back for its options.
fn members_prune(s: &mut State) {
    members_tab(s);
    s.open_prune();
    s.set_prune_options(state::PruneOptions { days: 90, include_roles: false });
    // Answers for the first (30 day) dry run and then the 90 day one, in order.
    for count in [9, 5] {
        demo_says(s, ServerMsg::PruneResult { count, dry_run: true });
    }
}

/// Kicking someone, from any of the menus, with a reason typed in.
fn kick_dialog(s: &mut State) {
    members_offline(s);
    s.open_moderation(bans::Action::Kick, &demo_uid("Juniper"));
    s.moderation_reason = rune::TextEdit::new("Take a breather and come back tomorrow");
}

/// Banning someone who isn't connected.
fn ban_dialog(s: &mut State) {
    members_offline(s);
    s.open_moderation(bans::Action::Ban, &demo_uid("Rook"));
}

/// The longest name, and more of a reason than fits.
fn ban_dialog_long(s: &mut State) {
    members_offline(s);
    s.open_moderation(bans::Action::Ban, &demo_uid("Elderberry Wintersong of the Northern Reaches"));
    s.moderation_reason = rune::TextEdit::new("Posting the same link in every channel, again. ".repeat(5));
}

/// They were promoted while the dialog was open.
fn ban_dialog_refused(s: &mut State) {
    members_offline(s);
    s.open_moderation(bans::Action::Ban, &demo_uid("Rook"));
    s.moderation_reason = rune::TextEdit::new("spam");
    let mut rook = demo_members().into_iter().find(|m| m.nickname == "Rook").expect("a demo member");
    rook.roles = vec![ADMIN];
    demo_says(s, ServerMsg::MemberUpdated(rook));
}

/// Server settings → Bans: every mix of what's known about a ban.
fn demo_bans() -> Vec<fireside_proto::bans::Ban> {
    use fireside_proto::bans::{Ban, BannedBy, MAX_REASON_CHARS};
    let now = state::unix_now();
    let ban = |nick: &str, roles: &[RoleId], reason: &str, ago: Option<i64>, by: Option<&str>| Ban {
        uid: demo_uid(nick),
        nickname: nick.into(),
        avatar: None,
        roles: roles.to_vec(),
        reason: reason.into(),
        at: ago.map(|ago| now - ago),
        by: by.map(|by| BannedBy { uid: demo_uid(by), nickname: by.into() }),
    };
    let long =
        "Posted **the same link** in every channel after being asked to stop twice, then pinged @everyone about it. ";
    let long: String = long.repeat(3).chars().take(MAX_REASON_CHARS).collect();
    vec![
        ban("Magpie", &[MEMBER], "Spam", Some(2 * 3600), Some("Juniper")),
        ban("Shrike of the Unreasonably Long Name", &[MODERATOR, MEMBER], &long, Some(9 * 86_400), Some("ember")),
        ban("Cuckoo", &[], "", Some(70 * 86_400), Some("Wren")),
        ban("Jackdaw", &[ADMIN], "Handed out admin keys", Some(200 * 86_400), Some("Hazel")),
        ban("Starling", &[], "Raided us in the spring", None, None),
        ban("Crow", &[], "", None, None),
    ]
}

fn show_bans(s: &mut State, bans: Vec<fireside_proto::bans::Ban>) {
    members_offline(s);
    s.open_server_settings(ServerTab::Bans);
    demo_says(s, ServerMsg::Bans { after: None, bans, next: None });
}

fn ban_list(s: &mut State) {
    show_bans(s, demo_bans());
}

fn ban_list_empty(s: &mut State) {
    show_bans(s, Vec::new());
}

fn ban_list_loading(s: &mut State) {
    members_offline(s);
    s.open_server_settings(ServerTab::Bans);
}

/// More bans than are drawn at once.
fn ban_list_many(s: &mut State) {
    let bans = (0..180).flat_map(|i| {
        demo_bans().into_iter().take(1).map(move |b| fireside_proto::bans::Ban {
            uid: demo_uid(&format!("Magpie{i}")),
            nickname: format!("Magpie{i}"),
            at: b.at.map(|at| at - i * 40_000),
            ..b
        })
    });
    show_bans(s, bans.collect());
}

fn ban_list_no_match(s: &mut State) {
    ban_list(s);
    s.form_mut().ban_filter = rune::TextEdit::new("penguin");
}

/// Lifting a ban says which roles come back.
fn unban_dialog(s: &mut State) {
    ban_list(s);
    s.open_moderation(bans::Action::Unban, &demo_uid("Shrike of the Unreasonably Long Name"));
}

/// Server settings → Audit log: every kind of entry, the longest that fit, and ones from a newer
/// server.
fn demo_audit() -> Vec<fireside_proto::audit::AuditEntry> {
    use fireside_proto::audit::{ALLOW, AuditChange, AuditEntry, AuditField, AuditKind, AuditSubject, DENY, INHERIT};
    let now = state::unix_now();
    let person = |nick: &str| AuditSubject { id: demo_uid(nick), name: nick.into() };
    let thing = |name: &str| AuditSubject { id: "7".into(), name: name.into() };
    let change = |field, old: &str, new: &str| AuditChange {
        field,
        permission: Permissions::NONE,
        old: old.into(),
        new: new.into(),
    };
    let allow =
        |permission, old: &str, new: &str| AuditChange { permission, ..change(AuditField::Permission, old, new) };
    let entry = |by: &str, kind, target| AuditEntry {
        id: 0,
        at: now,
        by: person(by),
        kind,
        target,
        channel: None,
        place: None,
        role: None,
        reason: String::new(),
        changes: Vec::new(),
    };
    let by_itself = |what: &str, kind, target| AuditEntry {
        by: AuditSubject { id: String::new(), name: what.into() },
        ..entry("", kind, target)
    };
    let channel = |by: &str, kind, name: &str, changes| AuditEntry {
        channel: Some(ChannelKind::Text),
        changes,
        ..entry(by, kind, thing(name))
    };
    let voice = |e: AuditEntry| AuditEntry { channel: Some(ChannelKind::Voice), ..e };
    let long = "Shrike of the Unreasonably Long";
    let topic = "Plans for the weekend, what to bring, and who drives. Ask before you add to the list. ".repeat(3);
    let solid = "W".repeat(fireside_proto::MAX_CHANNEL_NAME_CHARS);
    let reason =
        "Posted **the same link** in every channel after being asked to stop, then pinged @everyone. ".repeat(2);
    use AuditField::{Bitrate, Category, Name, SlowMode, Timeout, Topic};
    let entries = vec![
        AuditEntry { reason: "Spam".into(), ..entry("Juniper", AuditKind::Ban, person("Rook")) },
        channel("Juniper", AuditKind::ChannelUpdated, "lobby", vec![change(Name, "general", "lobby")]),
        channel("ember", AuditKind::ChannelUpdated, "lobby", vec![change(Topic, "", "Say hi when you join")]),
        channel("Juniper", AuditKind::ChannelMoved, "raids", vec![change(Category, "Games", "Archive")]),
        AuditEntry {
            role: Some(thing("Members")),
            ..channel(
                "Juniper",
                AuditKind::ChannelPermissions,
                "staff",
                vec![
                    allow(Permissions::VIEW_CHANNELS, INHERIT, DENY),
                    allow(Permissions::SEND_MESSAGES, ALLOW, INHERIT),
                    allow(Permissions(1 << 63), DENY, ALLOW),
                ],
            )
        },
        AuditEntry {
            role: Some(thing("@everyone")),
            ..voice(channel(
                "ember",
                AuditKind::ChannelPermissions,
                "Lounge",
                vec![allow(Permissions::SPEAK, INHERIT, DENY)],
            ))
        },
        AuditEntry {
            reason: "Take a breather".into(),
            changes: vec![change(Timeout, "0", "3600")],
            ..entry("Juniper", AuditKind::TimedOut, person("Finch"))
        },
        AuditEntry {
            changes: vec![change(Timeout, "300", "0")],
            ..by_itself("The server", AuditKind::TimeoutEnded, person("Moss"))
        },
        AuditEntry { reason, ..entry(long, AuditKind::Kick, person("Elderberry Wintersong of the Nor")) },
        channel(
            long,
            AuditKind::ChannelUpdated,
            &solid,
            vec![change(Name, "weekend", &solid), change(Topic, &topic, &"w".repeat(300)), change(SlowMode, "0", "90")],
        ),
        entry("Wren", AuditKind::Unban, person("Magpie")),
        voice(channel("Wren", AuditKind::ChannelCreated, "Late night", Vec::new())),
        voice(channel("Wren", AuditKind::ChannelUpdated, "Lounge", vec![change(Bitrate, "64000", "96000")])),
        channel("Wren", AuditKind::ChannelUpdated, "lobby", vec![change(SlowMode, "30", "0")]),
        channel("Wren", AuditKind::ChannelDeleted, "old-stuff", Vec::new()),
        channel("Wren", AuditKind::ChannelMoved, "lobby", Vec::new()),
        entry("Hazel", AuditKind::CategoryCreated, thing("Games")),
        AuditEntry {
            changes: vec![change(Name, "Games", "Play")],
            ..entry("Hazel", AuditKind::CategoryRenamed, thing("Play"))
        },
        entry("Hazel", AuditKind::CategoryDeleted, thing("Archive")),
        entry("Hazel", AuditKind::CategoryMoved, thing("Play")),
        channel("Hazel", AuditKind::ChannelUpdated, "lobby", vec![change(AuditField::Unknown, "1", "2")]),
        entry("Hazel", AuditKind::Unknown, thing("")),
        channel("", AuditKind::ChannelDeleted, "", Vec::new()),
    ];
    let newest = entries.len() as i64;
    let numbered = (0..).zip(entries);
    numbered.map(|(i, e)| AuditEntry { id: newest - i, at: now - 40 - i * i * 2_500, ..e }).collect()
}

/// The open Audit log tab, before its first page.
fn audit_log_loading(s: &mut State) {
    members_offline(s);
    s.open_server_settings(ServerTab::Audit);
}

fn show_audit(s: &mut State, filter: AuditFilter, entries: Vec<fireside_proto::audit::AuditEntry>, next: Option<i64>) {
    audit_log_loading(s);
    s.filter_audit(filter);
    demo_says(s, ServerMsg::AuditLog { before: None, filter, entries, next });
}

fn audit_log(s: &mut State) {
    show_audit(s, AuditFilter::All, demo_audit(), None);
}

/// Older entries wait to be asked for.
fn audit_log_more(s: &mut State) {
    let mut entries = demo_audit();
    entries.truncate(4);
    let next = entries.last().map(|e| e.id);
    show_audit(s, AuditFilter::All, entries, next);
}

fn audit_log_more_failed(s: &mut State) {
    audit_log_more(s);
    s.fetch_audit(0);
    demo_says(s, ServerMsg::Error { message: "You're asking for pages too quickly.".into() });
}

fn audit_log_channels(s: &mut State) {
    let mut entries = demo_audit();
    entries.retain(|e| AuditFilter::Channels.includes(e.kind));
    show_audit(s, AuditFilter::Channels, entries, None);
}

/// What was decided about messages AutoMod held, and changes to its list.
fn audit_log_automod(s: &mut State) {
    use fireside_proto::audit::{AuditChange, AuditEntry, AuditField, AuditKind, AuditSubject};
    let person = |nick: &str| AuditSubject { id: demo_uid(nick), name: nick.into() };
    let word = |old: &str, new: &str| AuditChange {
        field: AuditField::Word,
        permission: Permissions::NONE,
        old: old.into(),
        new: new.into(),
    };
    let blank = demo_audit().remove(0);
    let entry = |by: &str, kind, target: &str, changes| AuditEntry {
        by: person(by),
        kind,
        target: person(target),
        channel: Some(ChannelKind::Text),
        place: Some(AuditSubject { id: "1".into(), name: "general".into() }),
        reason: String::new(),
        changes,
        ..blank.clone()
    };
    let more = AuditChange { field: AuditField::MoreWords, ..word("0", "14") };
    let entries = vec![
        entry("Juniper", AuditKind::HeldDeclined, "Fennel", vec![word("", "free money"), word("", "casino*")]),
        entry("Wren", AuditKind::HeldApproved, "Moss", vec![word("", "crypto")]),
        AuditEntry {
            channel: Some(ChannelKind::Voice),
            place: Some(AuditSubject { id: "3".into(), name: "Lounge".into() }),
            ..entry("Bramble", AuditKind::HeldWithdrawn, "Bramble", vec![word("", "giveaway")])
        },
        entry("ember", AuditKind::AutomodWords, "", vec![word("", "crypto")]),
        entry(
            "ember",
            AuditKind::AutomodWords,
            "",
            vec![word("nft", ""), word("", "casino*"), word("", "giveaway"), more],
        ),
    ];
    let numbered = (0..).zip(entries);
    let entries = numbered.map(|(i, e)| AuditEntry { id: 90 - i, at: blank.at - i * i * 3_000, ..e }).collect();
    show_audit(s, AuditFilter::Automod, entries, None);
}

/// Kicks, bans and timeouts: every way one starts and ends, also with nobody behind it.
fn audit_log_members(s: &mut State) {
    use fireside_proto::audit::{AuditChange, AuditEntry, AuditField, AuditKind, AuditSubject};
    let person = |nick: &str| AuditSubject { id: demo_uid(nick), name: nick.into() };
    let mut entries = demo_audit();
    entries.retain(|e| AuditFilter::Members.includes(e.kind));
    let blank = AuditEntry { reason: String::new(), changes: Vec::new(), ..entries[0].clone() };
    let secs = |field, old: u32, new: u32| AuditChange {
        field,
        permission: Permissions::NONE,
        old: old.to_string(),
        new: new.to_string(),
    };
    let timeout = |by: &str, kind, target: &str, was, is, left: Option<u32>| AuditEntry {
        by: if by.starts_with("The server") { AuditSubject { id: String::new(), name: by.into() } } else { person(by) },
        kind,
        target: person(target),
        changes: std::iter::once(secs(AuditField::Timeout, was, is))
            .chain(left.map(|left| secs(AuditField::TimeoutLeft, left, 0)))
            .collect(),
        ..blank.clone()
    };
    use AuditKind::{TimedOut, TimeoutLifted};
    let long = "Elderberry Wintersong of the Nor";
    entries.extend([
        timeout("Wren", TimeoutLifted, "Heron", 86_400, 0, Some(5 * 3600 + 1200)),
        AuditEntry { reason: "Still at it".into(), ..timeout("Hazel", TimedOut, "Heron", 3600, 86_400, Some(20 * 60)) },
        AuditEntry {
            reason: "Spam from a hacked account".into(),
            ..timeout("The server's host", TimedOut, "Rook", 0, 7 * 86_400, None)
        },
        timeout("The server's host", TimeoutLifted, long, 28 * 86_400, 0, Some(27 * 86_400 + 3 * 3600)),
    ]);
    let newest = entries.len() as i64;
    let numbered = (0..).zip(entries);
    let at = state::unix_now();
    let entries = numbered.map(|(i, e)| AuditEntry { id: newest - i, at: at - 40 - i * i * 4_000, ..e }).collect();
    show_audit(s, AuditFilter::Members, entries, None);
}

fn audit_log_empty(s: &mut State) {
    show_audit(s, AuditFilter::All, Vec::new(), None);
}

fn audit_log_failed(s: &mut State) {
    audit_log_loading(s);
    demo_says(s, ServerMsg::Error { message: "You're asking for pages too quickly.".into() });
}

/// #general with room between its messages, for one that's waiting.
fn automod_chat(s: &mut State) {
    members_offline(s);
    for m in s.servers[0].messages.get_mut(&1).into_iter().flatten() {
        (m.id, m.sent_at) = (m.id * 10, m.id * 300);
    }
}

fn demo_held(id: i64, nick: &str, body: &str, words: &[&str]) -> fireside_proto::automod::HeldMessage {
    let words = words.iter().map(|w| w.to_string()).collect();
    fireside_proto::automod::HeldMessage { message: chat_message(id, nick, id * 30, body, None), words }
}

/// Messages waiting for you to decide: one between others, one last with a file, and one in
/// another channel.
fn automod_held(s: &mut State) {
    automod_chat(s);
    let middle = demo_held(25, "Fennel", "get your **free money** at totally-real.example", &["free money"]);
    let words = ["free money", "casino*", "giveaway", "crypto"];
    let long = "Giveaway! Free money from the casinos, paid in crypto. ".repeat(4);
    let mut last = demo_held(55, "Moss", &long, &words);
    last.message.attachments = vec![demo_attachment(3, "winners.zip", "application/zip", 21_400)];
    let mut elsewhere = demo_held(56, "Fennel", "free money", &["free money"]);
    elsewhere.message.channel = 2;
    demo_says(s, ServerMsg::HeldMessages(vec![middle, last, elsewhere]));
}

/// Your own, when you aren't a moderator, and another that was declined.
fn automod_author(s: &mut State) {
    automod_chat(s);
    set_roles(s, demo_roles(), &[MEMBER]);
    let declined = demo_held(54, "ember", "giveaway", &[]);
    demo_says(s, ServerMsg::MessageHeld(declined.clone()));
    demo_says(s, ServerMsg::MessageHeld(demo_held(55, "ember", "anyone want this giveaway code?", &[])));
    demo_says(
        s,
        ServerMsg::HeldReviewed(fireside_proto::automod::HeldReview {
            channel: 1,
            message: 54,
            author_uid: declined.message.author_uid,
            outcome: fireside_proto::automod::HeldOutcome::Declined,
        }),
    );
}

/// Waiting further back than what's on screen.
fn automod_bar(s: &mut State) {
    automod_chat(s);
    let page = (100..160).map(|id| chat_message(id, "Juniper", id * 30, "still here", None)).collect();
    s.servers[0].messages.insert(1, page);
    let held = |id| demo_held(id, "Fennel", "free money", &["free money"]);
    demo_says(s, ServerMsg::HeldMessages(vec![held(25), held(26)]));
}

fn automod_words_loading(s: &mut State) {
    members_offline(s);
    s.open_server_settings(ServerTab::Automod);
}

fn automod_words(s: &mut State) {
    automod_words_loading(s);
    let long = "a phrase that is as long as a server will take, sixty chars";
    let words = ["casino*", "crypto", "free money", "giveaway", long];
    demo_says(s, ServerMsg::AutomodWords(words.map(str::to_owned).to_vec()));
}

fn automod_words_empty(s: &mut State) {
    automod_words_loading(s);
    demo_says(s, ServerMsg::AutomodWords(Vec::new()));
}

fn automod_words_failed(s: &mut State) {
    automod_words_loading(s);
    demo_says(s, ServerMsg::Error { message: "You're doing that too quickly.".into() });
}

fn demo_disconnects(s: &mut State) {
    let event = ServerEvent::Disconnected { reason: "removed by an admin".into() };
    s.apply(fireside_core::Event::Server { server: 1, event });
}

fn demo_removes(s: &mut State, reason: &str, banned: bool) {
    demo_says(s, ServerMsg::Kicked { reason: reason.into(), banned });
    demo_disconnects(s);
}

/// The card of someone who isn't connected, who can still be banned.
fn ban_offline_card(s: &mut State) {
    members_offline(s);
    s.open_offline_card(
        demo_uid("Alder"),
        "Alder".into(),
        format!("member-offline-{}", demo_uid("Alder")),
        rune::Side::Left,
    );
}

/// Kicked with a reason: what and why, in the chat's place.
fn kicked(s: &mut State) {
    members_offline(s);
    demo_removes(s, "Take a breather and come back tomorrow", false);
}

/// Banned with no reason given.
fn banned(s: &mut State) {
    members_offline(s);
    demo_removes(s, "", true);
}

/// Turned away when connecting, with the longest reason, from a server with a long name.
fn banned_long(s: &mut State) {
    members_offline(s);
    s.servers[0].bookmark.name = "The Northern Reaches Birdwatching and Raid Planning Society".into();
    let reason = demo_bans().swap_remove(1).reason;
    s.apply(fireside_core::Event::Server {
        server: 1,
        event: ServerEvent::Rejected(fireside_proto::RejectReason::Banned { reason }),
    });
    demo_disconnects(s);
}

/// A server that lets nobody in who hasn't signed in with its provider.
fn sign_in_needed(s: &mut State) {
    members_offline(s);
    let (provider, url) = ("cubityfir.st".into(), "https://chat.example/auth/start?ticket=a".into());
    s.apply(fireside_core::Event::Server {
        server: 1,
        event: ServerEvent::Rejected(fireside_proto::RejectReason::SignInRequired { provider, url }),
    });
    demo_disconnects(s);
}

/// The browser is open.
fn sign_in_waiting(s: &mut State) {
    sign_in_needed(s);
    s.servers[0].sign_in.step = sign_in::Step::InBrowser;
}

/// The provider said no.
fn sign_in_failed(s: &mut State) {
    sign_in_waiting(s);
    let answer = fireside_core::sign_in::Answer::Denied;
    s.apply(fireside_core::Event::Server { server: 1, event: ServerEvent::SignInBack(answer) });
}

fn demo_offers_sign_in(s: &mut State, account: Option<&str>) {
    members_offline(s);
    let offer = fireside_proto::sign_in::SignIn {
        provider: "cubityfir.st".into(),
        required: false,
        account: account.map(str::to_owned),
        backup: None,
    };
    demo_says(s, ServerMsg::SignIn(offer));
    s.open_server_settings(ServerTab::Local);
}

/// A server where signing in is up to you.
fn sign_in_account(s: &mut State) {
    demo_offers_sign_in(s, None);
}

fn sign_in_account_in(s: &mut State) {
    demo_offers_sign_in(s, Some("Ember Hollis"));
}

/// The demo server has a sealed copy of your identity.
fn recovery_made(s: &mut State) {
    sign_in_account_in(s);
    recovery::demo_made(s);
}

/// A new recovery code, shown once.
fn recovery_save(s: &mut State) {
    sign_in_account_in(s);
    recovery::demo_save(s);
}

/// Coming back in the browser: first, whether you trust the site.
fn recovery_trust(s: &mut State) {
    sign_in_needed(s);
    recovery::demo_trust(s);
}

/// On a new device: the account has been here before.
fn recovery_found(s: &mut State) {
    sign_in_needed(s);
    recovery::demo_found(s, "");
}

fn recovery_found_wrong(s: &mut State) {
    sign_in_needed(s);
    recovery::demo_found(s, "60RK-4CSM-6MV3-EE1S-C5H6-6S35-CR75");
    s.restore_identity();
}

/// What the server says they looked like.
fn recovery_profile(s: &mut State) {
    sign_in_needed(s);
    recovery::demo_profile(s);
}

/// Banned from one server while looking at another.
fn banned_elsewhere(s: &mut State) {
    members_offline(s);
    s.select(2);
    demo_removes(s, "Spam", true);
}

/// Deleting someone else's message asks first, with a preview.
fn message_delete(s: &mut State) {
    members(s);
    s.request_delete_message(1, 1, false);
}

/// The pointer over your own message shows its delete action.
fn message_hover(s: &mut State) {
    members(s);
    s.hovered_message = Some(4);
}

/// Editing your own message in place, under messages already edited (one text, one big emoji).
fn message_edit(s: &mut State) {
    message_stack(s);
    let list = s.servers[0].messages.get_mut(&1).unwrap();
    for id in [3, 4] {
        list[id - 1].edited_at = Some(200);
    }
    let mut field = rune::TextEdit::new("I'll write up the levels in #rules tonight");
    field.focused = true;
    s.edit = editing::Editing { target: Some((1, 1, 7)), field, opened: String::new() };
    s.hovered_message = Some(6);
}

/// Someone pinged you: highlighted messages, mention chips, and unread badges on another
/// channel and server.
fn mentions(s: &mut State) {
    members(s);
    let message = |id, nick: &str, body: &str| chat_message(id, nick, 0, body, None);
    let pinging = |mut m: TextMessage, who: &[&str]| {
        m.pings = who.iter().map(|n| demo_uid(n)).collect();
        m
    };
    let server = &mut s.servers[0];
    let list = server.messages.entry(1).or_default();
    list.push(pinging(message(6, "Juniper", "ember: are you hosting tonight or should I?"), &["ember"]));
    list.push(pinging(
        message(7, "kestrel", "I can if @Juniper doesn't mind, but @ember has the better connection"),
        &["Juniper", "ember"],
    ));
    list.push(pinging(message(8, "ember", "@kestrel go for it, I'll join late"), &["kestrel"]));
    let mut here = message(9, "Juniper", "@here raid starts in 10, get in Lounge");
    here.mass = Some(fireside_proto::MassMention::Here);
    list.push(here);
    // Without the permission it's plain text and pings nobody.
    list.push(message(10, "Fennel", "@everyone look at this"));
    // Role pings: a role you're in highlights, one you aren't in only gets the chip.
    let mut mods = message(11, "Wren", "@Moderator can someone check the voice settings?");
    mods.role_pings = vec![MODERATOR];
    list.push(mods);
    let mut members = message(12, "Juniper", "@Member vote on the new schedule before Friday");
    members.role_pings = vec![MEMBER];
    list.push(members);
    server.here_live.insert(9);
    behind(server, 2, 3, 3);
    behind(&mut s.servers[2], 1, 1, 1);
}

/// `unread` messages in `channel` since you last looked, `mentions` of them mentioning you.
fn behind(server: &mut state::Server, channel: i64, unread: u32, mentions: u32) {
    let first_unread = Some(1_000);
    let read = fireside_proto::ChannelRead { channel, latest: 2_000, read: 999, first_unread, unread, mentions };
    let channel = fireside_proto::Channel {
        id: channel,
        name: String::new(),
        kind: fireside_proto::ChannelKind::Text,
        position: 0,
        voice: Default::default(),
        topic: String::new(),
        category: None,
        slow_mode_secs: 0,
        overwrites: Vec::new(),
    };
    server.reads.counted(&[read], &[channel]);
}

/// New messages in #announcements and #screenshots since you looked, one of them pinging you.
fn unread(s: &mut State) {
    demo(s);
    let server = &mut s.servers[0];
    behind(server, 7, 4, 0);
    behind(server, 2, 12, 1);
    // Nothing that mentions you there, only the short pill beside it.
    behind(&mut s.servers[1], 1, 2, 0);
}

/// Back after a night away: #general opened, with a line where the unread messages begin and the
/// bar that leads there.
fn unread_line(s: &mut State) {
    unread_far(s);
    let list = s.servers[0].messages.get_mut(&1).unwrap();
    for (i, m) in list.iter_mut().enumerate() {
        m.id = 990 + i as i64;
    }
    // All but the first few are new.
    s.servers[0].reads.line = Some(reads::Line { channel: 1, first: 993, count: 9, hidden: false });
}

/// More unread messages than are loaded: only the bar shows how many.
fn unread_far(s: &mut State) {
    unread(s);
    s.select_text_channel(1);
    let now = state::unix_now();
    let lines = [
        ("Wren", "anyone up for the lava level?"),
        ("Rook", "tomorrow maybe"),
        ("Juniper", "I'll be there around eight"),
        ("Heron", "Morning! I tidied up the shared chest, potions are on the left now"),
        ("Wren", "thank you!!"),
        ("Fennel", "does anyone still have the map from last week?"),
        ("Rook", "it's in #screenshots, scroll up a bit"),
        ("Juniper", "Pinned it too"),
        ("Heron", "We could split into two groups of four and try the left side first"),
        ("Wren", "left side it is"),
        ("Fennel", "I can bring two more people if there's room"),
        ("Juniper", "There's always room"),
    ];
    let list = lines
        .iter()
        .enumerate()
        .map(|(i, (who, body))| chat_message(1_100 + i as i64, who, now - 7_200 + i as i64 * 500, body, None));
    s.servers[0].messages.insert(1, list.collect());
    s.servers[0].reads.line = Some(reads::Line { channel: 1, first: 1_000, count: 100, hidden: false });
}

/// After "Jump to first unread", with the messages around it.
fn unread_jumped(s: &mut State) {
    unread_line(s);
    s.servers[0].detached.insert(1, 0);
    s.hide_new_bar();
    s.replies.flash = Some((replies::row_key(993), i64::MAX));
}

/// The list of mentions: by name, by role, `@everyone` and an `@here`, two of them unread.
fn mentions_list(s: &mut State) {
    unread(s);
    s.select_text_channel(1);
    // As if it had just been counted.
    behind(&mut s.servers[0], 2, 12, 2);
    s.toggle_mentions();
    let now = state::unix_now();
    let mut found = vec![
        chat_message(
            1_900,
            "Juniper",
            now - 1_900,
            "@ember is this the spot you meant? The bridge is on the right",
            None,
        ),
        chat_message(1_200, "Heron", now - 9 * 3600, "@Moderator could someone pin the new map?", None),
        chat_message(700, "Wren", now - 2 * 86_400, "@everyone raid night moves to **Friday, 20:00** this week", None),
        chat_message(400, "Rook", now - 16 * 86_400, "@here one more for the lava level, starting now", None),
    ];
    for m in &mut found[..2] {
        m.channel = 2;
    }
    found[0].pings = vec!["ember-uid-0000000000000000000".into()];
    found[0].attachments = vec![demo_attachment(8, "bridge.png", "image/png", 412_300)];
    found[1].role_pings = vec![MODERATOR];
    found[2].mass = Some(fireside_proto::MassMention::Everyone);
    found[3].mass = Some(fireside_proto::MassMention::Here);
    let list = fireside_proto::ServerMsg::Mentions { id: s.mentions.asked, messages: found, next: Some(400) };
    s.mentions_saw(0, &list);
}

/// Only the unread ones, with nothing left.
fn mentions_unread(s: &mut State) {
    mentions_list(s);
    s.mark_all_read(0, None);
    s.set_mentions_unread(true);
    let none = fireside_proto::ServerMsg::Mentions { id: s.mentions.asked, messages: Vec::new(), next: None };
    s.mentions_saw(0, &none);
}

/// Nobody has mentioned you yet, and nothing is unread.
fn mentions_none(s: &mut State) {
    members(s);
    s.toggle_mentions();
    let none = fireside_proto::ServerMsg::Mentions { id: s.mentions.asked, messages: Vec::new(), next: None };
    s.mentions_saw(0, &none);
}

/// Settings on Night Owls and its channels, as a member with no special permissions.
fn notifications(s: &mut State) {
    use fireside_core::notifications::Level;
    use notify::Change;
    demo(s);
    set_roles(s, demo_roles(), &[MEMBER]);
    s.change_notify(1, None, Change::IgnoreMass(Some(true)));
    s.change_notify(1, Some(7), Change::Level(Some(Level::All)));
    s.change_notify(1, Some(2), Change::ForAWhile(Level::Nothing, 60));
    s.open_server_settings(ServerTab::Notifications);
}

/// The whole server muted for a while, over what its channels have set.
fn notifications_muted(s: &mut State) {
    use fireside_core::notifications::Level;
    notifications(s);
    s.change_notify(1, None, notify::Change::ForAWhile(Level::Nothing, 8 * 60));
}

/// On Do Not Disturb, with a temporary level that isn't a mute, and settings left on channels
/// that aren't there any more.
fn notifications_channels(s: &mut State) {
    use fireside_core::notifications::Level;
    use notify::Change;
    presence(s);
    s.change_notify(1, None, Change::ForAWhile(Level::All, 3 * 60));
    s.change_notify(1, Some(1), Change::Level(Some(Level::Nothing)));
    s.change_notify(1, Some(6), Change::IgnoreMass(Some(true)));
    s.change_notify(1, Some(98), Change::Level(Some(Level::All)));
    s.change_notify(1, Some(99), Change::Level(Some(Level::Nothing)));
    s.open_server_settings(ServerTab::Notifications);
}

/// Muted channels in the sidebar, one with an unread mention, and the bell over the chat.
fn notifications_chat(s: &mut State) {
    use fireside_core::notifications::Level;
    use notify::Change;
    unread(s);
    s.change_notify(1, Some(1), Change::ForAWhile(Level::Nothing, 60));
    s.change_notify(1, Some(2), Change::Level(Some(Level::Nothing)));
    s.servers[0].text_channel = Some(1);
}

/// Catching up in a muted channel, beside another: what was missed is still counted, and the bell
/// shares the header with everything else there.
fn notifications_catch_up(s: &mut State) {
    use fireside_core::notifications::Level;
    use notify::Change;
    unread_line(s);
    s.change_notify(1, Some(1), Change::ForAWhile(Level::Nothing, 60));
    s.change_notify(1, Some(2), Change::Level(Some(Level::Nothing)));
}

/// Two people online are called kestrel and the draft pings "kestrel": sending asks which.
fn mention_who(s: &mut State) {
    members(s);
    let server = &mut s.servers[0];
    let mut twin = server.users.iter().find(|u| u.nickname == "kestrel").cloned().unwrap();
    twin.session = 40;
    twin.uid = "Zt8kQe2NvR4mXw7bLc9fYa3pHs5".into();
    twin.roles = Vec::new();
    twin.voice_channel = None;
    server.users.push(twin);
    s.draft = rune::TextEdit::new("kestrel: can you host tonight?");
    s.draft.set_caret(s.draft.text.len());
    s.draft.focused = true;
    s.send_draft();
}

/// The "Send later" menu open over a finished draft, with a custom time typed in.
fn send_later(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    s.chat.picker = None;
    s.draft = rune::TextEdit::new("Raid starts in 15, grab your gear");
    s.schedule.menu = Some(schedule::SendLater { server: 1, channel: 1, custom: rune::TextEdit::new("fri 7:45pm") });
}

/// Three messages waiting in `#general`, one of which couldn't be posted, with the list open.
fn scheduled(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    s.chat.picker = None;
    s.draft = rune::TextEdit::new("");
    let now = state::unix_now();
    let item = |id, send_at, body: &str, failed| fireside_proto::ScheduledText {
        id,
        channel: 1,
        body: body.into(),
        pings: Vec::new(),
        role_pings: Vec::new(),
        send_at,
        failed,
    };
    let list = vec![
        item(
            3,
            now - 3 * 3600,
            "Reminder: voice chat is moving to Lounge",
            Some(fireside_proto::ScheduleFailure::NoPermission),
        ),
        item(1, now + 40 * 60, "Raid starts in 15, grab your gear\nBring potions this time", None),
        item(2, now + 26 * 3600, "Happy birthday Juniper! 🎂", None),
    ];
    demo_says(s, ServerMsg::ScheduledTexts(list));
    s.schedule.list_open = true;
}

/// `#general`'s pins, the panel open: one in the loaded history, two from further back (one
/// edited, one by someone offline now, pinned by someone who has since changed their name).
fn pins(s: &mut State) {
    members(s);
    let now = state::unix_now();
    let pin =
        |by: &str, ago: i64| Some(fireside_proto::Pin { by_uid: demo_uid(by), by_nickname: by.into(), at: now - ago });
    let list = s.servers[0].messages.get_mut(&1).unwrap();
    list[3].sent_at = now - 3 * 3600;
    list[3].pinned = pin("Juniper", 20 * 60);
    let recent = list[3].clone();
    let rules = TextMessage {
        pinned: pin("ember", 9 * 86_400),
        edited_at: Some(now - 10 * 86_400),
        ..chat_message(
            -2,
            "ember",
            now - 12 * 86_400,
            "**Raid night is Friday, 20:00.** Bring potions, and check #announcements for the roster.",
            None,
        )
    };
    let old = TextMessage {
        pinned: pin("Rook", 40 * 86_400),
        ..chat_message(
            -9,
            "Heron",
            now - 41 * 86_400,
            "Server address for friends: `host0.example:7710`. Invite links have the fingerprint in them.",
            None,
        )
    };
    s.servers[0].pins.insert(1, vec![recent, rules, old]);
    s.pins.open = Some((1, 1));
}

/// A channel without pins, for someone who may pin.
fn pins_empty(s: &mut State) {
    members(s);
    s.servers[0].pins.insert(1, Vec::new());
    s.pins.open = Some((1, 1));
}

/// The pointer over a pinned message: its hover bar's pin is lit, to unpin it.
fn message_pinned(s: &mut State) {
    members(s);
    let list = s.servers[0].messages.get_mut(&1).unwrap();
    list[1].pinned = Some(fireside_proto::Pin { by_uid: "x".into(), by_nickname: "Wren".into(), at: 0 });
    s.hovered_message = Some(2);
}

/// The search panel after a search over every channel, with more to show.
fn search_results(s: &mut State) {
    members(s);
    let id = s.servers[0].bookmark.id;
    s.search.open = Some(id);
    s.search.text = rune::TextEdit::new("raid night");
    s.run_search();
    let now = state::unix_now();
    let mut found = vec![
        chat_message(-5, "Juniper", now - 3 * 3600, "Is raid night still on? I can bring two more", None),
        chat_message(
            -12,
            "ember",
            now - 12 * 86_400,
            "**Raid night is Friday, 20:00.** Bring potions, and check the roster first. ||We're doing the lava one||",
            None,
        ),
        chat_message(
            -40,
            "Heron",
            now - 41 * 86_400,
            "Notes from last week, since a few people asked: the second gate opens on its own after about a minute, so \
             nobody has to stand on the plate. We lost most of the time to that. Next raid night we split into two \
             groups of four and try the left side first, then meet at the bridge. Potions are in the shared chest.",
            None,
        ),
    ];
    found[0].attachments = vec![demo_attachment(8, "raid-map.png", "image/png", 412_300)];
    found[1].channel =
        s.servers[0].channels.iter().filter(|c| c.kind == fireside_proto::ChannelKind::Text).nth(1).unwrap().id;
    s.search_saw(0, &fireside_proto::ServerMsg::SearchResults { id: 1, messages: found, next: Some(-40) });
}

/// Every filter in use, picking who it's from, and a date that isn't one.
fn search_filters(s: &mut State) {
    search_results(s);
    s.search.channel = Some(1);
    s.search.from = rune::TextEdit::new("e");
    s.search.first_day = rune::TextEdit::new("2026-13-01");
    s.search.last_day = rune::TextEdit::new("yesterday");
    s.search.author = Some(("Juniper-uid-0000000000000000000".into(), "Juniper".into()));
    s.run_search();
    s.search.author = None;
}

fn search_none(s: &mut State) {
    search_results(s);
    s.search.text = rune::TextEdit::new("\"nobody wrote this\"");
    s.search.author = Some(("Juniper-uid-0000000000000000000".into(), "Juniper".into()));
    s.run_search();
    s.search_saw(0, &fireside_proto::ServerMsg::SearchResults { id: 2, messages: Vec::new(), next: None });
}

/// A result was opened: the messages around it, highlighted, with the way back to the latest.
fn search_jumped(s: &mut State) {
    search_results(s);
    let now = state::unix_now();
    let lines = [
        ("Wren", "did the second gate ever open for you?"),
        ("Rook", "eventually"),
        ("Heron", "Next raid night we split into two groups of four and try the left side first."),
        ("Juniper", "left side it is"),
        ("Wren", "I'll bring the potions"),
    ];
    let page = lines
        .iter()
        .enumerate()
        .map(|(i, (who, body))| chat_message(100 + i as i64, who, now - 41 * 86_400 + i as i64 * 400, body, None));
    s.servers[0].messages.insert(1, page.collect());
    s.servers[0].detached.insert(1, 0);
    s.replies.flash = Some((replies::row_key(102), i64::MAX));
}

/// Links to messages in a chat: here, on another of your servers, and on one you haven't joined.
fn message_link(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let link = |address: &str, channel| format!("fireside://{address}/message/{channel}/1234");
    let (here, there) = (s.servers[0].bookmark.address.clone(), s.servers[1].bookmark.address.clone());
    let history = vec![
        chat_message(1, "Juniper", 0, &format!("the rules are in {}, near the top", link(&here, 1)), None),
        chat_message(2, "Wren", 60, &format!("and the other half is in {}", link(&there, 1)), None),
        chat_message(3, "Rook", 120, &format!("mine: <{}>", link("den.example:7710", 4)), None),
        chat_message(4, "Rook", 130, "not a link: fireside://den.example:7710?fp=ab", None),
    ];
    s.servers[0].messages.insert(1, history);
}

/// Pressing the one for a server you haven't joined.
fn message_link_refused(s: &mut State) {
    message_link(s);
    s.error = s.follow_link("fireside://den.example:7710/message/4/1234").and_then(Result::err);
}

/// Searching your conversations.
fn dms_search(s: &mut State) {
    dms(s);
    s.search.dm_text = rune::TextEdit::new("the");
}

/// Typing `@` in the message box.
fn mention_suggest(s: &mut State) {
    members(s);
    s.draft = rune::TextEdit::new("thanks @");
    s.draft.set_caret(s.draft.text.len());
    s.draft.focused = true;
}

fn update_available(s: &mut State) {
    demo(s);
    s.update = Some(fireside_core::UpdateEvent::Available {
        version: "0.2.0".into(),
        page_url: "https://github.com/CubityFirst/fireside/releases".into(),
    });
}

fn profile_settings(s: &mut State) {
    demo(s);
    s.me.profile = ember_profile();
    s.open_user_settings(UserTab::Profile);
    // An unsaved edit: a second link, mid-typing.
    s.add_profile_link();
    s.profile_form.links[1].0 = rune::TextEdit::new("Blog");
    s.profile_form.links[1].1 = rune::TextEdit::new("https://ember.example/notes");
}

/// A new profile picture in the cropper, as it opens.
fn avatar_crop(s: &mut State) {
    profile_settings(s);
    s.cropper = Some(ui::cropper::Cropper::open(sunset_png(900, 600)).expect("the scene's picture decodes"));
}

/// Waiting for the crop to be encoded.
fn avatar_saving(s: &mut State) {
    avatar_crop(s);
    s.waiting = Some(files::Waiting::scene("Saving the picture…"));
}

/// The cropper after zooming in, moving and turning the picture.
fn avatar_crop_zoomed(s: &mut State) {
    avatar_crop(s);
    let c = s.cropper.as_mut().unwrap();
    c.rotate(true);
    c.zoom_to(1.8, 0.3, -0.2);
    c.pan[1] += 0.4;
}

/// Juniper's card, opened from the member list (you're an admin, so moderation shows).
fn profile_card(s: &mut State) {
    demo(s);
    s.open_profile_card(Some(2), "member-2".into(), rune::Side::Left);
}

/// Moss's card (no bio or links), opened from their name on a chat message.
fn profile_card_chat(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    s.open_profile_card(Some(4), "msg-3/author".into(), rune::Side::Right);
}

/// Adds an old message from Rook, who has left, at the top of #general. Returns Rook's UID.
fn rook_message(s: &mut State) -> String {
    let body = "heading out for the night, save me a seat in Lounge tomorrow";
    let message = chat_message(6, "Rook", 0, body, None);
    let uid = message.author_uid.clone();
    if let Some(list) = s.servers[0].messages.get_mut(&1) {
        list.insert(0, message);
    }
    uid
}

/// Rook's card from their old message, once the server has said what it remembers.
fn profile_card_offline(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let uid = rook_message(s);
    let now = state::unix_now();
    let known = fireside_proto::KnownUser {
        uid: uid.clone(),
        nickname: "Rook".into(),
        avatar: None,
        roles: Vec::new(),
        security_level: 16,
        profile: UserProfile {
            bio: "Mostly here for Thursday raids.".into(),
            banner: Some([0x6E, 0x6A, 0xE0]),
            links: vec![ProfileLink { label: "Stream".into(), url: "https://rook.example/live".into() }],
        },
        last_seen: now - 3 * 86_400 - 600,
    };
    s.known_users.insert((1, uid.clone()), profile::Lookup::Found(known));
    s.open_offline_card(uid, "Rook".into(), "msg-6/author".into(), rune::Side::Right);
}

/// Rook's card the moment it opens, before the server answers.
fn profile_card_pending(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let uid = rook_message(s);
    s.open_offline_card(uid, "Rook".into(), "msg-6/avatar".into(), rune::Side::Right);
}

/// Your own card, from the panel at the bottom left.
fn my_card(s: &mut State) {
    demo(s);
    s.me.profile = ember_profile();
    s.open_my_card("me/profile".into());
}

fn identity_settings(s: &mut State) {
    demo(s);
    s.open_user_settings(UserTab::Identity);
    s.apply(fireside_core::Event::Improve(ImproveEvent::Progress {
        level: 12,
        target: 24,
        tried: 1_840_000_000,
        rate: 41_500_000.0,
        expected_secs: Some(404.0),
    }));
}

/// An identity already past the CPU search's old cap of 40, as made with the GPU tool.
fn identity_settings_high(s: &mut State) {
    demo(s);
    s.me.security_level = 45;
    s.open_user_settings(UserTab::Identity);
}

/// The identity list scrolled into view: two saved identities and the paste box open.
fn identities(s: &mut State) {
    demo(s);
    s.open_user_settings(UserTab::Identity);
    let saved = |uid: &str, nickname: &str, security_level| IdentitySummary {
        uid: uid.into(),
        nickname: nickname.into(),
        security_level,
        avatar: None,
        profile: Default::default(),
    };
    s.apply(fireside_core::Event::SavedIdentities(vec![
        saved("Zp4kQe8Wm1Xc7Ld2Ry5Tn0Bv3Hu", "ember (raid alt)", 26),
        saved("b9Fh2Kd7Ls4Qw0Ex8Ct6Ya1Mz5N", "Night Owls bot", 8),
    ]));
    s.open_identity_import();
    if let Some(edit) = &mut s.identities.import {
        *edit = rune::TextEdit::new("fireside-identity:v1:not-a-real-key");
    }
    s.submit_identity_import();
}

fn identity_delete(s: &mut State) {
    identities(s);
    s.cancel_identity_import();
    s.ask_delete_identity("b9Fh2Kd7Ls4Qw0Ex8Ct6Ya1Mz5N");
}

fn voice_settings(s: &mut State) {
    demo(s);
    s.open_user_settings(UserTab::Voice);
}

fn voice_strong(s: &mut State) {
    voice_settings(s);
    s.choose_strong_suppression(true);
}

fn voice_strong_too_slow(s: &mut State) {
    voice_strong(s);
    s.apply(fireside_core::Event::StrongSuppressionStopped { too_slow: true });
}

/// The same, found out while you're looking at something else.
fn voice_strong_too_slow_elsewhere(s: &mut State) {
    demo(s);
    s.choose_strong_suppression(true);
    s.apply(fireside_core::Event::StrongSuppressionStopped { too_slow: true });
}

fn voice_ptt(s: &mut State) {
    voice_settings(s);
    s.set_voice_mode(fireside_core::store::VoiceMode::PushToTalk);
    s.settings.push_to_talk_key = Some("ctrl+backquote".into());
    s.settings.input_device = Some("Chat Mic (TC-HELICON GoXLR)".into());
    s.settings.output_volume = 0.8;
}

fn keybinds(s: &mut State) {
    demo(s);
    s.open_user_settings(UserTab::Keybinds);
    s.settings.toggle_mute_key = Some("ctrl+shift+m".into());
    s.settings.push_to_deafen_key = Some("ctrl+alt+d".into());
    s.recording = Some(keybinds::Action::ToggleDeafen);
}

fn mic_test(s: &mut State) {
    voice_settings(s);
    s.start_mic_test();
    s.toggle_hear_microphone();
    // A made-up voice: two bursts of speech over a fan, which is mostly taken out.
    for i in 0..mic_test::SAMPLES {
        let t = i as f32;
        let speech = ((t - 30.0).abs() < 14.0 || (t - 85.0).abs() < 18.0) as u8 as f32;
        let voice = -78.0 + 5.0 * (t * 0.7).sin() + speech * (40.0 + 6.0 * (t * 0.45).sin());
        let fan = -44.0 + 1.5 * (t * 1.9).sin();
        s.apply(fireside_core::Event::InputLevel { db: voice, raw_db: voice.max(fan) + 1.0 });
    }
}

fn mic_test_failed(s: &mut State) {
    voice_settings(s);
    s.settings.noise_suppression = false;
    s.start_mic_test();
    s.apply(fireside_core::Event::MicError("no default audio input device".into()));
}

fn mic_test_silent(s: &mut State) {
    voice_settings(s);
    s.start_mic_test();
    for _ in 0..mic_test::SAMPLES / 2 {
        s.apply(fireside_core::Event::InputLevel { db: -100.0, raw_db: -100.0 });
    }
}

/// Talking with nobody there to hear it.
fn call_stats_alone(s: &mut State) {
    call_stats(s);
    let stats = s.call_stats.latest.clone().map(|st| fireside_core::VoiceStats { heard: false, ..st });
    s.apply(fireside_core::Event::VoiceStats(stats));
}

fn call_stats(s: &mut State) {
    use fireside_core::{Traffic, VoiceStats};
    demo(s);
    s.open_call_stats();
    let mut stats = VoiceStats {
        server: 1,
        remote: Some("203.0.113.40:7710".parse().unwrap()),
        local_ip: Some("192.168.1.24".parse().unwrap()),
        rtt: std::time::Duration::from_millis(18),
        min_rtt: std::time::Duration::from_millis(11),
        codec: VoiceSettings::default(),
        transmit: true,
        heard: true,
        voice_sent: Traffic::default(),
        voice_received: Traffic::default(),
        voice_lost: 0,
        send_errors: 0,
        udp_sent: Traffic::default(),
        udp_received: Traffic::default(),
        quic_sent: 0,
        quic_lost: 0,
        congestion_window: 38_400,
        mtu: 1452,
    };
    // A minute of two people chatting: you talk in bursts, Juniper answers.
    for t in 0..=state::STATS_HISTORY as u64 {
        let talking = (t / 6) % 2 == 0;
        let hearing = (t / 5) % 3 != 0;
        let out = if talking { 50 } else { 1 };
        let inn = if hearing { 50 } else { 1 };
        stats.rtt = std::time::Duration::from_millis(14 + (t * 7 % 9) + if t % 17 == 0 { 20 } else { 0 });
        stats.voice_sent.packets += out;
        stats.voice_sent.bytes += out * 160;
        stats.voice_received.packets += inn;
        stats.voice_received.bytes += inn * 150;
        stats.voice_lost += u64::from(t % 23 == 0);
        stats.udp_sent.packets += out + 2;
        stats.udp_sent.bytes += out * 210 + 120;
        stats.udp_received.packets += inn + 2;
        stats.udp_received.bytes += inn * 200 + 120;
        stats.quic_sent += out + 2;
        stats.quic_lost += u64::from(t % 31 == 0);
        s.apply(fireside_core::Event::VoiceStats(Some(stats.clone())));
    }
}

fn server_overview(s: &mut State) {
    demo(s);
    s.open_server_settings(ServerTab::Overview);
}

/// Server settings for an administrator, with a newer server release out.
fn server_update(s: &mut State) {
    demo(s);
    s.open_server_settings(ServerTab::Overview);
    demo_says(
        s,
        ServerMsg::ServerUpdate(fireside_proto::ServerUpdateState::Available {
            current: "0.1.0".into(),
            latest: "0.2.0".into(),
        }),
    );
}

/// The confirmation a rail icon's "Leave server" asks for.
fn leave_server(s: &mut State) {
    demo(s);
    s.ask_leave(s.servers[2].bookmark.id);
}

fn channel_settings(s: &mut State) {
    demo(s);
    s.open_server_settings(ServerTab::Channels);
    s.edit_channel(4);
}

fn channel_edit(s: &mut State) {
    demo(s);
    s.open_channel_dialog(channel_admin::DialogKind::EditChannel(1));
}

fn channel_edit_voice(s: &mut State) {
    demo(s);
    s.open_channel_dialog(channel_admin::DialogKind::EditChannel(4));
}

fn channel_new(s: &mut State) {
    demo(s);
    s.open_channel_dialog(channel_admin::DialogKind::NewChannel(Some(11)));
    s.channel_dialog.kind = fireside_proto::ChannelKind::Voice;
}

/// AFK being dragged above Lounge, and the Chat category folded.
fn channel_drag(s: &mut State) {
    demo(s);
    s.toggle_category(11);
    s.dragging = Some(channel_admin::Dragged::Channel(5));
    s.drop_slot = Some(channel_admin::DropSlot::Channel { category: Some(12), index: 0 });
}

/// Chat with one linked image loaded (from bytes made here, no network) and one waiting behind
/// the "Show images from links" setting.
fn chat_embeds(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let photo = "https://images.example.com/campfire.png";
    let message = |id, nick: &str, body: &str| chat_message(id, nick, 0, body, None);
    if let Some(list) = s.servers[0].messages.get_mut(&1) {
        list.push(message(6, "Juniper", &format!("sunset from the campsite last night {photo}")));
        list.push(message(7, "kestrel", "loot from the raid: https://cdn.example.org/raid-loot.jpg"));
    }
    ensure_image_cache(s);
    let png = sunset_png(640, 360);
    // As if clicked: no core here, so this only marks it as loading.
    s.load_link_image(photo);
    s.link_image_ready(photo.into(), Ok(png.into()));
    if let Some(ui::embeds::LinkImage::Ready(image)) = s.embeds.images.get(photo) {
        let _ = image.wait();
    }
}

/// Room for pictures in a headless scene, which may not have set up the app's image cache yet.
fn ensure_image_cache(s: &mut State) {
    if s.image_cache.is_none() {
        s.image_cache = Some(ImageCache::new(std::sync::Arc::new(|| {})));
    }
}

fn demo_attachment(n: u8, name: &str, media_type: &str, size: u64) -> fireside_proto::Attachment {
    let id = fireside_proto::AttachmentId([n; 16]);
    fireside_proto::Attachment { id, name: name.into(), media_type: media_type.into(), size, preview: None }
}

/// As if the picture on a message had come on screen and been fetched.
fn load_demo_picture(s: &mut State, source: fireside_core::files::Source, bytes: Result<Vec<u8>, String>) {
    s.picture_seen(&source, None, true);
    let result = bytes.map(Into::into);
    s.apply(fireside_core::Event::File(fireside_core::files::FileEvent::Fetched { key: source.key(), result }));
    if let Some(attach::Shown::Ready(image)) = s.attach.picture(&source.key()) {
        let _ = image.wait();
    }
}

/// Files on channel messages: a screenshot with text, documents, a picture on its own, one too
/// big to load by itself and one that's gone.
fn attachments(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    ensure_image_cache(s);
    let with = |mut m: TextMessage, files: Vec<fireside_proto::Attachment>| {
        m.attachments = files;
        m
    };
    let png = "image/png";
    let long = "minutes of the very long meeting about naming things, final, really final this time (3).pdf";
    let history = vec![
        with(
            chat_message(1, "Juniper", 0, "sunset from the campsite last night", None),
            vec![demo_attachment(1, "campsite.png", png, 412_300)],
        ),
        with(
            chat_message(2, "kestrel", 60, "notes and the map pack for Saturday", None),
            vec![
                demo_attachment(2, long, "application/pdf", 88_120),
                demo_attachment(3, "maps.zip", "application/zip", 21_400_000),
            ],
        ),
        with(
            chat_message(3, "Moss", 120, "", None),
            vec![
                demo_attachment(4, "panorama.jpg", "image/jpeg", 18_900_000),
                demo_attachment(5, "old.png", png, 9_000),
            ],
        ),
    ];
    s.servers[0].messages.insert(1, history);
    let source = |n: u8, size| fireside_core::files::Source::Channel {
        server: 1,
        id: fireside_proto::AttachmentId([n; 16]),
        size,
    };
    load_demo_picture(s, source(1, 412_300), Ok(sunset_png(640, 360)));
    load_demo_picture(s, source(5, 9_000), Err("this file isn't on the server any more".into()));
}

/// Writing a message with files: two waiting, one message on its way, one that failed.
fn attachments_compose(s: &mut State) {
    use fireside_core::files::FileEvent;
    demo(s);
    s.select_text_channel(1);
    ensure_image_cache(s);
    let spot = attach::Spot::Channel(1, 1);
    let bytes = |name: &str, bytes: Vec<u8>| files::Incoming::Bytes { name: name.into(), bytes };
    let send = |s: &mut State, file: files::Incoming| {
        s.attach_files(spot.clone(), vec![file]);
        s.draft = rune::TextEdit::new("here you go");
        s.send_draft();
        s.attach.outgoing.last().expect("it's on its way").job
    };
    let sending = send(s, bytes("raid-recording.mp4", vec![0; 9_600_000]));
    s.apply(fireside_core::Event::File(FileEvent::Sending { job: sending, sent: 3_900_000, total: 9_600_000 }));
    let failed = send(s, bytes("map.png", sunset_png(320, 180)));
    let why = "map.png: there's no room for more files on this server".to_owned();
    s.apply(fireside_core::Event::File(FileEvent::Failed { job: failed, why }));
    s.attach_files(
        spot.clone(),
        vec![bytes("image.png", sunset_png(640, 360)), bytes("patch notes (draft 2).txt", vec![b'a'; 5_230])],
    );
    for d in s.attach.drafts(&spot) {
        if let Some(image) = &d.preview {
            let _ = image.wait();
        }
    }
    // One over the limit, refused.
    s.attach_files(spot, vec![bytes("holiday.mov", vec![0; 26 * 1024 * 1024])]);
    s.draft = rune::TextEdit::new("the screenshot from earlier");
}

/// The same, with the one on its way just cancelled.
fn attachments_stopping(s: &mut State) {
    attachments_compose(s);
    s.take_back_job(s.attach.outgoing[0].job);
}

/// Files dragged over the chat.
fn attachments_drop(s: &mut State) {
    attachments(s);
    s.attach.drop_over = true;
}

/// A picture opened from the chat.
fn attachments_viewer(s: &mut State) {
    attachments(s);
    let item = attach::Item::of_channel(1, &s.servers[0].messages[&1][0]).remove(0);
    // A larger one than the scene behind it needs.
    s.load_picture(&item.source, None, false);
    let (key, result) = (item.source.key(), Ok(sunset_png(1600, 900).into()));
    s.apply(fireside_core::Event::File(fireside_core::files::FileEvent::Fetched { key, result }));
    s.open_picture(&item);
    if let Some(attach::Viewer { shown: attach::Shown::Ready(image), .. }) = &s.attach.viewer {
        let _ = image.wait();
    }
}

/// The same while it's on its way: the small one the chat shows, enlarged.
fn attachments_viewer_loading(s: &mut State) {
    use fireside_core::files::FileEvent;
    attachments(s);
    let m = &mut s.servers[0].messages.get_mut(&1).unwrap()[0];
    let id = fireside_proto::AttachmentId([9; 16]);
    m.attachments[0].preview = Some(fireside_proto::attachment::Preview { id, size: 60_000 });
    let item = attach::Item::of_channel(1, m).remove(0);
    s.load_picture(&item.source, item.preview.as_ref(), false);
    let key = item.preview.as_ref().unwrap().key();
    s.apply(fireside_core::Event::File(FileEvent::Fetched { key, result: Ok(sunset_png(800, 450).into()) }));
    if let Some(attach::Shown::Ready(image)) = s.attach.picture(&item.source.key()) {
        let _ = image.wait();
    }
    s.open_picture(&item);
    let (key, total) = (item.source.key(), item.source.size());
    s.apply(fireside_core::Event::File(FileEvent::Fetching { key, received: total * 2 / 5, total }));
}

/// A channel where you may write but not attach.
fn attachments_denied(s: &mut State) {
    attachments(s);
    let mut roles = demo_roles();
    roles[0].permissions = Permissions::DEFAULT_EVERYONE.difference(Permissions::ATTACH_FILES);
    set_roles(s, roles, &[MEMBER]);
    s.attach_files(attach::Spot::Channel(1, 1), Vec::new());
}

/// Encrypted files in a direct message conversation, and one waiting to be sent.
fn dms_attachments(s: &mut State) {
    use fireside_core::dm::DmEvent;
    use fireside_core::files::Source;
    use fireside_proto::dm::DmAttachment;
    dms(s);
    ensure_image_cache(s);
    let file = |n: u8, name: &str, media_type: &str, size| DmAttachment {
        id: fireside_proto::AttachmentId([n; 16]),
        key: [n; 32],
        name: name.into(),
        media_type: media_type.into(),
        size,
        preview: None,
    };
    let mut c = s.dms.current().cloned().expect("Juniper's conversation");
    let peer = c.contact.uid.clone();
    let photo = file(1, "campsite.png", "image/png", 412_300);
    let last = c.messages.len() - 1;
    c.messages[last - 1].attachments = vec![photo.clone()];
    c.messages[last].attachments = vec![file(2, "playlist.m3u", "audio/x-mpegurl", 2_048)];
    c.messages[last].files_on = vec![1];
    s.apply(fireside_core::Event::Dm(DmEvent::Conversation(Box::new(c))));
    load_demo_picture(s, Source::Dm { peer: peer.clone(), file: photo }, Ok(sunset_png(640, 360)));
    let draft = files::Incoming::Bytes { name: "tickets.pdf".into(), bytes: vec![0; 48_000] };
    s.attach_files(attach::Spot::Dm(peer), vec![draft]);
}

/// A made-up sunset over hills, as PNG bytes.
fn sunset_png(w: u32, h: u32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    let (sun_x, sun_y, sun_r) = (w as f32 * 0.62, h as f32 * 0.58, h as f32 * 0.16);
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f32, y as f32);
            let t = fy / h as f32;
            // Sky: deep blue at the top to orange at the horizon.
            let mut c = [40.0 + 215.0 * t, 40.0 + 110.0 * t, 110.0 - 60.0 * t];
            let d = ((fx - sun_x).powi(2) + (fy - sun_y).powi(2)).sqrt();
            if d < sun_r {
                c = [255.0, 214.0, 120.0];
            } else if d < sun_r * 2.2 {
                let glow = 1.0 - (d - sun_r) / (sun_r * 1.2);
                c = [c[0] + (255.0 - c[0]) * glow * 0.5, c[1] + (190.0 - c[1]) * glow * 0.5, c[2]];
            }
            let hills = h as f32 * (0.70 + 0.06 * (fx * 0.012).sin() + 0.03 * (fx * 0.031).cos());
            if fy > hills {
                c = [34.0, 30.0, 44.0];
            }
            rgba.extend([c[0] as u8, c[1] as u8, c[2] as u8, 255]);
        }
    }
    rune::encode_png_rgba8(w, h, &rgba).expect("encoding the demo image")
}

fn privacy_settings(s: &mut State) {
    demo(s);
    s.open_user_settings(UserTab::Privacy);
}

/// Markdown, jumbo emoji and the open emoji picker.
fn chat_formatting(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let message = |id, nick: &str, body: &str| chat_message(id, nick, 0, body, None);
    let history = vec![
        message(
            1,
            "Juniper",
            "**Raid night** is *on* :) bring __snacks__, and ~~don't~~ do bring your mic.\n\
             Patch notes: <https://github.com/CubityFirst/fireside/releases> or https://example.com/notes.",
        ),
        message(2, "kestrel", "🔥🎉"),
        message(3, "Moss", "> the new invite links are nice\nthey are! the fingerprint is `?fp=3f9a…` in the link"),
        message(
            4,
            "ember",
            "server config, for anyone self-hosting:\n```toml\npublic_address = \"voice.example.com:7710\"\nmin_security_level = 8\n```",
        ),
        message(5, "Wren", "the boss is ||a giant moth|| and it's ||**very** weak to fire|| 🦋🔥"),
        message(6, "Juniper", "👍🏽"),
        message(7, "kestrel", r"escapes work too: \*not italic\* and snake_case_names stay put"),
        message(8, "Moss", "flags and friends: 🇬🇧 🇯🇵 🏳️\u{200d}🌈 ❤️ #️⃣ 👩\u{200d}💻 🫩"),
    ];
    s.servers[0].messages.insert(1, history);
    // The second spoiler is open, as if pressed.
    s.chat.revealed.insert((1, 5, 1));
    s.draft = rune::TextEdit::new("see you there ");
    s.chat.picker = Some(ui::emoji_picker::Picker::new());
}

/// Back-to-back messages from one author stack under a single avatar and name; a gap of more
/// than a few minutes starts a new group.
fn message_stack(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let message = |id, nick: &str, sent_at, body: &str| chat_message(id, nick, sent_at, body, None);
    let history = vec![
        message(1, "Juniper", 0, "anyone up for a round later?"),
        message(2, "Wren", 60, "ok I'm in"),
        message(3, "Wren", 90, "the raid server wants level 14, I was on **12**"),
        message(4, "Wren", 100, "🎉"),
        message(5, "Wren", 110, "thanks for the invite fix"),
        message(6, "ember", 120, "anytime"),
        message(7, "ember", 130, "I'll write up the levels in #rules"),
        message(8, "ember", 30 * 60, "done, it's pinned"),
    ];
    s.servers[0].messages.insert(1, history);
}

/// The message stack with the pointer on a follow-up message, which shows its time of day in the
/// gutter where the avatar would be.
fn message_stack_hover(s: &mut State) {
    message_stack(s);
    s.hovered_message = Some(3);
}

/// A chat message from one of the demo people.
fn chat_message(id: i64, nick: &str, sent_at: i64, body: &str, reply: Option<fireside_proto::Reply>) -> TextMessage {
    TextMessage {
        id,
        channel: 1,
        author_uid: demo_uid(nick),
        author_nickname: nick.into(),
        body: body.into(),
        sent_at,
        pings: Vec::new(),
        mass: None,
        role_pings: Vec::new(),
        reply,
        edited_at: None,
        pinned: None,
        reactions: Vec::new(),
        attachments: Vec::new(),
    }
}

/// What a reply to message `id` carries: its id and a preview (the server builds this).
fn answering(history: &[TextMessage], id: i64) -> Option<fireside_proto::Reply> {
    let m = history.iter().find(|m| m.id == id)?;
    let original = fireside_proto::Original::of(&m.author_uid, &m.author_nickname, &m.body);
    Some(fireside_proto::Reply { to: id, original: Some(original) })
}

/// Replies to text: the line from the avatar to a one-line preview of what it answers. A reply
/// starts its own group even right after the same person's message; the message after it stacks
/// under it. One pings you, one has a long original cut short.
fn reply_text(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let mut history = vec![
        chat_message(1, "Juniper", 0, "anyone up for a round later? 🎲", None),
        chat_message(
            2,
            "kestrel",
            60,
            "Yes, but give me 20 minutes: I'm patching the server first, then rebooting the box, then making \
             sure the invite links still carry the right certificate fingerprint.",
            None,
        ),
        chat_message(3, "Wren", 120, "it doesnt even load anymore 😭", None),
    ];
    history.push(chat_message(4, "ember", 150, "it works if you're signed in", answering(&history, 3)));
    history.push(chat_message(5, "ember", 160, "try signing out and back in", None));
    history.push(chat_message(6, "Wren", 200, "take your time, no rush", answering(&history, 2)));
    let mut ping = chat_message(7, "Juniper", 230, "you in, ember?", answering(&history, 4));
    ping.pings = vec!["ember-uid-0000000000000000000".into()];
    history.push(ping);
    s.servers[0].messages.insert(1, history);
}

/// A reply to a message that was only a GIF: "Click to see attachment" with an image icon.
fn reply_attachment(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let mut history = vec![
        chat_message(1, "Wren", 0, "https://media.example/gifs/cat-keyboard.gif", None),
        chat_message(2, "Moss", 30, "look at this https://media.example/shots/new-icon.png", None),
    ];
    history.push(chat_message(3, "Bramble", 60, "why tho", answering(&history, 1)));
    history.push(chat_message(4, "Juniper", 90, "ooh, nice colours", answering(&history, 2)));
    s.servers[0].messages.insert(1, history);
}

/// A reply whose original was deleted afterwards.
fn reply_deleted(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let gone = fireside_proto::Reply { to: 1, original: None };
    let history = vec![
        chat_message(2, "kestrel", 60, "server's back up", None),
        chat_message(3, "Moss", 90, "lol, deleting that was the right call", Some(gone)),
    ];
    s.servers[0].messages.insert(1, history);
}

/// Writing a reply: the "Replying to" bar over the message box with its ping toggle, and the
/// Reply button on a hovered message.
fn reply_composer(s: &mut State) {
    reply_text(s);
    s.replies.to = Some(replies::ReplyDraft { server: 1, channel: 1, message: 3, ping: true });
    s.draft = rune::TextEdit::new("restart it and it should come back");
    s.hovered_message = Some(2);
}

/// Just after clicking a preview: the original is highlighted for a moment.
fn reply_jump(s: &mut State) {
    reply_text(s);
    s.replies.flash = Some((replies::row_key(3), i64::MAX));
}

/// Replies in a direct message conversation, and writing one.
fn dms_reply(s: &mut State) {
    use fireside_core::dm::{DmEvent, DmMessage};
    use fireside_proto::dm::DmReply;
    dms(s);
    let mut c = s.dms.current().cloned().expect("Juniper's conversation");
    let first = c.messages[0].clone();
    let (snippet, images) = fireside_proto::reply::snippet(&first.body);
    c.messages.push(DmMessage {
        id: [40; 16],
        outgoing: false,
        sent_at: first.sent_at + 600,
        body: "also bring snacks this time".into(),
        stored_on: vec![],
        reply: Some(DmReply { id: first.id, author_uid: c.contact.uid.clone(), snippet, images }),
        attachments: vec![],
        files_on: vec![],
    });
    s.apply(fireside_core::Event::Dm(DmEvent::Conversation(Box::new(c))));
    s.replies.dm = Some(("Juniper-uid-0000000000000000000".into(), [40; 16]));
    s.dms.draft = rune::TextEdit::new("deal");
}

/// Typing a shortcode in the composer: the autocomplete popup.
fn emoji_suggest(s: &mut State) {
    chat_formatting(s);
    s.chat.picker = None;
    let mut draft = rune::TextEdit::new("that's :fi");
    draft.set_caret(draft.text.len());
    draft.focused = true;
    s.draft = draft;
}

/// `#general` has a 30 second slow mode. You're not an admin here, posted 17.5 seconds ago, and
/// have the next message ready.
fn slow_mode(s: &mut State) {
    demo(s);
    let server = &mut s.servers[0];
    server.users[0].roles.clear();
    server.channels[2].slow_mode_secs = 30;
    let now = slow_mode::now_ms();
    s.slow_mode.sent((1, 1), "thanks!".into(), now - 17_500);
    s.slow_mode.echoed((1, 1), None, now - 17_500);
    s.select_text_channel(1);
    s.draft = rune::TextEdit::new("also, who has the spare mic?");
}

/// Juniper typing in `#general`.
fn typing_one(s: &mut State) {
    typing_scene(s, &[2]);
}

/// Three people typing in `#general`.
fn typing_three(s: &mut State) {
    typing_scene(s, &[2, 3, 5]);
}

fn typing_scene(s: &mut State, sessions: &[u32]) {
    demo(s);
    s.select_text_channel(1);
    let now = slow_mode::now_ms();
    for (i, session) in sessions.iter().enumerate() {
        s.servers[0].typing.started(1, *session, now + i as i64);
    }
}

/// Juniper is also on their phone, Wren also over IRC, and you also on a laptop: each person
/// still shows once, and Juniper typing on both devices is one name.
fn multi_device(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let server = &mut s.servers[0];
    let devices: Vec<UserInfo> = [(10, 1), (8, 5), (9, 0)]
        .into_iter()
        .map(|(session, of)| UserInfo { session, voice_channel: None, ..server.users[of].clone() })
        .collect();
    for user in devices {
        demo_says(s, ServerMsg::UserJoined(user));
    }
    let now = slow_mode::now_ms();
    for session in [2, 10] {
        s.servers[0].typing.started(1, session, now);
    }
}

/// You joined Lounge from your laptop, so this device left it: it says so, and the voice tree
/// shows you there once, on the other device.
fn voice_moved(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let mut laptop = UserInfo { session: 9, voice_channel: None, ..s.servers[0].users[0].clone() };
    let joined = ServerMsg::UserJoined(laptop.clone());
    let mut me = s.servers[0].users[0].clone();
    me.voice_channel = None;
    laptop.voice_channel = Some(3);
    s.local_speaking = false;
    for msg in [
        joined,
        ServerMsg::VoiceMovedElsewhere { session: 9 },
        ServerMsg::UserUpdated(me),
        ServerMsg::UserUpdated(laptop),
    ] {
        demo_says(s, msg);
    }
}

/// Writing in `#screenshots` when it's deleted: the box moves on to `#rules` empty, and says why.
fn channel_gone(s: &mut State) {
    demo(s);
    s.select_text_channel(2);
    s.draft = rune::TextEdit::new("@kestrel here's the plan for Friday");
    s.draft.focused = true;
    let mut channels = s.servers[0].channels.clone();
    channels.retain(|c| c.id != 2);
    demo_says(s, ServerMsg::ChannelsUpdated(channels));
}

/// Editing `#general`, with slow mode set to 30 seconds.
fn slow_mode_dialog(s: &mut State) {
    demo(s);
    s.servers[0].channels[2].slow_mode_secs = 30;
    s.select_text_channel(1);
    s.open_channel_dialog(channel_admin::DialogKind::EditChannel(1));
}

/// Gives the demo server four emoji of its own, drawn here, with their images loaded.
fn demo_custom_emoji(s: &mut State) {
    let mut list = Vec::new();
    for (name, shape) in [("ember_blob", 0), ("campfire", 1), ("gold_star", 2), ("wide_logs", 3)] {
        let (w, h) = if shape == 3 { (128, 64) } else { (64, 64) };
        let image = demo_picture(s, &emoji_png(shape, w, h));
        list.push(fireside_proto::CustomEmoji { id: list.len() as u32 + 1, name: name.into(), image });
    }
    if let Some(info) = &mut s.servers[0].info {
        info.emoji = list;
    }
}

/// Loads a picture as if the core had handed it over.
fn demo_picture(s: &mut State, png: &[u8]) -> fireside_proto::ImageHash {
    let cache = s.image_cache.get_or_insert_with(|| ImageCache::new(std::sync::Arc::new(|| {})));
    let hash = fireside_proto::image::hash(png);
    s.images.load(cache, hash, png);
    if let Some(image) = s.images.get(&hash) {
        let _ = image.wait();
    }
    hash
}

/// A made-up emoji: 0 a smiling orange blob, 1 a flame, 2 a star, 3 two crossed logs (wide).
fn emoji_png(shape: u32, w: u32, h: u32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            // -1..1 across the shorter side, centred.
            let (fx, fy) =
                ((x as f32 + 0.5 - w as f32 / 2.0) / (h as f32 / 2.0), (y as f32 + 0.5) / (h as f32 / 2.0) - 1.0);
            let r = (fx * fx + fy * fy).sqrt();
            let c: Option<[u8; 3]> = match shape {
                0 => {
                    let eye = ((fx.abs() - 0.32).powi(2) + (fy + 0.2).powi(2)).sqrt() < 0.12;
                    let mouth = (r - 0.5).abs() < 0.07 && fy > 0.15;
                    (r < 0.9).then_some(if eye || mouth { [60, 30, 20] } else { [255, 140, 60] })
                }
                1 => {
                    // A teardrop pointing up, yellow inside.
                    let fy = -fy;
                    let width = (1.0 - fy) * 0.45 * (1.0 - ((fy - 0.35) / 0.65).max(0.0).powi(2)).sqrt();
                    let inner = fx.abs() < width * 0.5 && fy > 0.1;
                    (fy > -0.95 && fy < 0.95 && fx.abs() < width).then_some(if inner {
                        [255, 210, 80]
                    } else {
                        [240, 90, 40]
                    })
                }
                2 => {
                    let a = fy.atan2(fx) + std::f32::consts::FRAC_PI_2;
                    let spike = (a * 2.5).cos().abs().powf(0.6);
                    (r < 0.45 + 0.45 * spike).then_some([250, 200, 50])
                }
                _ => {
                    let log = |angle: f32| {
                        let (sn, cs) = angle.sin_cos();
                        let (u, v) = (fx * cs + fy * sn, -fx * sn + fy * cs);
                        u.abs() < 1.7 && v.abs() < 0.28
                    };
                    let ring = r < 0.22;
                    (log(0.35) || log(-0.35)).then_some(if ring { [230, 180, 120] } else { [140, 85, 45] })
                }
            };
            match c {
                Some([r, g, b]) => rgba.extend([r, g, b, 255]),
                None => rgba.extend([0, 0, 0, 0]),
            }
        }
    }
    rune::encode_png_rgba8(w, h, &rgba).expect("encoding a demo emoji")
}

/// The server's own emoji in messages, a jumbo one, and the picker on their tab.
fn custom_emoji_chat(s: &mut State) {
    chat_formatting(s);
    demo_custom_emoji(s);
    let list = ui::custom_emoji::current(s).to_vec();
    // As the server stores them: each of its emoji as a `<:name:id>` token.
    let message =
        |id, nick: &str, body: &str| chat_message(id, nick, 0, &fireside_proto::emoji::tag(body, &list), None);
    let history = vec![
        message(1, "ember", "new emoji just dropped :ember_blob: :campfire: :gold_star: and the wide one :wide_logs:"),
        message(2, "Juniper", ":campfire::campfire::campfire:"),
        message(3, "kestrel", "**raid night** went great :gold_star: `:not_in_code:` and ||:ember_blob:||"),
        message(4, "Wren", ":ember_blob:"),
        message(5, "Moss", "unknown ones stay as text: :nope:"),
    ];
    s.servers[0].messages.insert(1, history);
    s.chat.revealed.clear();
    // The composer shows them as images too, as it does once their closing `:` is typed.
    s.draft = rune::TextEdit::new("round two ");
    s.draft.set_selection(10, 10);
    s.draft.insert_pill("campfire", ":campfire:");
    s.draft.insert(" 🔥 ");
    s.draft.insert_pill("wide_logs", ":wide_logs:");
    s.chat.picker = Some(ui::emoji_picker::Picker::new());
}

/// The emoji picker on its first tab: favourites, then recently used, the server's own among them.
fn emoji_saved(s: &mut State) {
    custom_emoji_chat(s);
    let unicode = |e: &str| fireside_core::store::SavedEmoji { emoji: e.into(), server: None, id: 0 };
    let own = |name: &str, id| fireside_core::store::SavedEmoji { emoji: name.into(), server: Some(1), id };
    s.settings.favourite_emoji = vec![unicode("🔥"), own("campfire", 2), unicode("❤️"), unicode("😂")];
    s.settings.recent_emoji = ["👍", "🎉", "🔥", "😀", "🙏", "👀", "💯", "✨", "🤔", "😭", "🥳"]
        .into_iter()
        .map(unicode)
        .chain([own("gold_star", 3), own("ember_blob", 1)])
        .collect();
}

/// Reactions under messages: yours outlined, one of the server's own among them, and the pointer on
/// a message, showing its Add reaction controls.
fn reactions_chat(s: &mut State) {
    custom_emoji_chat(s);
    s.me.uid = demo_uid("ember");
    s.chat.picker = None;
    s.draft = rune::TextEdit::new("");
    let r = |emoji: &str, count, nicks: &[&str]| fireside_proto::Reaction {
        emoji: emoji.into(),
        count,
        uids: nicks.iter().map(|n| demo_uid(n)).collect(),
    };
    let list = s.servers[0].messages.get_mut(&1).expect("custom_emoji_chat loads #general");
    list[0].reactions = vec![
        r("🔥", 17, &["Juniper", "kestrel", "ember", "Moss", "Wren"]),
        r("<:campfire:2>", 5, &["Wren", "Fennel"]),
        r("👀", 2, &["Moss", "Bramble"]),
        r("<:ember_blob:1>", 2, &["kestrel", "ember"]),
        r("😂", 1, &["kestrel"]),
    ];
    list[2].reactions = vec![r("<:gold_star:3>", 3, &["Juniper", "Wren", "Moss"]), r("🎉", 1, &["Moss"])];
    s.hovered_message = Some(3);
}

/// Picking a reaction for a message, from the button on its toolbar.
fn reaction_picker(s: &mut State) {
    reactions_chat(s);
    let anchor = reactions::button_key(3);
    let react = ui::emoji_picker::ReactTo { server: 1, channel: 1, message: 3, anchor };
    s.chat.picker = Some(ui::emoji_picker::Picker { react: Some(react), ..ui::emoji_picker::Picker::new() });
    s.hovered_message = None;
}

/// A read-only channel that doesn't let you add new reactions: the chips there can still be
/// joined, and nothing on the message under the pointer offers another emoji.
fn reactions_join_only(s: &mut State) {
    reactions_chat(s);
    set_roles(s, demo_roles(), &[MEMBER]);
    let deny = Permissions::SEND_MESSAGES | Permissions::ADD_REACTIONS;
    let general = s.servers[0].channels.iter_mut().find(|c| c.id == 1).expect("demo channel");
    general.overwrites = vec![fireside_proto::Overwrite { role: EVERYONE_ROLE, allow: Permissions::NONE, deny }];
}

/// Server settings → Emoji, one being renamed.
fn server_emoji_settings(s: &mut State) {
    demo(s);
    demo_custom_emoji(s);
    s.open_server_settings(ServerTab::Emoji);
    let mut edit = rune::TextEdit::new("campfire");
    edit.set_caret(edit.text.len());
    s.emoji_admin.renaming = Some(("campfire".into(), edit));
}

/// Made-up soundboard sounds on Night Owls, with "drum roll" as your entry sound.
fn demo_sounds(s: &mut State) {
    let names = ["air horn", "drum roll", "sad trombone", "crickets", "applause", "ba dum tss", "wow", "door creak"];
    let sounds = names
        .iter()
        .enumerate()
        .map(|(i, name)| fireside_proto::Sound { id: i as u32 + 1, name: (*name).into(), clip: [i as u8; 32] })
        .collect();
    if let Some(info) = &mut s.servers[0].info {
        info.sounds = sounds;
    }
    if let Some(me) = s.servers[0].users.iter_mut().find(|u| u.session == 1) {
        me.entry_sound = Some(2);
    }
}

/// The soundboard dialog, in Lounge.
fn soundboard(s: &mut State) {
    demo(s);
    demo_sounds(s);
    s.open_soundboard();
}

/// The soundboard dialog with names as long as they get, one of them your entry sound.
fn soundboard_long(s: &mut State) {
    demo(s);
    demo_sounds(s);
    if let Some(info) = &mut s.servers[0].info {
        info.sounds[0].name = "the long goodbye of the air horn".into();
        info.sounds[1].name = "WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW".into();
    }
    s.open_soundboard();
}

/// The soundboard dialog at its tallest: every sound a server can have, and a moderator has muted you.
fn soundboard_full(s: &mut State) {
    soundboard_long(s);
    if let Some(info) = &mut s.servers[0].info {
        for id in info.sounds.len() as u32 + 1..=fireside_proto::sound::MAX_SOUNDS as u32 {
            info.sounds.push(fireside_proto::Sound { id, name: format!("sound {id}"), clip: [id as u8; 32] });
        }
    }
    if let Some(me) = s.servers[0].users.iter_mut().find(|u| u.session == 1) {
        me.voice.server_mute = true;
    }
}

/// The soundboard dialog before anyone has added a sound, for someone who can add some.
fn soundboard_empty(s: &mut State) {
    demo(s);
    s.open_soundboard();
}

/// The same, for someone who can't.
fn soundboard_empty_member(s: &mut State) {
    demo(s);
    if let Some(me) = s.servers[0].users.iter_mut().find(|u| u.session == 1) {
        me.roles = vec![MEMBER];
    }
    s.open_soundboard();
}

/// Server settings → Soundboard, one being renamed.
fn server_soundboard_settings(s: &mut State) {
    demo(s);
    demo_sounds(s);
    s.open_server_settings(ServerTab::Soundboard);
    let mut edit = rune::TextEdit::new("air horn");
    edit.set_caret(edit.text.len());
    s.soundboard.renaming = Some((1, edit));
}

// ---------------------------------------------------------------------------------------------
// Webhooks and apps

/// Names as long as they get.
const LONG_WEBHOOK: &str = "Nightly integration test results";
const LONG_APP: &str = "Workshop deployment assistant v2";

/// Webhooks and apps on Night Owls: one of each with a picture, some with long names, and one
/// that's paused.
fn demo_integrations(s: &mut State) {
    use fireside_proto::integration::{
        App, AppCommand, AppSetup, Available, CommandInfo, Integrations as Listing, Webhook,
    };
    demo(s);
    demo_custom_emoji(s);
    let images: Vec<_> = s.servers[0].info.iter().flat_map(|i| &i.emoji).map(|e| e.image).collect();
    let owner = "ember-uid-0000000000000000000";
    let webhook = |id, channel, name: &str, avatar, last_used, paused: Option<&str>| Webhook {
        id,
        channel,
        name: name.into(),
        avatar,
        owner_uid: owner.into(),
        owner_nickname: "ember".into(),
        last_used,
        paused: paused.map(str::to_owned),
    };
    let webhooks = vec![
        webhook(1, 1, "Build alerts", Some(images[2]), Some(1_700_000_000), None),
        webhook(2, 7, LONG_WEBHOOK, None, None, None),
        webhook(
            3,
            1,
            "Garden sensors",
            None,
            Some(1_690_000_000),
            Some("its owner no longer has the Manage webhooks permission"),
        ),
    ];
    let command = |name: &str, description: &str| CommandInfo { name: name.into(), description: description.into() };
    let app = |id, name: &str, avatar, channels: &[i64], commands| App {
        id,
        setup: AppSetup {
            name: name.into(),
            avatar,
            endpoint: "https://bot.workshop.example/fireside/commands".into(),
            channels: channels.to_vec(),
            commands,
        },
        owner_uid: owner.into(),
        owner_nickname: "ember".into(),
        paused: None,
    };
    let apps = vec![
        app(1, "Campfire", Some(images[1]), &[1, 2], vec![command("roll", "Roll dice, like 2d6")]),
        app(
            2,
            LONG_APP,
            None,
            &[1, 2, 7],
            vec![
                command("deploy", "Deploy a branch to staging"),
                command(
                    "deploy-status",
                    "Show what's on each environment, who put it there, when, and what's waiting to go out",
                ),
                command("remind-everyone-about-the-raid-x", "Post tonight's raid time"),
            ],
        ),
    ];
    let commands = apps
        .iter()
        .flat_map(|a| {
            a.setup.commands.iter().map(|c| AppCommand {
                app: a.id,
                app_name: a.setup.name.clone(),
                channels: a.setup.channels.clone(),
                name: c.name.clone(),
                description: c.description.clone(),
            })
        })
        .collect();
    let avatars = vec![("webhook.1".to_owned(), images[2]), ("app.1".to_owned(), images[1])];
    let listing = Listing { webhooks, apps, webhooks_available: true, commands_available: true };
    for msg in [ServerMsg::Available(Available { commands, avatars }), ServerMsg::Integrations(listing)] {
        demo_says(s, msg);
    }
}

/// Server settings → Webhooks and apps, just after making one: its URL, which is made up.
fn webhook_settings(s: &mut State) {
    use fireside_proto::integration::{Secret, SecretFor};
    demo_integrations(s);
    s.open_server_settings(ServerTab::Integrations);
    let url = "https://fireside.example/api/webhooks/2/THIS-IS-AN-EXAMPLE-AND-NOT-A-REAL-SECRET";
    s.integrations.add_secret(1, SecretFor::Webhook(2), Secret(url.into()));
}

/// The same, making a webhook whose name was refused.
fn webhook_new(s: &mut State) {
    demo_integrations(s);
    s.open_server_settings(ServerTab::Integrations);
    s.edit_integration(integrations::Editing::Webhook(None), &mut rune::Tx::default());
    s.integration_form().name = rune::TextEdit::new("Juniper");
    s.integrations.problem = Some("\"Juniper\" is a member's name. Pick one nobody could mistake for a person".into());
}

/// The same, changing the only app there is.
fn app_edit(s: &mut State) {
    demo_integrations(s);
    let mut listing = s.integrations.listing(1).expect("demo_integrations lists some").clone();
    listing.webhooks.clear();
    listing.apps.remove(0);
    demo_says(s, ServerMsg::Integrations(listing));
    s.open_server_settings(ServerTab::Integrations);
    s.edit_integration(integrations::Editing::App(Some(2)), &mut rune::Tx::default());
}

/// The same, after someone else deleted one of its channels.
fn app_channel_gone(s: &mut State) {
    app_edit(s);
    let left = s.servers[0].channels.iter().filter(|c| c.id != 7).cloned().collect();
    demo_says(s, ServerMsg::ChannelsUpdated(left));
}

/// The same, after someone else deleted the webhook being changed.
fn webhook_gone(s: &mut State) {
    demo_integrations(s);
    s.open_server_settings(ServerTab::Integrations);
    s.edit_integration(integrations::Editing::Webhook(Some(1)), &mut rune::Tx::default());
    let mut listing = s.integrations.listing(1).expect("demo_integrations lists some").clone();
    listing.webhooks.retain(|w| w.id != 1);
    demo_says(s, ServerMsg::Integrations(listing));
}

/// The same, changing a webhook while reconnecting.
fn webhook_offline(s: &mut State) {
    demo_integrations(s);
    s.open_server_settings(ServerTab::Integrations);
    s.edit_integration(integrations::Editing::Webhook(Some(1)), &mut rune::Tx::default());
    s.reconnect_current();
}

/// The same, deleting one whose URL hasn't been copied.
fn webhook_delete_offline(s: &mut State) {
    webhook_settings(s);
    let which = fireside_proto::integration::SecretFor::Webhook(2);
    s.integrations.confirm = Some(integrations::Confirm::Delete(which));
    s.reconnect_current();
}

/// Messages from webhooks and an app among people's, one of them answered.
fn webhook_chat(s: &mut State) {
    demo_integrations(s);
    s.servers[0].text_channel = Some(1);
    let at = 1_700_000_000;
    let from = |id, uid: &str, name: &str, after, body: &str| TextMessage {
        author_uid: uid.into(),
        ..chat_message(id, name, at + after, body, None)
    };
    let mut list = vec![
        chat_message(1, "Juniper", at, "merging the lantern branch now, watch the build", None),
        from(
            2,
            "webhook.1",
            "Build alerts",
            60,
            "**lantern** passed in 4m 12s\nhttps://ci.workshop.example/builds/418",
        ),
        from(3, "webhook.1", "Build alerts", 90, "Deployed to staging. @everyone doesn't ping from here."),
        from(4, "webhook.2", LONG_WEBHOOK, 120, "214 passed, 1 skipped"),
        from(5, "app.1", "Campfire", 180, "> Juniper used /roll\n**9** (4 + 5)"),
        from(6, "app.2", LONG_APP, 240, "> ember used /deploy\nlantern is on staging"),
    ];
    let reply = answering(&list, 4);
    list.push(chat_message(7, "kestrel", at + 300, "that's the flaky one again", reply));
    demo_says(s, ServerMsg::History { channel: 1, messages: list });
}

/// The pins panel with a webhook's message and an app's.
fn webhook_pins(s: &mut State) {
    webhook_chat(s);
    let pinned = fireside_proto::Pin {
        by_uid: "ember-uid-0000000000000000000".into(),
        by_nickname: "ember".into(),
        at: 1_700_000_900,
    };
    let list = s.servers[0].messages[&1].iter().filter(|m| [4, 5].contains(&m.id));
    let list = list.map(|m| TextMessage { pinned: Some(pinned.clone()), ..m.clone() }).collect();
    s.servers[0].pins.insert(1, list);
    s.pins.open = Some((1, 1));
}

/// A `/` in the message box.
fn command_list(s: &mut State) {
    webhook_chat(s);
    s.draft = rune::TextEdit::new("/");
    s.draft.set_caret(1);
    s.draft.focused = true;
}

/// A command whose app didn't answer, back in the message box.
fn command_failed(s: &mut State) {
    webhook_chat(s);
    s.draft = rune::TextEdit::new("/deploy lantern");
    s.send_draft();
    let error = Some("Workshop deployment assistant v2 took too long to answer".into());
    demo_says(s, ServerMsg::CommandDone { id: 1, posted: false, error });
}

/// The same command after Enter, once its app has been deleted.
fn command_gone(s: &mut State) {
    command_failed(s);
    demo_says(s, ServerMsg::Available(Default::default()));
    s.send_draft();
}

// ---------------------------------------------------------------------------------------------
// GIF scenes (made-up previews; nothing is fetched)

/// A server offering GIF search with the picker open, showing `results` for `query`.
fn gif_picker_with(s: &mut State, query: &str, results: ui::gif_picker::Results) {
    demo(s);
    s.select_text_channel(1);
    open_gif_picker(s, query, results);
}

fn open_gif_picker(s: &mut State, query: &str, results: ui::gif_picker::Results) {
    use ui::gif_picker::GifPicker;
    s.settings.show_link_images = true;
    ensure_image_cache(s);
    let id = s.servers[0].bookmark.id;
    let channel = s.servers[0].text_channel.expect("a channel is open");
    let offer =
        fireside_proto::gifs::GifSearch { app_key: fireside_proto::gifs::AppKey("0".repeat(64)), content_filter: None };
    s.gifs.offers.insert(id, offer);
    s.gifs.picker = Some(GifPicker {
        server: id,
        channel,
        search: rune::TextEdit::new(query),
        asked: Some(query.to_owned()),
        seq: 1,
        results,
    });
}

/// Made-up results: coloured tiles of assorted shapes.
fn demo_gifs(s: &mut State, titles: &[&str]) -> Vec<fireside_core::gifs::Gif> {
    use fireside_core::gifs::{Gif, Media};
    use ui::gif_picker::Preview;
    let shapes = [(220, 124), (220, 220), (220, 165), (220, 290), (220, 140), (220, 180), (220, 124), (220, 240)];
    let mut gifs = Vec::new();
    for (i, title) in titles.iter().enumerate() {
        let (w, h) = shapes[i % shapes.len()];
        let media = |size: &str| Media {
            url: format!("https://static.klipy.com/ii/demo{i}/{size}.gif"),
            width: w,
            height: h,
            size: 1,
        };
        let gif = Gif {
            slug: format!("demo-{i}"),
            title: (*title).into(),
            preview: media("sm"),
            full: media("md"),
            placeholder: None,
        };
        if let Some(cache) = &s.image_cache {
            let image = cache.load(demo_tile_png(w, h, i));
            let _ = image.wait();
            s.gifs.previews.insert(gif.preview.url.clone(), Preview::Ready(image));
        }
        gifs.push(gif);
    }
    gifs
}

/// A soft two-colour gradient with a glowing ball, as PNG bytes.
fn demo_tile_png(w: u32, h: u32, seed: usize) -> Vec<u8> {
    let palettes = [
        ([255.0, 140.0, 60.0], [120.0, 30.0, 90.0]),
        ([70.0, 170.0, 255.0], [30.0, 40.0, 110.0]),
        ([120.0, 220.0, 140.0], [20.0, 80.0, 70.0]),
        ([250.0, 210.0, 90.0], [180.0, 70.0, 40.0]),
        ([200.0, 120.0, 255.0], [50.0, 30.0, 100.0]),
        ([255.0, 110.0, 150.0], [90.0, 30.0, 60.0]),
    ];
    let (top, bottom) = palettes[seed % palettes.len()];
    let (bx, by, br) = (w as f32 * (0.3 + 0.1 * (seed % 5) as f32), h as f32 * 0.55, h.min(w) as f32 * 0.22);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let t = y as f32 / h as f32;
            let mut c = [0.0f32; 3];
            for k in 0..3 {
                c[k] = top[k] + (bottom[k] - top[k]) * t;
            }
            let d = ((x as f32 - bx).powi(2) + (y as f32 - by).powi(2)).sqrt();
            let glow = (1.0 - d / (br * 1.8)).clamp(0.0, 1.0);
            for v in &mut c {
                *v += (255.0 - *v) * glow * 0.8;
            }
            rgba.extend([c[0] as u8, c[1] as u8, c[2] as u8, 255]);
        }
    }
    rune::encode_png_rgba8(w, h, &rgba).expect("encoding a demo tile")
}

fn shown(query: &str, gifs: Vec<fireside_core::gifs::Gif>, has_next: bool) -> ui::gif_picker::Results {
    ui::gif_picker::Results::Shown(ui::gif_picker::Shown {
        query: query.into(),
        gifs,
        page: 1,
        has_next,
        loading_more: false,
    })
}

/// The GIF picker showing trending GIFs.
fn gifs_trending(s: &mut State) {
    gif_picker_with(s, "", ui::gif_picker::Results::Idle);
    let titles = [
        "Campfire Dance",
        "Marshmallow Fail",
        "Cosy Cat",
        "Night Sky",
        "Thumbs Up",
        "Wave Hello",
        "Big Mood",
        "Applause",
    ];
    let gifs = demo_gifs(s, &titles);
    if let Some(p) = &mut s.gifs.picker {
        p.results = shown("", gifs, true);
    }
}

/// The GIF picker showing search results.
fn gifs_search(s: &mut State) {
    gif_picker_with(s, "fire", ui::gif_picker::Results::Idle);
    let gifs = demo_gifs(s, &["Fire Breathing", "This Is Fine", "Fireworks", "Hot Hot Hot", "Fire Emoji"]);
    if let Some(p) = &mut s.gifs.picker {
        p.results = shown("fire", gifs, false);
    }
}

/// A search with no results.
fn gifs_empty(s: &mut State) {
    gif_picker_with(s, "qzxjv", shown("qzxjv", Vec::new(), false));
}

/// KLIPY couldn't be reached.
fn gifs_error(s: &mut State) {
    gif_picker_with(s, "", ui::gif_picker::Results::Failed("couldn't find KLIPY (are you offline?)".into()));
}

/// "Show images from links" is off: the picker asks before contacting KLIPY.
fn gifs_privacy(s: &mut State) {
    gif_picker_with(s, "", ui::gif_picker::Results::Idle);
    s.settings.show_link_images = false;
}

/// Sent GIFs in chat: one shown (the link gives way to it), one waiting for a click because
/// "Show images from links" is off.
fn gifs_sent(s: &mut State) {
    gif_picker_with(s, "", ui::gif_picker::Results::Idle);
    s.gifs.picker = None;
    let shown_url = "https://static.klipy.com/ii/demo0/md.gif";
    let waiting_url = "https://static.klipy.com/ii/demo1/md.gif";
    let message = |id, nick: &str, body: &str| chat_message(id, nick, 0, body, None);
    if let Some(list) = s.servers[0].messages.get_mut(&1) {
        list.push(message(6, "Juniper", shown_url));
        list.push(message(7, "kestrel", waiting_url));
    }
    s.settings.show_link_images = false;
    s.load_link_image(shown_url);
    s.link_image_ready(shown_url.into(), Ok(demo_tile_png(320, 180, 0).into()));
    if let Some(ui::embeds::LinkImage::Ready(image)) = s.embeds.images.get(shown_url) {
        let _ = image.wait();
    }
}

// Video scenes: generated pictures, never a real screen or camera. A browser can't share or make
// them, so there these show the demo.
#[cfg(target_arch = "wasm32")]
use {
    demo as share_picker, demo as watching, demo as watching_full, demo as call_grid, demo as call_focus,
    demo as call_popouts, demo as camera_picker, demo as call_mirrored, demo as camera_picker_on,
    demo as camera_picker_mirrored, demo as share_chat, demo as share_call, demo as share_call_camera,
    demo as watching_in_a_full_call, demo as call_focus_share, demo as call_focus_camera, demo as share_picker_sound,
    demo as share_picker_screen, demo as share_sound, demo as share_sound_waiting, demo as share_sound_failed,
    demo as share_sound_blocked, demo as watching_sound, demo as watching_sound_muted,
};

/// The generated test picture at `w` x `h`, `t_ms` into its animation, scaled into a
/// `max_w` x `max_h` box, as RGBA.
#[cfg(not(target_arch = "wasm32"))]
fn test_picture(w: u32, h: u32, t_ms: u64, max_w: u32, max_h: u32) -> (u32, u32, Vec<u8>) {
    use fireside_video::{convert, synthetic::TestPattern};
    let bgra = TestPattern::new(w, h).render(t_ms);
    let (tw, th) = fireside_proto::video::fit_within(w, h, max_w, max_h);
    let mut rgba = Vec::new();
    convert::scale(&bgra, w, h, tw, th, &mut rgba);
    convert::bgra_to_rgba(&mut rgba);
    (tw, th, rgba)
}

/// Your camera's picture, holding a sign up to it, as it's shown in a tile.
#[cfg(not(target_arch = "wasm32"))]
fn camera_picture(mirrored: bool) -> rune::Pixels {
    use fireside_video::{convert, synthetic::TestPattern};
    /// "READ ME", 5 dots wide and 7 high each.
    const SIGN: [[u8; 7]; 7] = [
        [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        [0; 7],
        [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
    ];
    const DOT: usize = 20;
    let (w, h) = (1280usize, 720usize);
    let mut bgra = TestPattern::new(w as u32, h as u32).render(600);
    let mut paint = |x: usize, y: usize, (pw, ph): (usize, usize), grey: u8| {
        for row in y..y + ph {
            bgra[(row * w + x) * 4..(row * w + x + pw) * 4].fill(grey);
        }
    };
    let (sign_w, sign_h) = ((SIGN.len() * 6 + 1) * DOT, 9 * DOT);
    let (left, top) = ((w - sign_w) / 2, h - sign_h - 180);
    paint(left, top, (sign_w, sign_h), 250);
    for (i, letter) in SIGN.iter().enumerate() {
        for (y, dots) in letter.iter().enumerate() {
            for x in (0..5).filter(|x| dots >> (4 - x) & 1 == 1) {
                paint(left + (1 + i * 6 + x) * DOT, top + (1 + y) * DOT, (DOT, DOT), 20);
            }
        }
    }
    if mirrored {
        convert::mirror(&mut bgra, w as u32, w * 4);
    }
    let mut rgba = Vec::new();
    convert::scale(&bgra, w as u32, h as u32, 640, 360, &mut rgba);
    convert::bgra_to_rgba(&mut rgba);
    rune::Pixels::from_rgba(640, 360, rgba)
}

#[cfg(not(target_arch = "wasm32"))]
fn screen_share_limits(s: &mut State) {
    demo_says(s, ServerMsg::VideoLimits(fireside_proto::video::Limits::default()));
}

#[cfg(not(target_arch = "wasm32"))]
fn share_picker(s: &mut State) {
    use fireside_core::video::{CaptureSource, SourceId, Thumbnail};
    demo(s);
    screen_share_limits(s);
    s.open_share_picker();
    let source = |id, name: &str, detail: &str, width, height| CaptureSource {
        id,
        name: name.into(),
        detail: detail.into(),
        width,
        height,
    };
    let sources = vec![
        source(SourceId::Monitor(1), "Screen 1", "DELL U2723QE", 2560, 1440),
        source(SourceId::Monitor(2), "Screen 2", "LG HDR WFHD", 2560, 1080),
        source(SourceId::Window(11), "fireside — Visual Studio Code", "Code.exe", 1720, 1080),
        source(SourceId::Window(12), "Patch notes - Mozilla Firefox", "firefox.exe", 1440, 1000),
        source(SourceId::Window(13), "Blender 4.2", "blender.exe", 1920, 1080),
        source(SourceId::Window(14), "Terminal", "WindowsTerminal.exe", 1100, 640),
    ];
    s.apply(fireside_core::Event::ScreenSources(Ok(sources.clone())));
    // Every source but the last gets a preview; the last shows the loading placeholder.
    for (i, src) in sources.iter().take(sources.len() - 1).enumerate() {
        let (width, height, rgba) = test_picture(src.width, src.height, i as u64 * 700, 320, 180);
        let thumbnail = Thumbnail { width, height, rgba };
        s.apply(fireside_core::Event::ScreenThumbnail { id: src.id, thumbnail });
    }
    s.pick_source(SourceId::Window(11));
}

#[cfg(not(target_arch = "wasm32"))]
/// The picker on a server that carries sound, with a window's switched on.
fn share_picker_sound(s: &mut State) {
    share_picker(s);
    sound_allowed(s);
    let picker = s.video.picker.as_mut().unwrap();
    // There's no such window here to look at.
    picker.sound_check = Ok(());
    s.toggle_share_sound();
}

#[cfg(not(target_arch = "wasm32"))]
/// The same with a whole screen picked, which has no sound.
fn share_picker_screen(s: &mut State) {
    share_picker(s);
    sound_allowed(s);
    s.pick_source(fireside_core::video::SourceId::Monitor(1));
}

#[cfg(not(target_arch = "wasm32"))]
fn sound_allowed(s: &mut State) {
    let limits = fireside_proto::video::Limits { max_sound_bitrate: 128_000, ..Default::default() };
    demo_says(s, ServerMsg::VideoLimits(limits));
}

#[cfg(not(target_arch = "wasm32"))]
/// Browsing chat while you share a window with its sound, and someone watches.
fn share_sound(s: &mut State) {
    share_chat(s);
    share_with(s, fireside_core::video::ShareSound::On { quiet: false });
}

#[cfg(not(target_arch = "wasm32"))]
/// The same before anyone watches.
fn share_sound_waiting(s: &mut State) {
    share_chat(s);
    share_with(s, fireside_core::video::ShareSound::Waiting);
}

#[cfg(not(target_arch = "wasm32"))]
fn share_sound_failed(s: &mut State) {
    share_chat(s);
    share_with(s, fireside_core::video::ShareSound::Failed("the application closed".into()));
}

#[cfg(not(target_arch = "wasm32"))]
/// Sharing a window's sound after a moderator muted you.
fn share_sound_blocked(s: &mut State) {
    share_sound(s);
    if let Some(me) = s.servers[0].users.iter_mut().find(|u| u.session == 1) {
        me.voice.server_mute = true;
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn share_with(s: &mut State, sound: fireside_core::video::ShareSound) {
    let share = s.video.sharing.as_mut().unwrap();
    share.name = "Blender 4.2".into();
    share.with_sound = true;
    let status = share.status.as_mut().unwrap();
    if matches!(sound, fireside_core::video::ShareSound::On { .. }) {
        status.viewers = 1;
        let stats = &mut status.stats;
        (stats.paused, stats.fps, stats.bitrate) = (false, 30.0, 4_200_000);
    }
    status.sound = sound;
}

#[cfg(not(target_arch = "wasm32"))]
/// Watching a share that has sound, turned down a little.
fn watching_sound(s: &mut State) {
    use fireside_core::store::LocalUser;
    watching(s);
    s.video.streams.get_mut(&1).unwrap()[0].sound = true;
    s.set_stream_volume((1, 2, 0), LocalUser { muted: false, volume: 0.7 }, false);
}

#[cfg(not(target_arch = "wasm32"))]
fn watching_sound_muted(s: &mut State) {
    watching_sound(s);
    s.set_stream_volume((1, 2, 0), fireside_core::store::LocalUser { muted: true, volume: 0.7 }, false);
}

#[cfg(not(target_arch = "wasm32"))]
/// A live stream for the scenes.
fn stream(
    session: u32,
    stream: u8,
    source: fireside_proto::video::ShareSource,
    viewers: Vec<u32>,
) -> fireside_proto::video::VideoStream {
    let (width, height) = if source.is_camera() { (1280, 720) } else { (1920, 1080) };
    fireside_proto::video::VideoStream {
        session,
        stream,
        channel: 3,
        source,
        width,
        height,
        fps: 30,
        sound: false,
        av1: false,
        av1_viewers: Vec::new(),
        viewers,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn set_streams(s: &mut State, streams: Vec<fireside_proto::video::VideoStream>) {
    demo_says(s, ServerMsg::VideoStreams(streams));
}

#[cfg(not(target_arch = "wasm32"))]
/// Fills every received stream with a generated picture, each a little different.
fn fill_feeds(s: &mut State) {
    for (i, ((_, _, stream), feed)) in s.video.feeds.iter().enumerate() {
        let (w, h) = if *stream == 0 { (1920, 1080) } else { (1280, 720) };
        let (w, h, rgba) = test_picture(w, h, 1_300 + i as u64 * 1_900, w, h);
        feed.pixels.set(w, h, rgba);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn watching(s: &mut State) {
    use fireside_core::video::{RunId, ShareStats, SharingStatus, WatchStats};
    use fireside_proto::video::ShareSource;
    demo(s);
    screen_share_limits(s);
    // Juniper shares a screen and you watch it; you share a window that kestrel watches.
    set_streams(s, vec![stream(2, 0, ShareSource::Screen, vec![1]), stream(1, 0, ShareSource::Window, vec![3])]);
    let run = RunId::new();
    s.video.sharing = Some(screen_share::MyShare {
        run,
        server: 1,
        stream: 0,
        name: "fireside — Visual Studio Code".into(),
        preview: rune::Pixels::new(),
        large: Default::default(),
        with_sound: false,
        status: None,
    });
    let stats = ShareStats {
        width: 1720,
        height: 1080,
        source_width: 1720,
        source_height: 1080,
        fps: 29.8,
        bitrate: 1_420_000,
        target_bitrate: 3_900_000,
        frames: 1_788,
        keyframes: 4,
        skipped: 0,
        encode_ms: 3.0,
        h264: false,
        av1: true,
        hardware: true,
        paused: false,
    };
    s.apply(fireside_core::Event::Sharing(SharingStatus {
        run,
        stream: 0,
        stats,
        viewers: 1,
        sound: Default::default(),
    }));
    s.focus_stream(2, 0);
    s.sync_feeds();
    let (w, h, rgba) = test_picture(1920, 1080, 4_200, 1920, 1080);
    if let Some(feed) = s.video.feeds.get(&(1, 2, 0)) {
        feed.pixels.set(w, h, rgba);
    }
    let stats = WatchStats {
        width: 1920,
        height: 1080,
        fps: 30.0,
        bitrate: 2_350_000,
        latency_ms: Some(34.0),
        frames: 1_204,
        keyframe_requests: 1,
        av1: false,
        hardware: true,
        sound: None,
    };
    s.apply(fireside_core::Event::WatchStats { server: 1, session: 2, stream: 0, stats });
}

#[cfg(not(target_arch = "wasm32"))]
fn watching_full(s: &mut State) {
    watching(s);
    s.video.theater = true;
}

#[cfg(not(target_arch = "wasm32"))]
/// Lounge with cameras: yours, Juniper's (who also shares a screen), kestrel's two, and Moss
/// with none. Generated pictures, never a real camera.
fn call_grid(s: &mut State) {
    use fireside_core::video::{CameraId, RunId, ShareStats, SharingStatus};
    use fireside_proto::video::ShareSource;
    demo(s);
    screen_share_limits(s);
    if let Some(moss) = s.servers[0].users.iter_mut().find(|u| u.session == 4) {
        moss.voice_channel = Some(3);
    }
    s.servers[0].speaking.insert(2);
    s.local_speaking = false;
    set_streams(
        s,
        vec![
            stream(1, 1, ShareSource::Camera, vec![2, 3]),
            stream(2, 0, ShareSource::Screen, vec![]),
            stream(2, 1, ShareSource::Camera, vec![1, 3]),
            stream(3, 1, ShareSource::Camera, vec![1, 2]),
            stream(3, 2, ShareSource::Camera, vec![1, 2]),
        ],
    );
    let self_view = camera_picture(false);
    let run = RunId::new();
    s.video.cameras.push(camera::MyCamera {
        run,
        server: 1,
        stream: 1,
        device: CameraId("camera-c920".into()),
        name: "HD Pro Webcam C920".into(),
        self_view,
        large: Default::default(),
        mirrored: Default::default(),
        status: None,
    });
    let stats = ShareStats { width: 1280, height: 720, fps: 30.0, bitrate: 1_610_000, ..Default::default() };
    s.apply(fireside_core::Event::Sharing(SharingStatus {
        run,
        stream: 1,
        stats,
        viewers: 2,
        sound: Default::default(),
    }));
    s.video.call_open = Some(1);
    s.sync_feeds();
    fill_feeds(s);
}

/// The call with your camera flipped.
#[cfg(not(target_arch = "wasm32"))]
fn call_mirrored(s: &mut State) {
    call_grid(s);
    mirror_camera(s);
}

#[cfg(not(target_arch = "wasm32"))]
fn mirror_camera(s: &mut State) {
    let camera = &mut s.video.cameras[0];
    s.settings.mirrored_cameras.insert(camera.device.0.clone());
    camera.self_view = camera_picture(true);
}

/// The camera dialog with a camera that's on.
#[cfg(not(target_arch = "wasm32"))]
fn camera_picker_on(s: &mut State) {
    camera_picker(s);
    s.pick_camera(fireside_core::video::CameraId("camera-c920".into()));
}

#[cfg(not(target_arch = "wasm32"))]
fn camera_picker_mirrored(s: &mut State) {
    camera_picker_on(s);
    mirror_camera(s);
}

#[cfg(not(target_arch = "wasm32"))]
/// kestrel's overhead camera large, everyone else in the strip below.
fn call_focus(s: &mut State) {
    call_grid(s);
    s.focus_stream(3, 2);
    s.sync_feeds();
    fill_feeds(s);
}

#[cfg(not(target_arch = "wasm32"))]
/// Your own share large, with everyone's cameras in the strip below.
fn call_focus_share(s: &mut State) {
    call_grid(s);
    share_screen(s, 1920, 1080);
    s.focus_stream(1, 0);
    s.sync_feeds();
    fill_feeds(s);
}

#[cfg(not(target_arch = "wasm32"))]
/// Your own camera large.
fn call_focus_camera(s: &mut State) {
    call_grid(s);
    s.focus_stream(1, 1);
    s.sync_feeds();
    fill_feeds(s);
}

#[cfg(not(target_arch = "wasm32"))]
/// The call with Juniper's screen and one of kestrel's cameras in windows of their own.
fn call_popouts(s: &mut State) {
    call_grid(s);
    for key in [(1, 2, 0), (1, 3, 2)] {
        let window = ui::call::popout_window(s, key).expect("it's live, and not popped out yet");
        rune::scene_window(window);
    }
    s.sync_feeds();
    fill_feeds(s);
}

#[cfg(not(target_arch = "wasm32"))]
/// You alone in Lounge, sharing a `w` x `h` source that nobody watches.
fn sharing_alone(s: &mut State, w: u32, h: u32) {
    demo(s);
    screen_share_limits(s);
    for u in s.servers[0].users.iter_mut().filter(|u| u.session != 1) {
        u.voice_channel = None;
    }
    set_streams(s, vec![stream(1, 0, fireside_proto::video::ShareSource::Screen, vec![])]);
    share_screen(s, w, h);
}

#[cfg(not(target_arch = "wasm32"))]
/// Your share of a `w` x `h` source, with its picture.
fn share_screen(s: &mut State, w: u32, h: u32) {
    use fireside_core::video::{RunId, ShareStats, SharingStatus};
    let (pw, ph, rgba) = test_picture(w, h, 4_200, 640, 360);
    let preview = rune::Pixels::from_rgba(pw, ph, rgba);
    let run = RunId::new();
    s.video.sharing = Some(screen_share::MyShare {
        run,
        server: 1,
        stream: 0,
        name: "Screen 1".into(),
        preview,
        large: Default::default(),
        with_sound: false,
        status: None,
    });
    let stats =
        ShareStats { width: w, height: h, source_width: w, source_height: h, paused: true, ..Default::default() };
    s.apply(fireside_core::Event::Sharing(SharingStatus {
        run,
        stream: 0,
        stats,
        viewers: 0,
        sound: Default::default(),
    }));
}

#[cfg(not(target_arch = "wasm32"))]
/// Juniper's screen large, with everyone's cameras and your own share in the strip below.
fn watching_in_a_full_call(s: &mut State) {
    call_grid(s);
    share_screen(s, 1920, 1080);
    s.focus_stream(2, 0);
    s.sync_feeds();
    fill_feeds(s);
}

#[cfg(not(target_arch = "wasm32"))]
/// Browsing chat while you share: the picture is in the voice panel.
fn share_chat(s: &mut State) {
    sharing_alone(s, 1920, 1080);
}

#[cfg(not(target_arch = "wasm32"))]
/// The call view with a tall window shared and no camera on.
fn share_call(s: &mut State) {
    sharing_alone(s, 700, 1080);
    s.video.call_open = Some(1);
}

#[cfg(not(target_arch = "wasm32"))]
/// The call view with an ultrawide screen shared and your camera on.
fn share_call_camera(s: &mut State) {
    sharing_alone(s, 1920, 810);
    s.video.call_open = Some(1);
    let (w, h, rgba) = test_picture(1280, 720, 600, 640, 360);
    s.video.cameras.push(camera::MyCamera {
        run: fireside_core::video::RunId::new(),
        server: 1,
        stream: 1,
        device: fireside_core::video::CameraId("camera-c920".into()),
        name: "HD Pro Webcam C920".into(),
        self_view: rune::Pixels::from_rgba(w, h, rgba),
        large: Default::default(),
        mirrored: Default::default(),
        status: None,
    });
}

#[cfg(not(target_arch = "wasm32"))]
/// The camera dialog with two cameras, one of them on.
fn camera_picker(s: &mut State) {
    use fireside_core::video::{CameraDevice, CameraId};
    call_grid(s);
    s.open_camera_picker();
    let devices = vec![
        CameraDevice { id: CameraId("camera-c920".into()), name: "HD Pro Webcam C920".into() },
        CameraDevice { id: CameraId("camera-camlink".into()), name: "Cam Link 4K".into() },
    ];
    s.apply(fireside_core::Event::Cameras(Ok(devices)));
    s.pick_camera(CameraId("camera-camlink".into()));
    if let Some(picker) = &s.video.camera_picker {
        let (w, h, rgba) = test_picture(1920, 1080, 2_600, 640, 360);
        picker.preview.set(w, h, rgba);
    }
}

/// Demo conversations: Juniper (online on Night Owls), kestrel and Moss with unread messages,
/// and Wren, who isn't on any connected server, with two messages queued.
fn demo_conversations(s: &mut State) {
    use fireside_core::dm::{Contact, Conversation, DmEvent, DmMessage};
    let mut n = 0u8;
    let mut msg = |outgoing: bool, body: &str, stored: bool| {
        n += 1;
        DmMessage {
            id: [n; 16],
            outgoing,
            sent_at: 1_766_000_000 + i64::from(n) * 60,
            body: body.into(),
            stored_on: if outgoing && stored { vec![1] } else { vec![] },
            reply: None,
            attachments: vec![],
            files_on: vec![],
        }
    };
    let contact = |nick: &str, seen_on: &[u64]| Contact {
        uid: demo_uid(nick),
        public_key: [0; 32],
        nickname: nick.into(),
        avatar: None,
        seen_on: seen_on.iter().copied().collect(),
    };
    let conversations = [
        Conversation {
            contact: contact("Juniper", &[1]),
            messages: vec![
                msg(false, "are you around tonight? the raid group wants a fourth", true),
                msg(true, "Yes, after nine. Same voice channel as last time?", true),
                msg(false, "Listening Party, we're doing the soundtrack thing first", true),
                msg(true, "Perfect. I'll bring the playlist.", true),
            ],
            unread: 0,
        },
        Conversation {
            contact: contact("kestrel", &[1]),
            messages: vec![msg(false, "patched the server, invites should work again", true)],
            unread: 1,
        },
        Conversation {
            contact: contact("Moss", &[1, 2]),
            messages: vec![
                msg(false, "did you see the new icon?", true),
                msg(false, "I redid it in the brand colours", true),
                msg(false, "tell me honestly", true),
            ],
            unread: 3,
        },
        Conversation {
            contact: contact("Wren", &[3]),
            messages: vec![
                msg(false, "I'll be on the raid server tomorrow", true),
                msg(true, "Sounds good. Here's the plan for Saturday: meet at eight, Bramble leads.", false),
                msg(true, "And bring the level 24 identity, the raid server needs it now.", false),
            ],
            unread: 0,
        },
    ];
    let reachable =
        conversations.iter().filter(|c| c.contact.seen_on.contains(&1)).map(|c| c.contact.uid.clone()).collect();
    for c in conversations {
        s.apply(fireside_core::Event::Dm(DmEvent::Conversation(Box::new(c))));
    }
    s.apply(fireside_core::Event::Dm(DmEvent::Reachable(reachable)));
}

// ---------------------------------------------------------------------------------------------
// Presence scenes

/// Everyone's status: you on Do Not Disturb, Juniper too, kestrel idle (every device away from
/// the keyboard), Wren away on purpose, and Bramble invisible: in the voice tree, since they're in
/// a call, but not in the member list.
fn presence(s: &mut State) {
    demo(s);
    s.select_text_channel(1);
    let statuses = [
        ("ember", Presence::DoNotDisturb, false),
        ("Juniper", Presence::DoNotDisturb, false),
        ("kestrel", Presence::Online, true),
        ("Wren", Presence::Away, false),
        ("Bramble", Presence::Invisible, false),
    ];
    for (nick, presence, idle) in statuses {
        let mut user = s.servers[0].users.iter().find(|u| u.nickname == nick).expect("demo user").clone();
        user.presence = presence;
        user.idle = idle;
        demo_says(s, ServerMsg::UserUpdated(user));
    }
}

/// The status picker on your own card.
fn presence_picker(s: &mut State) {
    presence(s);
    s.me.profile = ember_profile();
    s.open_my_card("me/profile".into());
}

/// Direct messages show each contact's status from the servers you share.
fn presence_dms(s: &mut State) {
    presence(s);
    demo_conversations(s);
    s.select_dm("Juniper-uid-0000000000000000000");
}

fn dms(s: &mut State) {
    demo(s);
    demo_conversations(s);
    s.select_dm("Juniper-uid-0000000000000000000");
}

fn dms_queued(s: &mut State) {
    demo(s);
    demo_conversations(s);
    s.select_dm("Wren-uid-0000000000000000000");
    s.dms.draft = rune::TextEdit::new("See you there");
}

fn dms_empty(s: &mut State) {
    demo(s);
    s.open_dms();
}
