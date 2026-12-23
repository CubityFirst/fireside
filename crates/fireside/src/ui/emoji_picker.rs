//! The composer's emoji extras: the picker (search box and a grid by category) and the
//! `:shortcode` autocomplete popup, plus the chat view state they and spoilers need. The same
//! picker also picks reactions, opened from a message instead of the composer.

use std::collections::HashSet;

use fireside_core::store::SavedEmoji;
use fireside_proto::{ChannelId, MessageId};
use rune::{
    Align, El, Key, KeyEvent, PointerPress, PopupItem, PopupMenu, ScrollSpec, Side, TextEdit, TextStyle, Tx, col, el,
    row, text,
};

use super::emoji::{self, Choice, GROUPS};
use super::{custom_emoji, widgets};
use crate::state::State;
use crate::theme::{self, Palette};

/// Key of the composer field, for focusing it.
pub const COMPOSER: &str = "chat/composer";
/// The message box with its "Replying to" bar, which popups for the draft sit above.
pub const COMPOSER_BOX: &str = "chat/composer-box";
/// Key of the picker button, which the picker sits above.
pub const BUTTON: &str = "chat/emoji";
const SEARCH: &str = "emoji-picker/search";
/// Emoji per picker row.
const COLUMNS: usize = 9;
/// Most rows the autocomplete popup lists.
const SUGGESTIONS: usize = 8;

/// Chat view state that isn't about the server: the picker, autocomplete and revealed spoilers.
#[derive(Default)]
pub struct ChatUi {
    pub picker: Option<Picker>,
    /// Highlighted autocomplete row, for the query it was chosen in.
    pub suggest: (String, usize),
    /// The query whose autocomplete Escape closed (shown again once it changes).
    pub dismissed: Option<String>,
    /// Spoilers pressed open: (server bookmark id, message id, spoiler number).
    pub revealed: HashSet<(u64, i64, u16)>,
}

pub struct Picker {
    pub search: TextEdit,
    /// The tab chosen. One that isn't shown (nothing saved yet, or a server without emoji of its
    /// own) stands for the first that is.
    pub tab: Tab,
    /// Reacting to a message rather than writing in the composer.
    pub react: Option<ReactTo>,
}

impl Picker {
    /// Opens on favourites and recently used emoji, if there are any, for the composer.
    pub fn new() -> Self {
        Self { search: TextEdit::new(""), tab: Tab::Saved, react: None }
    }
}

/// The message a picker reacts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactTo {
    /// Bookmark id of its server.
    pub server: u64,
    pub channel: ChannelId,
    pub message: MessageId,
    /// Key of the control that opened it, which the picker sits beside.
    pub anchor: String,
}

/// The picker's tabs, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// Favourites and recently used, when there are some.
    Saved,
    /// The server's own emoji, when it has some.
    Server,
    /// One of [`GROUPS`], by index.
    Group(usize),
}

/// Recently used emoji the picker shows: two rows.
const RECENT: usize = COLUMNS * 2;
/// Recently used emoji kept, counting other servers' own, which show only on their server.
const RECENT_KEPT: usize = RECENT * 3;

/// Whether `a` and `b` are the same emoji: a server's own by id where the server gives ids,
/// else by name.
fn same(a: &SavedEmoji, b: &SavedEmoji) -> bool {
    a.server == b.server && if a.server.is_some() && a.id != 0 { a.id == b.id } else { a.emoji == b.emoji }
}

/// How `choice` is kept in settings. `None` for a server's own emoji with no server on screen.
fn saved(s: &State, choice: &Choice) -> Option<SavedEmoji> {
    Some(match choice {
        Choice::Unicode(e) => SavedEmoji { emoji: e.as_str().to_owned(), server: None, id: 0 },
        Choice::Custom(e) => {
            let server = s.current()?;
            // An older server's ids are only their place in its list, which a deletion shifts.
            let id = if server.supports(fireside_proto::emoji::TOKENS_SINCE) { e.id } else { 0 };
            SavedEmoji { emoji: e.name.clone(), server: Some(server.bookmark.id), id }
        }
    })
}

/// The emoji `saved` stands for here: `None` if it's another server's, or gone.
fn resolve(s: &State, saved: &SavedEmoji) -> Option<Choice> {
    match saved.server {
        None => emojis::get(&saved.emoji).filter(|e| emoji::offered(e)).map(Choice::Unicode),
        Some(server) => {
            s.current().filter(|sv| sv.bookmark.id == server)?;
            let list = custom_emoji::current(s);
            // By id, so a renamed one stays.
            let found = if saved.id != 0 {
                custom_emoji::by_id(list, saved.id)
            } else {
                custom_emoji::find(list, &saved.emoji)
            };
            found.cloned().map(Choice::Custom)
        }
    }
}

