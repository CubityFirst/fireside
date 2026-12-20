//! A server's own emoji. Messages carry them as `:name:` text; the server's list (in its
//! `ServerInfo`) says which names are emoji and which image each one draws, fetched by hash like
//! avatars. People with the Manage emoji permission add, rename and
//! remove them in server settings.

use std::ops::Range;
use std::sync::Arc;

use fireside_core::Command;
use fireside_proto::emoji::{self as limits, CustomEmoji};
use fireside_proto::{AdminAction, ImageHash};
use rune::{El, InlineImage, SurfaceFit, TextEdit, Tx, col, el, row, text};

use super::settings::card;
use super::widgets::{Kind, button, icon_button, input};
use crate::icons;
use crate::state::State;
use crate::theme::{self, Palette};

/// Settings-page state: the emoji being renamed, if any.
#[derive(Default)]
pub struct EmojiAdmin {
    pub renaming: Option<(String, TextEdit)>,
}

/// The emoji of the server with bookmark id `server`.
pub fn of(s: &State, server: u64) -> &[CustomEmoji] {
    s.servers.iter().find(|x| x.bookmark.id == server).map_or(&[], |x| list(x))
}

/// The emoji of the server on screen.
pub fn current(s: &State) -> &[CustomEmoji] {
    s.current().map_or(&[], list)
}

fn list(server: &crate::state::Server) -> &[CustomEmoji] {
    server.info.as_ref().map_or(&[], |i| i.emoji.as_slice())
}

/// The emoji called `name` (lowercase).
pub fn find<'a>(list: &'a [CustomEmoji], name: &str) -> Option<&'a CustomEmoji> {
    list.iter().find(|e| e.name == name)
}

/// Every `:name:` in `text` that's one of `list`, with its byte range.
pub fn ranges<'a>(text: &str, list: &'a [CustomEmoji]) -> Vec<(Range<usize>, &'a CustomEmoji)> {
    let mut found = Vec::new();
    if list.is_empty() {
        return found;
    }
    let mut at = 0;
    while let Some(i) = text[at..].find(':') {
        let start = at + i;
        match super::emoji::custom_at(&text[start..], |name| find(list, name).is_some()) {
            Some((len, name)) => {
                found.extend(find(list, &name).map(|e| (start..start + len, e)));
                at = start + len;
            }
            None => at = start + 1,
        }
    }
    found
}

/// `e`'s image to stand on the text baseline, `height` points tall, or `None` until it has loaded.
pub fn inline(s: &State, e: &CustomEmoji, height: f32) -> Option<InlineImage> {
    let image = s.images.get(&e.image)?;
    let aspect = image.size().map_or(1.0, |[w, h]| (w as f32 / h.max(1) as f32).clamp(0.25, 4.0));
    let name = format!(":{}:", e.name);
    Some(InlineImage::new(image.pixels().clone(), height * aspect, height * 0.8, height * 0.2).label(&name).help(name))
}

/// How the composer draws its emoji pills: each one's image at text size, by name (`None`, so
/// a plain `:name:` chip, for one that's gone or still loading).
pub fn pill_images(s: &State) -> impl Fn(&str) -> Option<InlineImage> + 'static {
    let list = current(s);
    let images: Vec<(String, InlineImage)> =
        s.draft.pills().filter_map(|(_, name)| Some((name.to_owned(), inline(s, find(list, name)?, 19.0)?))).collect();
    move |name| images.iter().find(|(n, _)| n == name).map(|(_, image)| image.clone())
}

/// `e`'s image in a `size` square (for the picker and settings), or its name until it loads.
pub fn picture(s: &State, e: &CustomEmoji, size: f32, p: &Palette) -> El {
    match s.images.get(&e.image) {
        Some(image) => el().size(size, size).pixels_fit(image.pixels(), SurfaceFit::Fit),
        None => text(format!(":{}:", e.name)).font(theme::LABEL).color(p.faint).single_line(),
    }
}

/// A name for an uploaded file: its stem with anything else turned into `_`, made unique among
/// `taken`.
fn name_from_file(stem: &str, taken: &[CustomEmoji]) -> String {
    let mut base: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect::<String>()
        .trim_matches('_')
        .chars()
        .take(limits::MAX_NAME_CHARS - 3)
        .collect();
    if base.len() < limits::MIN_NAME_CHARS {
        base = "emoji".into();
    }
    let mut name = base.clone();
    let mut n = 2;
    while find(taken, &name).is_some() {
        name = format!("{base}_{n}");
        n += 1;
    }
    name
}

impl State {
    pub fn pick_custom_emoji(&mut self, tx: &mut Tx) {
        let mut options = rune::FileDialogOptions::new().filter("Images", &["png", "jpg", "jpeg", "webp", "gif"]);
        options.title = "Choose an emoji image".into();
        tx.open_file(options, |s: &mut State, result, _| {
            let stem = match &result {
                Ok(Some(path)) => path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                _ => String::new(),
            };
            let Some(bytes) = s.read_picked_image(result) else { return };
            if bytes.len() > limits::MAX_EMOJI_BYTES {
                s.error = Some("Emoji images can be at most 256 KB.".into());
                return;
            }
            let Ok(hash) = fireside_proto::image::validate(&bytes) else {
                s.error = Some("Emoji must be PNG, JPEG, WebP or GIF images.".into());
                return;
            };
            let name = name_from_file(&stem, current(s));
            s.add_custom_emoji(name, hash, bytes);
        });
    }

