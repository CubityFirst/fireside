//! Files in the chat: the tray over the message box with the ones waiting to be sent, messages
//! on their way out, and the pictures and files on messages. State is in `attach.rs`.

use fireside_core::files::FileKey;
use fireside_proto::attachment::size_label;
use rune::{Color, El, SurfaceFit, Tx, col, el, icon, row, spacer, text};

use super::embeds::{MAX_W, fit};
use super::voice_messages;
use super::widgets::{Kind, button, compose_button, dimmed, icon_button};
use crate::attach::{AUTO_LOAD_BYTES, Draft, Item, Outgoing, Shown, Spot, Stage, Viewer};
use crate::icons;
use crate::state::State;
use crate::theme::{self, Palette};

const TILE_W: f32 = 148.0;
const TILE_PICTURE_H: f32 = 96.0;
const RADIUS: f32 = 8.0;
/// Room around an opened picture, for its name and buttons.
const VIEWER_MARGIN: f32 = 72.0;

/// The paperclip in a message box, for servers that take files. `None` where none does.
pub fn attach_button(s: &State, spot: &Spot, enabled: bool, p: &Palette) -> Option<El> {
    let limit = s.attach_limit(spot);
    let known = match spot {
        Spot::Channel(server, _) => s.servers.iter().any(|sv| sv.bookmark.id == *server && sv.takes_files().is_some()),
        Spot::Dm(_) => limit.is_ok(),
    };
    if !known {
        return None;
    }
    let on = enabled && limit.is_ok();
    let help = match limit {
        Ok(max) => format!("Attach files (up to {} each)", size_label(max)),
        Err(why) => why.to_owned(),
    };
    let clip = icon(&icons::ATTACH, 21.0).color(p.muted);
    let b = compose_button("attach/button", "Attach files", 34.0, false, on, clip, p).help(help);
    Some(if on { b.on_press(|s: &mut State, tx: &mut Tx| s.pick_attachments(tx)) } else { b })
}

/// What's over the message box: messages on their way out, why a file wasn't attached, and the
/// files waiting to be sent.
pub fn tray(s: &State, spot: &Spot, p: &Palette) -> Option<El> {
    let outgoing: Vec<&Outgoing> = s.attach.outgoing.iter().filter(|o| o.spot == *spot).collect();
    let (drafts, reading, problem) = (s.attach.drafts(spot), s.attach.reading(spot), s.attach.problem(spot));
    let voice = voice_messages::bar(s, spot, p);
    if outgoing.is_empty() && drafts.is_empty() && reading == 0 && problem.is_none() && voice.is_none() {
        return None;
    }
    let mut tray = col().key("attach/tray").w_full().px(16.0).pb(8.0).gap(6.0);
    for o in outgoing {
        tray = tray.child(outgoing_row(o, p));
    }
    tray = tray.children(voice);
    if let Some(problem) = problem {
        let close = spot.clone();
        tray = tray.child(
            row()
                .key("attach/problem")
                .w_full()
                .gap(8.0)
                .pl(12.0)
                .pr(4.0)
                .py(4.0)
                .center_y()
                .radius(RADIUS)
                .fill(p.surface)
                .child(icon(&icons::INFO, 16.0).color(p.warn))
                .child(text(problem.to_owned()).font(theme::LABEL).color(p.text).grow(1.0).shrink().wrap().py(4.0))
                .child(
                    icon_button("attach/problem/close", &icons::CLOSE, "Dismiss", p.muted, p)
                        .size(26.0, 26.0)
                        .on_press(move |s: &mut State| s.dismiss_attach_problem(&close)),
                ),
        );
    }
    if !drafts.is_empty() || reading > 0 {
        let mut tiles = row().key("attach/drafts").w_full().flex_wrap().gap(8.0);
        for d in drafts {
            tiles = tiles.child(tile(spot, d, p));
        }
        if reading > 0 {
            let words =
                if reading == 1 { "Reading a file…".to_owned() } else { format!("Reading {reading} files…") };
            tiles = tiles.child(
                el().key("attach/reading")
                    .h(44.0)
                    .px(12.0)
                    .center()
                    .child(text(words).font(theme::LABEL).color(p.faint).single_line()),
            );
        }
        tray = tray.child(tiles);
    }
    Some(tray)
}