/// Up to `limit` of `list` that can be used here, as picker choices.
fn usable(s: &State, list: &[SavedEmoji], limit: usize) -> Vec<Choice> {
    list.iter().filter_map(|e| resolve(s, e)).take(limit).collect()
}

/// What the autocomplete popup offers for the shortcode being typed.
struct Suggestions {
    /// Byte offset of the shortcode's `:` in the draft.
    colon: usize,
    /// `"<colon>:<query>"`: tells this shortcode from an earlier one with the same text.
    key: String,
    query: String,
    /// Matches and the shortcode each matched by.
    found: Vec<(Choice, String)>,
}

fn suggestions(s: &State) -> Option<Suggestions> {
    let draft = &s.draft;
    if !draft.focused || draft.anchor != draft.focus {
        return None;
    }
    let (colon, query) = emoji::shortcode_query(&draft.text, draft.focus)?;
    let key = format!("{colon}:{query}");
    if s.chat.dismissed.as_deref() == Some(key.as_str()) || s.in_chip(colon) {
        return None;
    }
    let found = emoji::suggest(query, custom_emoji::current(s), SUGGESTIONS);
    (!found.is_empty()).then(|| Suggestions { colon, key, query: query.to_owned(), found })
}

fn highlighted(s: &State, key: &str, len: usize) -> usize {
    if s.chat.suggest.0 == key { s.chat.suggest.1.min(len.saturating_sub(1)) } else { 0 }
}

impl State {
    /// The composer's smiley button: opens its picker, or closes it. A reaction picker open
    /// meanwhile gives way to it.
    pub fn toggle_emoji_picker(&mut self, tx: &mut Tx) {
        if self.chat.picker.as_ref().is_some_and(|p| p.react.is_none()) {
            self.close_emoji_picker(tx);
        } else {
            self.chat.picker = Some(Picker::new());
            tx.focus_when_shown(SEARCH, false);
        }
    }

    /// Opens the picker to react to a message in the server on screen, beside the control keyed
    /// `anchor`. The same control again closes it.
    pub fn open_reaction_picker(&mut self, channel: ChannelId, message: MessageId, anchor: String, tx: &mut Tx) {
        // Its menu may have been open while you were moved to another channel, or the message or
        // your permission went.
        let here = self.current().filter(|s| {
            s.text_channel == Some(channel) && s.can_react(channel) && s.message(channel, message).is_some()
        });
        let Some(server) = here.map(|s| s.bookmark.id) else { return };
        let target = ReactTo { server, channel, message, anchor };
        if self.chat.picker.as_ref().and_then(|p| p.react.as_ref()) == Some(&target) {
            self.close_emoji_picker(tx);
            return;
        }
        self.chat.picker = Some(Picker { react: Some(target), ..Picker::new() });
        tx.focus_when_shown(SEARCH, false);
    }

    /// After something from a server: closes the reaction picker if its message is gone or you may
    /// no longer add reactions there, so it doesn't come back by itself if that's undone.
    pub(crate) fn drop_stale_reaction_picker(&mut self) {
        let Some(target) = self.chat.picker.as_ref().and_then(|p| p.react.as_ref()) else { return };
        let server = self.servers.iter().find(|s| s.bookmark.id == target.server);
        if !server.is_some_and(|s| s.can_react(target.channel) && s.message(target.channel, target.message).is_some()) {
            self.chat.picker = None;
        }
    }

    /// The message on screen the picker is reacting to, if it's open for one and you may add
    /// reactions there.
    pub fn reacting_to(&self) -> Option<MessageId> {
        let target = self.chat.picker.as_ref()?.react.as_ref()?;
        let server = self.current()?;
        (server.bookmark.id == target.server
            && server.text_channel == Some(target.channel)
            && server.can_react(target.channel))
        .then_some(target.message)
        .filter(|&m| server.message(target.channel, m).is_some())
    }

    /// Something was picked: a reaction to the message the picker is open for, or otherwise an
    /// emoji for the composer. Either way the picker closes.
    fn pick_emoji(&mut self, choice: &Choice, tx: &mut Tx) {
        match self.chat.picker.as_ref().and_then(|p| p.react.clone()) {
            Some(target) => {
                if self.reacting_to() == Some(target.message) {
                    self.react_with(target.channel, target.message, choice);
                    self.note_emoji_used(choice);
                }
                self.close_emoji_picker(tx);
            }
            None => self.insert_emoji(choice, tx),
        }
    }

