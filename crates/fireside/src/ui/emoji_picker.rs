//! The composer's emoji extras: the picker (search box and a grid by category) and the
//! `:shortcode` autocomplete popup, plus the chat view state they and spoilers need.

use std::collections::HashSet;

use rune::{Align, El, Key, KeyEvent, ScrollSpec, Side, TextEdit, TextStyle, Tx, col, el, row, text};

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
    /// The tab open: the server's own emoji first if it has any, then [`GROUPS`].
    pub group: usize,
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
    if s.chat.dismissed.as_deref() == Some(key.as_str()) {
        return None;
    }
    let found = emoji::suggest(query, custom_emoji::current(s), SUGGESTIONS);
    (!found.is_empty()).then(|| Suggestions { colon, key, query: query.to_owned(), found })
}

fn highlighted(s: &State, key: &str, len: usize) -> usize {
    if s.chat.suggest.0 == key { s.chat.suggest.1.min(len.saturating_sub(1)) } else { 0 }
}

impl State {
    pub fn toggle_emoji_picker(&mut self, tx: &mut Tx) {
        if self.chat.picker.is_some() {
            self.close_emoji_picker(tx);
        } else {
            self.chat.picker = Some(Picker { search: TextEdit::new(""), group: 0 });
            tx.focus_when_shown(SEARCH, false);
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
    }

    /// Typing the `:` that closes a known shortcode turns it into its emoji there and then, the
    /// way Discord does. `false` when the text before the caret isn't one.
    fn finish_shortcode(&mut self) -> bool {
        let caret = self.draft.focus;
        if self.draft.anchor != caret {
            return false;
        }
        let Some((colon, query)) = emoji::closing_shortcode(&self.draft.text, caret) else { return false };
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
    Some(list.anchored(COMPOSER_BOX, Side::Top, Align::Start, 8.0))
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
    let open = s.chat.picker.is_some();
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

/// The open picker, and a transparent layer behind it that closes it on an outside press.
pub fn picker(s: &State, p: &Palette) -> Vec<El> {
    let Some(picker) = &s.chat.picker else { return Vec::new() };
    let query = picker.search.text.trim();
    let custom = custom_emoji::current(s);
    // The server's own emoji get the first tab, when it has some.
    let own = usize::from(!custom.is_empty());
    let group = picker.group.min(GROUPS.len() - 1 + own);

    let search = widgets::input(&picker.search, SEARCH, "Search emoji", "Find the perfect emoji", p)
        .single_line()
        .on_edit(|s: &mut State| &mut s.chat.picker.as_mut().expect("picker open").search)
        .on_submit(|s: &mut State, tx: &mut Tx| {
            let query = s.chat.picker.as_ref().map(|p| p.search.text.clone()).unwrap_or_default();
            if let Some(first) = emoji::search(&query, custom_emoji::current(s), 1).first() {
                s.insert_emoji(first, tx);
            }
        });

    let mut tabs = row().w_full().gap(2.0).px(8.0);
    let server_tab = custom.first().map(|e| ("This server's emoji", custom_emoji::picture(s, e, 20.0, p)));
    let unicode_tabs = GROUPS.iter().map(|(_, label, icon)| (*label, text(*icon).font(TextStyle::new(18.0, 400.0))));
    for (i, (label, icon)) in server_tab.into_iter().chain(unicode_tabs).enumerate() {
        let selected = query.is_empty() && group == i;
        tabs = tabs.child(
            el().key(format!("emoji-picker/group-{i}"))
                .role("tab")
                .label(label)
                .help(label)
                .size(36.0, 32.0)
                .center()
                .radius(6.0)
                .fill(if selected { p.selected } else { rune::Color::TRANSPARENT })
                .hover_fill(p.hover)
                .layer_opacity(if selected { 1.0 } else { 0.6 })
                .child(icon)
                .on_press(move |s: &mut State| {
                    if let Some(picker) = &mut s.chat.picker {
                        picker.group = i;
                        picker.search = TextEdit::new("");
                    }
                }),
        );
    }

    let (title, list): (String, Vec<Choice>) = if query.is_empty() && group < own {
        let name = s.current().map_or("this server", |sv| sv.bookmark.name.as_str());
        (name.to_uppercase(), custom.iter().cloned().map(Choice::Custom).collect())
    } else if query.is_empty() {
        let (g, label, _) = GROUPS[group - own];
        (label.to_uppercase(), emoji::in_group(g).map(Choice::Unicode).collect())
    } else {
        let found = emoji::search(query, custom, 270);
        (format!("RESULTS FOR \u{201c}{query}\u{201d}"), found)
    };
    let mut grid = col()
        .w_full()
        .px(8.0)
        .pb(8.0)
        .gap(2.0)
        .child(text(title).font(theme::SECTION).color(p.faint).px(4.0).pt(4.0).pb(6.0).single_line());
    if list.is_empty() {
        grid = grid.child(text("No emoji match that.").font(theme::BODY).color(p.faint).px(4.0).py(12.0));
    }
    for chunk in list.chunks(COLUMNS) {
        let mut line = row().gap(2.0);
        for choice in chunk {
            let picked = choice.text();
            let chosen = choice.clone();
            let (label, help) = match choice {
                Choice::Unicode(e) => {
                    (e.name().to_owned(), e.shortcode().map_or_else(|| e.name().to_owned(), |c| format!(":{c}:")))
                }
                Choice::Custom(_) => (picked.clone(), picked.clone()),
            };
            line = line.child(
                el().key(format!("emoji-picker/{picked}"))
                    .role("button")
                    .label(label)
                    .help(help)
                    .size(38.0, 38.0)
                    .center()
                    .radius(6.0)
                    .hover_fill(p.hover)
                    .child(glyph(s, choice, 24.0, p))
                    .on_press(move |s: &mut State, tx: &mut Tx| s.insert_emoji(&chosen, tx)),
            );
        }
        grid = grid.child(line);
    }

    let panel = col()
        .key("emoji-picker")
        .w(380.0)
        .h(420.0)
        .radius(12.0)
        .fill(p.sidebar)
        .border(1.0, p.separator)
        .clip_rounded(12.0)
        .on_escape(|s: &mut State, tx: &mut Tx| s.close_emoji_picker(tx))
        .child(el().w_full().padding(8.0).child(search))
        .child(tabs)
        .child(el().w_full().h(1.0).mt(6.0).fill(p.separator))
        .child(col().key("emoji-picker/grid").w_full().grow(1.0).shrink().scroll(ScrollSpec::default()).child(grid))
        .anchored(BUTTON, Side::Top, Align::End, 8.0);
    let scrim = el()
        .key("emoji-picker/scrim")
        .size(8000.0, 8000.0)
        .anchored_backdrop(BUTTON)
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
        assert!(rt.find("emoji-picker").is_some());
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