/// One file waiting to be sent: its picture or an icon, name and size, and an X.
fn tile(spot: &Spot, d: &Draft, p: &Palette) -> El {
    let id = d.file.id;
    let key = format!("attach/draft-{}", id.to_hex());
    let face = el().w_full().h(TILE_PICTURE_H).center().fill(p.raised).clip_rounded(6.0).radius(6.0);
    let face = match d.preview.as_ref().filter(|i| i.error().is_none()) {
        Some(image) => face.pixels_fit(image.pixels(), SurfaceFit::Fit),
        None => face.child(icon(&icons::FILE, 34.0).color(p.muted)),
    };
    let spot = spot.clone();
    let remove = icon_button(&format!("{key}/remove"), &icons::CLOSE, "Remove", p.text, p)
        .label(format!("Remove {}", d.file.name))
        .size(24.0, 24.0)
        .radius(12.0)
        .fill(p.chrome)
        .hover_fill(p.raised)
        .on_press(move |s: &mut State| s.remove_draft(&spot, id));
    col()
        .key(key)
        .w(TILE_W)
        .padding(6.0)
        .gap(4.0)
        .radius(RADIUS)
        .fill(p.surface)
        .border(1.0, p.separator)
        .help(d.file.name.clone())
        .child(face)
        .child(name_line(&d.file.name, theme::LABEL, p))
        .child(text(size_label(d.file.bytes.len() as u64)).font(theme::LABEL).color(p.faint).single_line())
        .child(remove.pin(None, Some(10.0), Some(10.0), None))
}

/// A file's name on one line. A long one loses its middle and never its ending, which says what
/// kind of file it is.
fn name_line(name: &str, font: rune::TextStyle, p: &Palette) -> El {
    let (stem, ending) = split_ending(name);
    let part = |words: &str| text(words.to_owned()).font(font).color(p.text);
    let line = row().w_full().child(part(stem).shrink().truncate_fade());
    if ending.is_empty() { line } else { line.child(part(ending).single_line()) }
}

/// A name's ending with its dot, if it's short enough to always show.
fn split_ending(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 && name[at..].chars().count() <= 12 => name.split_at(at),
        _ => (name, ""),
    }
}

fn progress(done: u64, total: u64, p: &Palette) -> El {
    let part = if total == 0 { 1.0 } else { (done as f32 / total as f32).clamp(0.0, 1.0) };
    row()
        .w_full()
        .h(4.0)
        .radius(2.0)
        .fill(p.raised)
        .child(el().grow(part).h(4.0).radius(2.0).fill(p.accent))
        .child(el().grow(1.0 - part).h(4.0))
}

/// A message with files that isn't posted yet: how far along it is, or what went wrong.
fn outgoing_row(o: &Outgoing, p: &Palette) -> El {
    let (job, key) = (o.job, format!("attach/job-{}", o.job));
    let names = o.files.iter().map(|d| d.file.name.as_str()).collect::<Vec<_>>().join(", ");
    let mut lines = col()
        .grow(1.0)
        .shrink()
        .gap(4.0)
        .child(text(names.clone()).font(theme::LABEL).color(p.text).w_full().truncate_fade());
    let mut r = row()
        .key(key.clone())
        .role("group")
        .w_full()
        .gap(10.0)
        .pl(12.0)
        .pr(6.0)
        .py(8.0)
        .center_y()
        .radius(RADIUS)
        .fill(p.surface)
        .help(names)
        .child(icon(&icons::ATTACH, 18.0).color(if matches!(o.stage, Stage::Failed(_)) { p.danger } else { p.muted }));
    let status = |words: String, color: Color| text(words).font(theme::LABEL).color(color);
    match &o.stage {
        Stage::Sending { sent, total } => {
            let words = if matches!(o.spot, Spot::Dm(_)) { "Encrypting and sending" } else { "Sending" };
            let amount = if *sent == 0 {
                format!("{words}…")
            } else {
                format!("{words}: {} of {}", size_label(*sent), size_label(*total))
            };
            lines = lines.child(progress(*sent, *total, p)).child(status(amount, p.faint).single_line());
            r = r.child(lines).child(
                button(&format!("{key}/cancel"), "Cancel", Kind::Ghost, p)
                    .help("Stop, and put the message back in the box")
                    .on_press(move |s: &mut State| s.take_back_job(job)),
            );
        }
        Stage::Stopping => r = r.child(lines.child(status("Stopping…".into(), p.faint).single_line())),
        Stage::Posting => r = r.child(lines.child(status("Posting…".into(), p.faint).single_line())),
        Stage::Failed(why) => {
            r = r
                .child(lines.child(status(format!("Not sent: {why}"), p.warn).w_full().wrap()))
                .child(
                    button(&format!("{key}/retry"), "Try again", Kind::Secondary, p)
                        .on_press(move |s: &mut State| s.retry_job(job)),
                )
                .child(
                    icon_button(&format!("{key}/discard"), &icons::CLOSE, "Discard this message", p.muted, p)
                        .on_press(move |s: &mut State| s.discard_job(job)),
                );
        }
    }
    r
}