    pub fn close_emoji_picker(&mut self, tx: &mut Tx) {
        self.chat.picker = None;
        tx.focus(COMPOSER, false);
    }

    /// Puts `choice` at the composer's caret (over any selection) and closes the picker.
    pub fn insert_emoji(&mut self, choice: &Choice, tx: &mut Tx) {
        self.put_emoji(choice);
        self.close_emoji_picker(tx);
    }

    /// Puts `choice` over the composer's selection: the emoji itself, or for the server's own a
    /// pill that shows its image, steps and deletes as one, and is `:name:` in the text.
    fn put_emoji(&mut self, choice: &Choice) {
        match choice {
            Choice::Unicode(e) => self.draft.insert(e.as_str()),
            Choice::Custom(e) => self.draft.insert_pill(e.name.clone(), &choice.text()),
        }
        self.note_emoji_used(choice);
    }

    /// Puts `choice` first in the recently used emoji.
    fn note_emoji_used(&mut self, choice: &Choice) {
        let Some(used) = saved(self, choice) else { return };
        let recent = &mut self.settings.recent_emoji;
        if recent.first().is_some_and(|r| same(r, &used) && r.emoji == used.emoji) {
            return;
        }
        recent.retain(|r| !same(r, &used));
        recent.insert(0, used);
        recent.truncate(RECENT_KEPT);
        self.save_settings();
    }

    /// Whether `choice` is one of the favourites.
    fn is_favourite_emoji(&self, choice: &Choice) -> bool {
        saved(self, choice).is_some_and(|e| self.settings.favourite_emoji.iter().any(|f| same(f, &e)))
    }

    /// Adds `choice` to the favourites, or takes it out.
    pub fn toggle_favourite_emoji(&mut self, choice: &Choice) {
        let Some(e) = saved(self, choice) else { return };
        let favourites = &mut self.settings.favourite_emoji;
        if favourites.iter().any(|f| same(f, &e)) {
            favourites.retain(|f| !same(f, &e));
        } else {
            favourites.push(e);
        }
        self.save_settings();
    }

    /// Takes `choice` out of the recently used emoji.
    fn forget_recent_emoji(&mut self, choice: &Choice) {
        let Some(e) = saved(self, choice) else { return };
        self.settings.recent_emoji.retain(|r| !same(r, &e));
        self.save_settings();
    }

    /// Right-click on an emoji in the picker (`recent`: in the recently used section).
    fn emoji_menu(&mut self, choice: Choice, recent: bool, at: PointerPress, tx: &mut Tx) {
        let label = if self.is_favourite_emoji(&choice) { "Remove from favourites" } else { "Add to favourites" };
        let mut menu = PopupMenu::new().item(PopupItem::new("favourite", label));
        if recent {
            menu = menu.item(PopupItem::new("forget", "Remove from recently used"));
        }
        tx.popup_menu(menu, at, move |s: &mut State, pick, _| match pick {
            Some("favourite") => s.toggle_favourite_emoji(&choice),
            Some("forget") => s.forget_recent_emoji(&choice),
            _ => {}
        });
    }

    /// Typing the `:` that closes a known shortcode turns it into its emoji there and then, the
    /// way Discord does. `false` when the text before the caret isn't one.
    fn finish_shortcode(&mut self) -> bool {
        let caret = self.draft.focus;
        if self.draft.anchor != caret {
            return false;
        }
        let Some((colon, query)) = emoji::closing_shortcode(&self.draft.text, caret) else { return false };
        if self.in_chip(colon) {
            return false;
        }
        // Like sending, which turns `:Fire:` into 🔥 too.
        let name = query.to_ascii_lowercase();
        let choice = match custom_emoji::find(custom_emoji::current(self), &name) {
            Some(e) => Choice::Custom(e.clone()),
            None => match emojis::get_by_shortcode(&name) {
                Some(e) => Choice::Unicode(e),
                None => return false,
            },
        };
        self.draft.set_selection(colon, caret);
        self.put_emoji(&choice);
        self.chat.suggest = Default::default();
        true
    }

