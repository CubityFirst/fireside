//! The composer's emoji extras: the picker (search box and a grid by category) and the
//! `:shortcode` autocomplete popup, plus the chat view state they and spoilers need.

use std::collections::HashSet;

use rune::{Align, El, Key, KeyEvent, ScrollSpec, Side, TextEdit, TextStyle, Tx, col, el, row, text};

use super::emoji::{self, GROUPS};
use super::widgets;
use crate::state::State;
use crate::theme::{self, Palette};

/// Key of the composer field, which the autocomplete popup sits above.
pub const COMPOSER: &str = "chat/composer";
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
    /// Index into [`GROUPS`].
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
    found: Vec<(&'static emojis::Emoji, &'static str)>,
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
    let found = emoji::suggest(query, SUGGESTIONS);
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

    /// Puts `emoji` at the composer's caret (over any selection).
    pub fn insert_emoji(&mut self, emoji: &str, tx: &mut Tx) {
        self.draft.insert(emoji);
        self.close_emoji_picker(tx);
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
            Key::Tab | Key::Enter if !m.shift => self.accept_suggestion(colon, found[current].0.as_str()),
            Key::Escape => self.chat.dismissed = Some(key),
            _ => return false,
        }
        true
    }

    /// Replaces the `:query` before the caret with `emoji` and a space.
    fn accept_suggestion(&mut self, colon: usize, emoji: &str) {
        let caret = self.draft.focus;
        self.draft.set_selection(colon, caret);
        self.draft.insert(&format!("{emoji} "));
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
        .child(
            text(format!("EMOJI MATCHING :{query}"))
                .font(theme::SECTION)
                .color(p.faint)
                .px(8.0)
                .pt(4.0)
                .pb(4.0)
                .single_line(),
        );
    for (i, (e, code)) in found.into_iter().enumerate() {
        let glyph = e.as_str();
        list = list.child(
            row()
                .key(format!("emoji-suggest/{code}"))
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
                .child(text(glyph.to_owned()).font(TextStyle::new(20.0, 400.0)))
                .child(text(format!(":{code}:")).font(theme::BODY).color(p.text).single_line().grow(1.0).shrink())
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.accept_suggestion(colon, glyph);
                    tx.focus(COMPOSER, false);
                }),
        );
    }
    Some(list.anchored(COMPOSER, Side::Top, Align::Start, 8.0))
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

    let search = widgets::input(&picker.search, SEARCH, "Search emoji", "Find the perfect emoji", p)
        .single_line()
        .on_edit(|s: &mut State| &mut s.chat.picker.as_mut().expect("picker open").search)
        .on_submit(|s: &mut State, tx: &mut Tx| {
            let query = s.chat.picker.as_ref().map(|p| p.search.text.clone()).unwrap_or_default();
            if let Some(first) = emoji::search(&query, 1).first() {
                s.insert_emoji(first.as_str(), tx);
            }
        });

    let mut tabs = row().w_full().gap(2.0).px(8.0);
    for (i, (_, label, icon)) in GROUPS.iter().enumerate() {
        let selected = query.is_empty() && picker.group == i;
        tabs = tabs.child(
            el().key(format!("emoji-picker/group-{i}"))
                .role("tab")
                .label(*label)
                .help(*label)
                .size(36.0, 32.0)
                .center()
                .radius(6.0)
                .fill(if selected { p.selected } else { rune::Color::TRANSPARENT })
                .hover_fill(p.hover)
                .layer_opacity(if selected { 1.0 } else { 0.6 })
                .child(text(*icon).font(TextStyle::new(18.0, 400.0)))
                .on_press(move |s: &mut State| {
                    if let Some(picker) = &mut s.chat.picker {
                        picker.group = i;
                        picker.search = TextEdit::new("");
                    }
                }),
        );
    }

    let (title, list): (String, Vec<&'static emojis::Emoji>) = if query.is_empty() {
        let (group, label, _) = GROUPS[picker.group.min(GROUPS.len() - 1)];
        (label.to_uppercase(), emoji::in_group(group).collect())
    } else {
        let found = emoji::search(query, 270);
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
        for e in chunk {
            let glyph = e.as_str();
            line = line.child(
                el().key(format!("emoji-picker/{glyph}"))
                    .role("button")
                    .label(e.name())
                    .help(e.shortcode().map_or_else(|| e.name().to_owned(), |c| format!(":{c}:")))
                    .size(38.0, 38.0)
                    .center()
                    .radius(6.0)
                    .hover_fill(p.hover)
                    .child(text(glyph).font(TextStyle::new(24.0, 400.0)))
                    .on_press(move |s: &mut State, tx: &mut Tx| s.insert_emoji(glyph, tx)),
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
}