/// Makes the chat take dropped files.
pub fn drop_target(chat: El) -> El {
    chat.on_drop_file_handles(|s: &mut State, files, _| s.drop_attachments(files))
        .on_drop_hover(|s: &mut State, over, _| s.attach.drop_over = over)
}

/// Over the chat while files are dragged onto it.
pub fn drop_hint(s: &State, spot: &Spot, name: &str, p: &Palette) -> Option<El> {
    if !s.attach.drop_over {
        return None;
    }
    let (title, hint) = match s.attach_limit(spot) {
        Ok(max) => (
            format!("Attach to {name}"),
            format!("Up to {} each. Nothing is sent until you press Enter.", size_label(max)),
        ),
        Err(why) => ("Can't attach files here".to_owned(), why.to_owned()),
    };
    let card = col()
        .padding(24.0)
        .gap(6.0)
        .items_center()
        .radius(12.0)
        .fill(p.surface)
        .border(2.0, p.accent)
        .child(icon(&icons::ATTACH, 32.0).color(p.accent))
        .child(text(title).font(theme::HEADING).color(p.text).single_line())
        .child(text(hint).font(theme::LABEL).color(p.muted).single_line());
    Some(dimmed("attach/drop", 0.45, card))
}

/// The files on a message, or `None` if it has none. `key` is the message's row.
pub fn under_message(s: &State, key: &str, items: Vec<Item>, p: &Palette) -> Option<El> {
    if items.is_empty() {
        return None;
    }
    let mut list = col().w_full().gap(6.0).pt(4.0);
    for (i, item) in items.into_iter().enumerate() {
        list = list.child(row().w_full().child(on_message(s, format!("{key}/file-{i}"), item, p)));
    }
    Some(list)
}

fn on_message(s: &State, key: String, item: Item, p: &Palette) -> El {
    if let Some(ms) = crate::voice_messages::is_voice_message(&item) {
        return voice_messages::card(s, key, item, ms, p);
    }
    if !item.is_picture() {
        return card(s, key, item, None, p);
    }
    let shown = s.attach.draw_picture(&item.source.key());
    let el = match shown {
        Some(Shown::Ready(image)) => match (image.error(), image.intrinsic_size()) {
            // Its headers were fine, but the rest isn't.
            (Some(_), _) if s.attach.by_preview(&item.source.key()) => {
                let file = item.source.key();
                col()
                    .key(format!("{key}/instead"))
                    .child(card(s, key.clone(), item.clone(), Some("Loading…".into()), p))
                    .on_visible(move |s: &mut State, _, _: &mut Tx| s.preview_failed(&file, "its preview is damaged"))
            }
            (Some(e), _) => card(s, key.clone(), item.clone(), Some(format!("Can't show it: {e}")), p),
            (None, Some([w, h])) => picture(&key, &item, image, w.round() as u32, h.round() as u32, p),
            (None, None) => card(s, key.clone(), item.clone(), Some("Loading…".into()), p),
        },
        Some(Shown::Loading) => card(s, key.clone(), item.clone(), Some("Loading…".into()), p),
        Some(Shown::Failed(why)) => card(s, key.clone(), item.clone(), Some(format!("Couldn't load it: {why}")), p),
        None => card(s, key.clone(), item.clone(), None, p),
    };
    // The same element whatever it shows, so it hears of coming on screen just once.
    let Item { source, preview, .. } = item;
    col()
        .key(format!("{key}/seen"))
        .max_w(MAX_W)
        .shrink()
        .child(el)
        .on_visible(move |s: &mut State, on_screen, _: &mut Tx| s.picture_seen(&source, preview.as_ref(), on_screen))
}