    /// Keys the composer sees before editing: autocomplete navigation, and Escape for the picker.
    pub fn composer_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        // A dismissal lasts while its shortcode is being typed; forget it once none is.
        if emoji::shortcode_query(&self.draft.text, self.draft.focus).is_none() {
            self.chat.dismissed = None;
        }
        let m = event.mods;
        if m.ctrl || m.alt || m.logo {
            return false;
        }
        if matches!(&event.key, Key::Text(t) if t == ":") && self.finish_shortcode() {
            return true;
        }
        let Some(Suggestions { colon, key, found, .. }) = suggestions(self) else {
            if event.key == Key::Escape && self.chat.picker.is_some() {
                self.close_emoji_picker(tx);
                return true;
            }
            return false;
        };
        let current = highlighted(self, &key, found.len());
        match event.key {
            Key::Up | Key::Down => {
                let n = found.len();
                let next = if event.key == Key::Up { (current + n - 1) % n } else { (current + 1) % n };
                self.chat.suggest = (key, next);
            }
            Key::Tab | Key::Enter if !m.shift => self.accept_suggestion(colon, &found[current].0),
            Key::Escape => self.chat.dismissed = Some(key),
            _ => return false,
        }
        true
    }

    /// Replaces the `:query` before the caret with `choice` and a space.
    fn accept_suggestion(&mut self, colon: usize, choice: &Choice) {
        let caret = self.draft.focus;
        self.draft.set_selection(colon, caret);
        self.put_emoji(choice);
        self.draft.insert(" ");
        self.chat.suggest = Default::default();
    }
}

/// The autocomplete popup above the composer while a `:shortcode` is being typed.
pub fn autocomplete(s: &State, p: &Palette) -> Option<El> {
    let Suggestions { colon, key, query, found } = suggestions(s)?;
    let current = highlighted(s, &key, found.len());
    let mut list = col()
        .key("emoji-suggest")
        .w(360.0)
        .padding(6.0)
        .gap(2.0)
        .radius(10.0)
        .fill(p.sidebar)
        .border(1.0, p.separator)
        // Rows that drop out as the query narrows fade where they were; keep them in the box.
        .clip_rounded(10.0)
        .child(
            text(format!("EMOJI MATCHING :{query}"))
                .font(theme::SECTION)
                .color(p.faint)
                .px(8.0)
                .pt(4.0)
                .pb(4.0)
                .single_line(),
        );
    for (i, (choice, code)) in found.into_iter().enumerate() {
        // A server's emoji can share a name with a standard one (its `:parrot:` and 🦜).
        let row_key = match choice {
            Choice::Unicode(_) => format!("emoji-suggest/{code}"),
            Choice::Custom(_) => format!("emoji-suggest/server/{code}"),
        };
        list = list.child(
            row()
                .key(row_key)
                .role("option")
                .label(format!(":{code}:"))
                .w_full()
                .h(34.0)
                .px(8.0)
                .gap(10.0)
                .center_y()
                .radius(6.0)
                .fill(if i == current { p.selected } else { rune::Color::TRANSPARENT })
                .hover_fill(p.hover)
                .child(el().size(24.0, 24.0).center().child(glyph(s, &choice, 20.0, p)))
                .child(text(format!(":{code}:")).font(theme::BODY).color(p.text).single_line().grow(1.0).shrink())
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.accept_suggestion(colon, &choice);
                    tx.focus(COMPOSER, false);
                }),
        );
    }
    Some(list.anchored(super::voice_messages::lists_above(s), Side::Top, Align::Start, 8.0))
}

/// How `choice` looks in the popup and picker: its glyph, or the server's image for it.
fn glyph(s: &State, choice: &Choice, size: f32, p: &Palette) -> El {
    match choice {
        Choice::Unicode(e) => text(e.as_str()).font(TextStyle::new(size, 400.0)),
        Choice::Custom(e) => custom_emoji::picture(s, e, size * 1.15, p),
    }
}

/// The smiley button at the composer's right end.
pub fn button(s: &State, enabled: bool, p: &Palette) -> El {
    let open = s.chat.picker.as_ref().is_some_and(|p| p.react.is_none());
    let b = el()
        .key(BUTTON)
        .role("button")
        .label("Emoji")
        .help("Emoji")
        .size(34.0, 34.0)
        .center()
        .radius(8.0)
        .fill(if open { p.selected } else { rune::Color::TRANSPARENT })
        .hover_fill(p.hover)
        .layer_opacity(if enabled { 1.0 } else { 0.4 })
        .child(text("🙂").font(TextStyle::new(20.0, 400.0)));
    if enabled { b.on_press(|s: &mut State, tx: &mut Tx| s.toggle_emoji_picker(tx)) } else { b }
}

/// Which part of the picker an emoji is in, which its key and right-click menu go by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Plain,
    Favourites,
    Recent,
}