    fn add_custom_emoji(&mut self, name: String, hash: ImageHash, bytes: Vec<u8>) {
        if let Some(cache) = &self.image_cache {
            self.images.insert(hash, cache.load(Arc::<[u8]>::from(bytes.as_slice())));
        }
        // Cached so the client can answer the server's request for the bytes.
        self.command(Command::StoreImage(bytes));
        self.admin(AdminAction::AddEmoji { name, image: hash });
    }

    pub fn start_emoji_rename(&mut self, name: &str, tx: &mut Tx) {
        let mut edit = TextEdit::new(name);
        edit.set_selection(0, name.len());
        self.emoji_admin.renaming = Some((name.to_owned(), edit));
        tx.focus_when_shown(RENAME, false);
    }

    /// Saves the rename being typed.
    pub fn finish_emoji_rename(&mut self) {
        let Some((old, edit)) = self.emoji_admin.renaming.take() else { return };
        let Some(new) = limits::clean_name(&edit.text) else {
            self.error = Some("Emoji names are 2 to 32 letters, digits or underscores.".into());
            self.emoji_admin.renaming = Some((old, edit));
            return;
        };
        if new == old {
            return;
        }
        if find(current(self), &new).is_some() {
            self.error = Some(format!("There's already an emoji called :{new}:."));
            self.emoji_admin.renaming = Some((old, edit));
            return;
        }
        self.admin(AdminAction::RenameEmoji { from: old, to: new });
    }
}

const RENAME: &str = "server/emoji-rename";

/// Server settings → Emoji (needs Manage emoji).
pub fn settings(s: &State, p: &Palette) -> El {
    let list = current(s);
    let full = list.len() >= limits::MAX_EMOJI;
    let header = row()
        .w_full()
        .gap(16.0)
        .center_y()
        .child(
            col().grow(1.0).shrink().gap(6.0).child(text("Upload emoji").font(theme::TITLE).color(p.text)).child(
                text(format!(
                    "Everyone here can use them as :name: in messages. PNG, JPEG, WebP or GIF, up to 256 KB; \
                         128 by 128 pixels looks best. {} of {} used.",
                    list.len(),
                    limits::MAX_EMOJI
                ))
                .font(theme::LABEL)
                .color(p.faint)
                .wrap(),
            ),
        )
        .child(
            button("server/emoji-upload", "Upload emoji", Kind::Primary, p)
                .disabled(full)
                .on_press(|s: &mut State, tx: &mut Tx| s.pick_custom_emoji(tx)),
        );

    let mut rows = col().w_full().gap(2.0);
    if list.is_empty() {
        rows = rows.child(text("No emoji yet.").font(theme::BODY).color(p.faint).py(8.0));
    }
    for e in list {
        let name = e.name.clone();
        let renaming = s.emoji_admin.renaming.as_ref().filter(|(old, _)| *old == e.name);
        let label = match renaming {
            Some((_, edit)) => input(edit, RENAME, "Emoji name", "name", p)
                .single_line()
                .w(240.0)
                .on_edit(|s: &mut State| &mut s.emoji_admin.renaming.as_mut().expect("renaming").1)
                .on_submit(|s: &mut State, _: &mut Tx| s.finish_emoji_rename())
                .on_escape(|s: &mut State, _: &mut Tx| s.emoji_admin.renaming = None),
            None => text(format!(":{}:", e.name)).font(theme::BODY).color(p.text).single_line(),
        };
        let (edit_name, delete_name) = (name.clone(), name.clone());
        rows = rows.child(
            row()
                .key(format!("server/emoji-{name}"))
                .w_full()
                .h(48.0)
                .px(8.0)
                .gap(14.0)
                .center_y()
                .radius(8.0)
                .hover_fill(p.hover)
                .child(el().size(32.0, 32.0).center().child(picture(s, e, 32.0, p)))
                .child(el().grow(1.0).shrink().child(label))
                .child(
                    icon_button(&format!("server/emoji-{name}/rename"), &icons::EDIT, "Rename", p.muted, p).on_press(
                        move |s: &mut State, tx: &mut Tx| {
                            if s.emoji_admin.renaming.as_ref().is_some_and(|(old, _)| *old == edit_name) {
                                s.finish_emoji_rename();
                            } else {
                                s.start_emoji_rename(&edit_name, tx);
                            }
                        },
                    ),
                )
                .child(
                    icon_button(&format!("server/emoji-{name}/delete"), &icons::TRASH, "Delete", p.danger, p)
                        .on_press(move |s: &mut State| s.admin(AdminAction::DeleteEmoji { name: delete_name.clone() })),
                ),
        );
    }
    card(p).child(header).child(el().w_full().h(1.0).fill(p.separator)).child(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emoji(name: &str) -> CustomEmoji {
        CustomEmoji { name: name.into(), image: [0; 32] }
    }

    #[test]
    fn finds_names_in_text() {
        let list = vec![emoji("parrot"), emoji("fire")];
        let text = "a :parrot::Fire: :nope: :parrot";
        let found: Vec<_> = ranges(text, &list).into_iter().map(|(r, e)| (&text[r], e.name.as_str())).collect();
        assert_eq!(found, [(":parrot:", "parrot"), (":Fire:", "fire")]);
        assert!(ranges("é:parrot:é", &list).len() == 1, "next to multi-byte characters");
        assert!(ranges(":parrot:", &[]).is_empty());
    }

    #[test]
    fn names_uploads_after_the_file() {
        let taken = vec![emoji("party_parrot"), emoji("party_parrot_2")];
        assert_eq!(name_from_file("Party Parrot", &taken), "party_parrot_3");
        assert_eq!(name_from_file("blob-wave", &taken), "blob_wave");
        assert_eq!(name_from_file("日本", &taken), "emoji");
        assert!(limits::clean_name(&name_from_file(&"x".repeat(80), &taken)).is_some());
    }
}