fn picture(key: &str, item: &Item, image: &rune::Image, w: u32, h: u32, p: &Palette) -> El {
    let (dw, dh) = fit(w, h);
    let open = item.clone();
    let menu = item.clone();
    el().key(key.to_owned())
        .role("button")
        .label(format!("Open {}", item.name))
        .help(format!("{} \u{b7} {}", item.name, size_label(item.source.size())))
        .size(dw, dh)
        .radius(RADIUS)
        .fill(p.surface)
        .pixels_fit(image.pixels(), SurfaceFit::Fill)
        .clip_rounded(RADIUS)
        .on_press(move |s: &mut State| s.open_picture(&open))
        .child(
            el().pin(None, Some(6.0), Some(6.0), None).child(
                icon_button(&format!("{key}/save"), &icons::DOWNLOAD, "Save", p.text, p)
                    .label(format!("Save {}", menu.name))
                    .size(28.0, 28.0)
                    .fill(Color::BLACK.alpha(0.55))
                    .hover_fill(Color::BLACK.alpha(0.8))
                    .on_press(move |s: &mut State, tx: &mut Tx| s.save_attachment(&menu, tx)),
            ),
        )
}

/// A file's name and size, with a button to save it. `note` says how loading a picture went.
fn card(s: &State, key: String, item: Item, note: Option<String>, p: &Palette) -> El {
    let (file, size) = (item.source.key(), item.source.size());
    let mut detail = size_label(size);
    let saving = s.attach.saving(&file);
    if let Some(received) = saving {
        detail = format!("Downloading: {} of {detail}", size_label(received));
    } else if s.attach.is_saved(&file) {
        detail.push_str(" \u{b7} Saved");
    } else if let Some(note) = &note {
        detail = format!("{detail} \u{b7} {note}");
    }
    let mut lines = col().grow(1.0).shrink().gap(3.0).child(name_line(&item.name, theme::BODY, p));
    lines = lines.child(text(detail).font(theme::LABEL).color(p.faint).w_full().wrap());
    if let Some(received) = saving {
        lines = lines.child(progress(received, size, p));
    }
    let mut r = row()
        .key(key.clone())
        .w(MAX_W)
        .shrink()
        .min_h(56.0)
        .pl(12.0)
        .pr(8.0)
        .py(8.0)
        .gap(10.0)
        .center_y()
        .radius(RADIUS)
        .fill(p.surface)
        .border(1.0, p.separator)
        .help(note.filter(|_| saving.is_none()).unwrap_or_else(|| item.name.clone()))
        .child(icon(if item.is_picture() { &icons::IMAGE } else { &icons::FILE }, 26.0).color(p.muted))
        .child(lines);
    let waits = matches!(s.attach.picture(&file), Some(Shown::Failed(_)))
        || (size > AUTO_LOAD_BYTES && item.preview.is_none() && s.attach.picture(&file).is_none());
    if item.is_picture() && waits {
        let (source, preview) = (item.source.clone(), item.preview.clone());
        r = r.child(
            button(&format!("{key}/show"), "Show", Kind::Secondary, p)
                .label(format!("Show {}", item.name))
                .on_press(move |s: &mut State| s.load_picture(&source, preview.as_ref(), true)),
        );
    }
    r.child(save_or_cancel(&key, item, file, saving.is_some(), p))
}

pub(super) fn save_or_cancel(key: &str, item: Item, file: FileKey, saving: bool, p: &Palette) -> El {
    if saving {
        return icon_button(&format!("{key}/stop"), &icons::CLOSE, "Stop downloading", p.muted, p)
            .on_press(move |s: &mut State| s.cancel_save(&file));
    }
    icon_button(&format!("{key}/save"), &icons::DOWNLOAD, "Save", p.muted, p)
        .label(format!("Save {}", item.name))
        .on_press(move |s: &mut State, tx: &mut Tx| s.save_attachment(&item, tx))
}