/// One emoji in the picker's grid: a press puts it in the draft, a right-click offers to make it
/// a favourite (or not).
fn cell(s: &State, choice: &Choice, section: Section, p: &Palette) -> El {
    let picked = choice.text();
    let (label, help) = match choice {
        Choice::Unicode(e) => {
            (e.name().to_owned(), e.shortcode().map_or_else(|| e.name().to_owned(), |c| format!(":{c}:")))
        }
        Choice::Custom(_) => (picked.clone(), picked.clone()),
    };
    // An emoji can be in both saved sections, so theirs get keys of their own.
    let key = match section {
        Section::Plain => format!("emoji-picker/{picked}"),
        Section::Favourites => format!("emoji-picker/favourite/{picked}"),
        Section::Recent => format!("emoji-picker/recent/{picked}"),
    };
    let (chosen, for_menu) = (choice.clone(), choice.clone());
    el().key(key)
        .role("button")
        .label(label)
        .help(help)
        .size(38.0, 38.0)
        .center()
        .radius(6.0)
        .hover_fill(p.hover)
        .child(glyph(s, choice, 24.0, p))
        .on_press(move |s: &mut State, tx: &mut Tx| s.pick_emoji(&chosen, tx))
        .on_secondary_press(move |s: &mut State, at, tx: &mut Tx| {
            s.emoji_menu(for_menu.clone(), section == Section::Recent, at, tx);
        })
}

/// The open picker, and a transparent layer behind it that closes it on an outside press.
pub fn picker(s: &State, p: &Palette, max_h: f32) -> Vec<El> {
    let Some(picker) = &s.chat.picker else { return Vec::new() };
    // Beside the composer's button, or the control on the message it reacts to (while that
    // message is on screen).
    let anchor = match &picker.react {
        Some(target) if s.reacting_to() == Some(target.message) => target.anchor.clone(),
        Some(_) => return Vec::new(),
        None => BUTTON.to_owned(),
    };
    let query = picker.search.text.trim();
    let custom = custom_emoji::current(s);
    let favourites = usable(s, &s.settings.favourite_emoji, usize::MAX);
    let recent = usable(s, &s.settings.recent_emoji, RECENT);
    // Favourites and recently used first, then the server's own, when there are some of each.
    let mut shown = Vec::new();
    if !favourites.is_empty() || !recent.is_empty() {
        shown.push(Tab::Saved);
    }
    if !custom.is_empty() {
        shown.push(Tab::Server);
    }
    shown.extend((0..GROUPS.len()).map(Tab::Group));
    let tab = if shown.contains(&picker.tab) { picker.tab } else { shown[0] };

    let search = widgets::input(&picker.search, SEARCH, "Search emoji", "Find the perfect emoji", p)
        .single_line()
        .on_edit(|s: &mut State| &mut s.chat.picker.as_mut().expect("picker open").search)
        .on_submit(|s: &mut State, tx: &mut Tx| {
            let query = s.chat.picker.as_ref().map(|p| p.search.text.clone()).unwrap_or_default();
            if let Some(first) = emoji::search(&query, custom_emoji::current(s), 1).first() {
                s.pick_emoji(first, tx);
            }
        });

    let mut tabs = row().w_full().gap(2.0).px(8.0);
    // As wide as fit in the panel (380, less 8 each side), up to 36.
    let n = shown.len() as f32;
    let tab_w = ((364.0 - 2.0 * (n - 1.0)) / n).floor().min(36.0);
    let glyph_icon = |icon: &str| text(icon.to_owned()).font(TextStyle::new(18.0, 400.0));
    for &t in &shown {
        let (key, label, icon) = match t {
            Tab::Saved => ("saved".to_owned(), "Favourites and recently used", glyph_icon("🕒")),
            Tab::Server => ("server".to_owned(), "This server's emoji", custom_emoji::picture(s, &custom[0], 20.0, p)),
            Tab::Group(g) => (format!("group-{g}"), GROUPS[g].1, glyph_icon(GROUPS[g].2)),
        };
        let selected = query.is_empty() && tab == t;
        tabs = tabs.child(
            el().key(format!("emoji-picker/tab-{key}"))
                .role("tab")
                .label(label)
                .help(label)
                .size(tab_w, 32.0)
                .center()
                .radius(6.0)
                .fill(if selected { p.selected } else { rune::Color::TRANSPARENT })
                .hover_fill(p.hover)
                .layer_opacity(if selected { 1.0 } else { 0.6 })
                .child(icon)
                .on_press(move |s: &mut State| {
                    if let Some(picker) = &mut s.chat.picker {
                        picker.tab = t;
                        picker.search = TextEdit::new("");
                    }
                }),
        );
    }

    // Each section: its heading, the emoji in it, and their keys' prefix.
    let mut sections: Vec<(String, Vec<Choice>, Section)> = Vec::new();
    let mut hint = None;
    if !query.is_empty() {
        let found = emoji::search(query, custom, 270);
        sections.push((format!("RESULTS FOR \u{201c}{query}\u{201d}"), found, Section::Plain));
    } else {
        match tab {
            Tab::Saved => {
                if favourites.is_empty() {
                    hint = Some("Right-click an emoji to add it to your favourites.");
                } else {
                    sections.push(("FAVOURITES".into(), favourites, Section::Favourites));
                }
                if !recent.is_empty() {
                    sections.push(("RECENTLY USED".into(), recent, Section::Recent));
                }
            }
            Tab::Server => {
                let name = s.current().map_or("this server", |sv| sv.bookmark.name.as_str());
                sections.push((
                    name.to_uppercase(),
                    custom.iter().cloned().map(Choice::Custom).collect(),
                    Section::Plain,
                ));
            }
            Tab::Group(g) => {
                let (group, label, _) = GROUPS[g];
                sections.push((
                    label.to_uppercase(),
                    emoji::in_group(group).map(Choice::Unicode).collect(),
                    Section::Plain,
                ));
            }
        }
    }
    let mut grid = col().w_full().px(8.0).pb(8.0).gap(2.0);
    for (title, list, section) in sections {
        // Keyed, so the rows of one section aren't taken for another's as they come and go.
        let mut part = col().key(format!("emoji-picker/section/{title}")).w_full().gap(2.0);
        part = part.child(text(title).font(theme::SECTION).color(p.faint).px(4.0).pt(4.0).pb(6.0).single_line());
        if list.is_empty() {
            part = part.child(text("No emoji match that.").font(theme::BODY).color(p.faint).px(4.0).py(12.0));
        }
        for chunk in list.chunks(COLUMNS) {
            part = part.child(row().gap(2.0).children(chunk.iter().map(|choice| cell(s, choice, section, p))));
        }
        grid = grid.child(part);
    }
    if let Some(hint) = hint {
        grid =
            grid.child(text(hint).key("emoji-picker/hint").font(theme::LABEL).color(p.faint).px(4.0).pt(10.0).wrap());
    }

    let panel = col()
        .key("emoji-picker")
        .w(380.0)
        .h(max_h.min(420.0))
        .radius(12.0)
        .fill(p.sidebar)
        .border(1.0, p.separator)
        .clip_rounded(12.0)
        .on_escape(|s: &mut State, tx: &mut Tx| s.close_emoji_picker(tx))
        .child(el().w_full().padding(8.0).child(search))
        .child(tabs)
        .child(el().w_full().h(1.0).mt(6.0).fill(p.separator))
        .child(col().key("emoji-picker/grid").w_full().grow(1.0).shrink().scroll(ScrollSpec::default()).child(grid))
        .anchored(anchor.clone(), Side::Top, Align::End, 8.0);
    let scrim = el()
        .key("emoji-picker/scrim")
        .size(8000.0, 8000.0)
        .anchored_backdrop(anchor)
        .on_press(|s: &mut State, tx: &mut Tx| s.close_emoji_picker(tx));
    vec![scrim, panel]
}

#[cfg(test)]
mod tests {
    use rune::{Env, Key, KeyEvent, Mods, Runtime, TextEdit};

    use super::*;

    fn press(rt: &mut Runtime<State>, key: Key) {
        rt.key(KeyEvent { key, mods: Mods::default() });
        rt.frame(0.0);
    }

    /// Typing `:fi`, picking 🔥 from the popup with the keyboard, then 😀 from the picker.
    #[test]
    fn autocomplete_and_picker_fill_the_draft() {
        let mut s = crate::offline_state();
        crate::chat_formatting(&mut s);
        s.chat.picker = None;
        s.draft = TextEdit::new("");
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.click(COMPOSER);
        rt.frame(0.0);
        for c in ["h", "i", " ", ":", "f", "i"] {
            press(&mut rt, Key::Text(c.into()));
        }
        assert_eq!(rt.state.draft.text, "hi :fi");
        assert!(rt.find("emoji-suggest").is_some(), "popup shows while typing a shortcode");

        // :fist:, :fish:, :fire:
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.draft.text, "hi 🔥 ", "Enter takes the highlighted emoji instead of sending");
        assert!(rt.find("emoji-suggest").is_none());