/// The small picture from the chat as large as the whole one will likely be, until that's here.
fn loading(v: &Viewer, (max_w, max_h): (f32, f32), p: &Palette) -> Option<El> {
    let image = v.meanwhile.as_ref().filter(|i| i.error().is_none())?;
    let [w, h] = image.intrinsic_size()?.map(|side| side.max(1.0));
    let scale = (max_w / w).min(max_h / h);
    let (w, h) = ((w * scale).max(1.0).round(), (h * scale).max(1.0).round());
    let picture = el().size(w, h).pixels_fit(image.pixels(), SurfaceFit::Fill);
    let bar = el().w(w).child(progress(v.received, v.source.size(), p)).pin(Some(0.0), None, Some(0.0), Some(0.0));
    Some(picture.key("viewer/loading").label("Loading the whole picture").child(bar))
}

/// A picture opened from the chat, over everything else.
pub fn viewer(s: &State, (window_w, window_h): (f32, f32), p: &Palette) -> Option<El> {
    let v = s.attach.viewer.as_ref()?;
    let (max_w, max_h) = ((window_w - 2.0 * VIEWER_MARGIN).max(1.0), (window_h - 2.0 * VIEWER_MARGIN).max(1.0));
    let note = |words: String| {
        el().w(320.0)
            .h(120.0)
            .center()
            .child(text(words).font(theme::BODY).color(p.muted).wrap().align(rune::Align::Center))
    };
    let body = match &v.shown {
        Shown::Loading => loading(v, (max_w, max_h), p).unwrap_or_else(|| note("Loading…".into())),
        Shown::Failed(why) => note(format!("Couldn't load it: {why}")),
        Shown::Ready(image) => match (image.error(), image.intrinsic_size()) {
            (Some(e), _) => note(format!("Can't show it: {e}")),
            (None, None) => loading(v, (max_w, max_h), p).unwrap_or_else(|| note("Loading…".into())),
            (None, Some([w, h])) => {
                let (w, h) = (w.max(1.0), h.max(1.0));
                let scale = (max_w / w).min(max_h / h).min(1.0);
                el().size((w * scale).max(1.0).round(), (h * scale).max(1.0).round())
                    .pixels_fit(image.pixels(), SurfaceFit::Fill)
            }
        },
    };
    let item = Item { source: v.source.clone(), name: v.name.clone(), media_type: String::new(), preview: None };
    let bar = row()
        .w_full()
        .min_w(320.0)
        .gap(8.0)
        .center_y()
        .child(text(v.name.clone()).font(theme::TITLE).color(p.text).shrink().truncate_fade())
        .child(text(size_label(v.source.size())).font(theme::LABEL).color(p.muted).single_line())
        .child(spacer())
        .child(
            icon_button("viewer/save", &icons::DOWNLOAD, "Save", p.text, p)
                .on_press(move |s: &mut State, tx: &mut Tx| s.save_attachment(&item, tx)),
        )
        .child(
            icon_button("viewer/close", &icons::CLOSE, "Close (Esc)", p.text, p)
                .on_press(|s: &mut State| s.close_picture()),
        );
    let card = col()
        .key("viewer")
        .role("dialog")
        .label(format!("Picture: {}", v.name))
        .modal_tx(true, |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.close_picture()
        })
        .max_w(max_w)
        .gap(8.0)
        .items_center()
        .child(bar)
        .child(body);
    Some(dimmed("viewer/scrim", 0.8, card))
}

#[cfg(test)]
mod tests {
    use super::split_ending;

    #[test]
    fn a_names_ending_always_shows() {
        assert_eq!(split_ending("holiday.png.exe"), ("holiday.png", ".exe"));
        assert_eq!(split_ending("r\u{e9}sum\u{e9}.pdf"), ("r\u{e9}sum\u{e9}", ".pdf"));
        assert_eq!(split_ending("Makefile"), ("Makefile", ""));
        assert_eq!(split_ending(".gitignore"), (".gitignore", ""));
        assert_eq!(split_ending("v1.a much longer ending than that"), ("v1.a much longer ending than that", ""));
    }
}