        // Escape hides the popup without changing the draft.
        for c in [":", "t", "a"] {
            press(&mut rt, Key::Text(c.into()));
        }
        assert!(rt.find("emoji-suggest").is_some());
        press(&mut rt, Key::Escape);
        assert!(rt.find("emoji-suggest").is_none());
        assert_eq!(rt.state.draft.text, "hi 🔥 :ta");
        press(&mut rt, Key::Backspace);
        press(&mut rt, Key::Backspace);
        press(&mut rt, Key::Backspace);
        // Typing the same shortcode again offers it again.
        for c in [":", "t", "a"] {
            press(&mut rt, Key::Text(c.into()));
        }
        assert!(rt.find("emoji-suggest").is_some(), "a dismissal lasts only while that shortcode is typed");
        press(&mut rt, Key::Escape);
        for _ in 0..3 {
            press(&mut rt, Key::Backspace);
        }

        rt.click(BUTTON);
        rt.frame(0.0);
        assert!(rt.state.chat.picker.is_some());
        assert!(rt.find("emoji-picker/recent/🔥").is_some(), "it opens on recently used");
        rt.click("emoji-picker/tab-group-0");
        rt.frame(0.0);
        rt.click("emoji-picker/😀");
        rt.frame(0.0);
        assert!(rt.state.chat.picker.is_none(), "picking closes the picker");
        assert_eq!(rt.state.draft.text, "hi 🔥 😀");

        // An outside press closes it too.
        rt.click(BUTTON);
        rt.frame(0.0);
        rt.click("emoji-picker/scrim");
        rt.frame(0.0);
        assert!(rt.state.chat.picker.is_none());
    }

    fn right_click(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).expect(key);
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
    }

    /// Emoji put in the draft go first in "recently used", and a right-click makes one a
    /// favourite; the picker opens on both.
    #[test]
    fn recent_and_favourite_emoji() {
        let mut s = crate::offline_state();
        crate::custom_emoji_chat(&mut s);
        // A server that gives its emoji ids.
        s.servers[0].protocol = fireside_proto::PROTOCOL_VERSION;
        s.chat.picker = None;
        s.draft = TextEdit::new("");
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.click(BUTTON);
        rt.frame(0.0);
        assert!(rt.find("emoji-picker/tab-saved").is_none(), "nothing used yet");
        rt.click("emoji-picker/:campfire:");
        rt.frame(0.0);

        // Typed shortcodes count too, newest first, and using one again moves it up.
        rt.click(COMPOSER);
        rt.frame(0.0);
        for c in " :fire: :tada: :campfire:".split_inclusive(|_| true) {
            press(&mut rt, Key::Text(c.into()));
        }
        let recent: Vec<_> = rt.state.settings.recent_emoji.iter().map(|e| e.emoji.as_str()).collect();
        assert_eq!(recent, ["campfire", "🎉", "🔥"]);

        rt.click(BUTTON);
        rt.frame(0.0);
        assert!(rt.find("emoji-picker/tab-saved").is_some());
        assert!(rt.find("emoji-picker/recent/🔥").is_some(), "it opens on recently used");
        assert!(rt.find("emoji-picker/recent/:campfire:").is_some());
        assert!(rt.find("emoji-picker/favourite/🔥").is_none());

        right_click(&mut rt, "emoji-picker/recent/🔥");
        let menu = rt.popup_menu().expect("a menu opens");
        assert!(menu.find("forget").is_some());
        rt.resolve_popup(Some("favourite")).unwrap();
        rt.frame(0.0);
        assert!(rt.find("emoji-picker/favourite/🔥").is_some(), "now a favourite, and still recent");
        assert!(rt.find("emoji-picker/recent/🔥").is_some());

        // Favourites can be made from any tab, and taken out again.
        rt.click("emoji-picker/tab-group-0");
        rt.frame(0.0);
        right_click(&mut rt, "emoji-picker/😀");
        assert!(rt.popup_menu().expect("a menu opens").find("forget").is_none());
        rt.resolve_popup(Some("favourite")).unwrap();
        rt.frame(0.0);
        rt.click("emoji-picker/tab-saved");
        rt.frame(0.0);
        assert!(rt.find("emoji-picker/favourite/😀").is_some());
        right_click(&mut rt, "emoji-picker/favourite/🔥");
        rt.resolve_popup(Some("favourite")).unwrap();
        rt.frame(0.0);
        assert!(rt.find("emoji-picker/favourite/🔥").is_none());
        let favourites: Vec<_> = rt.state.settings.favourite_emoji.iter().map(|e| e.emoji.as_str()).collect();
        assert_eq!(favourites, ["😀"]);

        right_click(&mut rt, "emoji-picker/recent/🎉");
        rt.resolve_popup(Some("forget")).unwrap();
        rt.frame(0.0);
        assert!(rt.find("emoji-picker/recent/🎉").is_none());

        // A server's own emoji are kept by id, so a renamed one stays, and show only on its server.
        let server = rt.state.current_mut().unwrap();
        let info = server.info.as_mut().unwrap();
        info.emoji.iter_mut().find(|e| e.name == "campfire").unwrap().name = "bonfire".into();
        let reopen = |rt: &mut Runtime<State>| {
            for _ in 0..2 {
                rt.click(BUTTON);
                rt.frame(0.0);
            }
        };
        reopen(&mut rt);
        assert!(rt.find("emoji-picker/recent/:bonfire:").is_some());
        rt.state.current_mut().unwrap().bookmark.id = 99;
        reopen(&mut rt);
        assert!(rt.find("emoji-picker/recent/:bonfire:").is_none());
        assert!(rt.find("emoji-picker/recent/🔥").is_some());
    }

    /// The server's own emoji: on the picker's first tab, offered first while typing, and sent
    /// as `:name:` while standard shortcodes still become emoji.
    #[test]
    fn server_emoji_go_in_as_names() {
        let mut s = crate::offline_state();
        crate::custom_emoji_chat(&mut s);
        s.chat.picker = None;
        s.draft = TextEdit::new("");
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.click(BUTTON);
        rt.frame(0.0);
        rt.click("emoji-picker/:campfire:");
        rt.frame(0.0);
        assert_eq!(rt.state.draft.text, ":campfire:");

        rt.click(COMPOSER);
        rt.frame(0.0);
        for c in [" ", ":", "g", "o"] {
            press(&mut rt, Key::Text(c.into()));
        }
        assert!(rt.find("emoji-suggest/server/gold_star").is_some(), "the server's :gold_star: is offered");
        assert!(rt.find("emoji-suggest/gold_star").is_none(), "no standard emoji is called that");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.draft.text, ":campfire: :gold_star: ");
        let pills: Vec<_> = rt.state.draft.pills().map(|(r, id)| (r, id.to_owned())).collect();
        assert_eq!(pills, [(0..10, "campfire".to_owned()), (11..22, "gold_star".to_owned())], "both show as images");
        for c in [":", "t", "a", "d", "a", ":"] {
            press(&mut rt, Key::Text(c.into()));
        }
        assert_eq!(rt.state.draft.text, ":campfire: :gold_star: 🎉", "the closing colon turns it into the emoji");

        // Typed out in full, the server's own becomes an image too, and Backspace takes it whole.
        for c in [" ", ":", "C", "a", "m", "p", "f", "i", "r", "e", ":"] {
            press(&mut rt, Key::Text(c.into()));
        }
        assert_eq!(rt.state.draft.text, ":campfire: :gold_star: 🎉 :campfire:");
        assert_eq!(rt.state.draft.pills().count(), 3);
        press(&mut rt, Key::Backspace);
        assert_eq!(rt.state.draft.text, ":campfire: :gold_star: 🎉 ");
        // One straight after another converts too.
        for c in ":campfire::campfire:".split_inclusive(|_| true) {
            press(&mut rt, Key::Text(c.into()));
        }
        assert_eq!(rt.state.draft.pills().count(), 4);
        press(&mut rt, Key::Backspace);
        assert_eq!(rt.state.draft.text, ":campfire: :gold_star: 🎉 :campfire:");
        press(&mut rt, Key::Backspace);
        // Inside code it stays as typed, as sending leaves it.
        for c in "`x :tada:` ".split_inclusive(|_| true) {
            press(&mut rt, Key::Text(c.into()));
        }
        assert_eq!(rt.state.draft.text, ":campfire: :gold_star: 🎉 `x :tada:` ");
        // Unknown names stay as typed.
        for c in [":", "n", "o", "p", "e", ":"] {
            press(&mut rt, Key::Text(c.into()));
        }
        assert_eq!(rt.state.draft.text, ":campfire: :gold_star: 🎉 `x :tada:` :nope:");
        let custom = crate::ui::custom_emoji::current(&rt.state);
        let sent = crate::ui::emoji::replace_shortcodes(rt.state.draft.text.trim(), |name| {
            crate::ui::custom_emoji::find(custom, name).is_some()
        });
        assert_eq!(sent, ":campfire: :gold_star: 🎉 `x :tada:` :nope:");
    }
}
