//! Settings → Profile: bio, links and banner colour, with a live preview of your card.

use fireside_proto::profile::{self, MAX_BIO_CHARS, MAX_LINK_LABEL_CHARS, MAX_LINK_URL_LEN, MAX_LINKS};
use fireside_proto::{ProfileLink, UserProfile};
use rune::{Color, El, auto_grow, col, edit_access, el, icon, row, spacer, text, text_input};

use super::profile_card::{CARD_WIDTH, CardData, card_body};
use super::settings::card;
use super::widgets::{Kind, button, field, icon_button, input};
use crate::icons;
use crate::profile::BANNER_SWATCHES;
use crate::state::State;
use crate::theme::{self, Palette};

pub fn details(s: &State, p: &Palette) -> El {
    let form = &s.profile_form;

    let bio_chars = form.bio.text.trim().chars().count();
    let bio = auto_grow(
        text_input(&form.bio, theme::BODY)
            .key("profile/bio")
            .label("About me")
            .placeholder("A line or two about you", p.faint)
            .color(p.text)
            .w_full()
            .padding(10.0)
            .radius(8.0)
            .fill(p.chrome)
            .max_len(MAX_BIO_CHARS + 50)
            .return_inserts_newline(true)
            .on_edit(|s: &mut State| &mut s.profile_form.bio),
        3,
        8,
    );
    let bio_hint = format!("Plain text, up to {MAX_BIO_CHARS} characters. {bio_chars} / {MAX_BIO_CHARS}");

    let mut links = col().w_full().gap(10.0);
    for i in 0..form.links.len() {
        let (label, url) = &form.links[i];
        let fields = row()
            .w_full()
            .gap(8.0)
            .child(
                input(label, &format!("profile/link-{i}-label"), "Link label", "Label", p)
                    .w(150.0)
                    .max_len(MAX_LINK_LABEL_CHARS)
                    .on_edit(edit_access(move |s: &mut State| s.profile_form.label_mut(i))),
            )
            .child(
                input(url, &format!("profile/link-{i}-url"), "Link address", "https://…", p)
                    .grow(1.0)
                    .shrink()
                    .max_len(MAX_LINK_URL_LEN)
                    .on_edit(edit_access(move |s: &mut State| s.profile_form.url_mut(i))),
            )
            .child(
                icon_button(&format!("profile/link-{i}-remove"), &icons::CLOSE, "Remove link", p.muted, p)
                    .mt(4.0)
                    .on_press(move |s: &mut State| s.remove_profile_link(i)),
            );
        let status = match form.link_status(i) {
            Ok(Some(host)) => text(format!("Opens {host}")).font(theme::LABEL).color(p.faint),
            Ok(None) => text("Blank links are skipped.").font(theme::LABEL).color(p.faint),
            Err(e) => text(sentence(&e.to_string())).font(theme::LABEL).color(p.danger),
        };
        links = links.child(col().w_full().gap(4.0).child(fields).child(status.pl(2.0)));
    }
    links = links.child(
        row().child(
            button("profile/add-link", "Add link", Kind::Secondary, p)
                .disabled(form.links.len() >= MAX_LINKS)
                .on_press(|s: &mut State| s.add_profile_link()),
        ),
    );

    let mut swatches = row().gap(8.0).center_y().child(swatch(None, form.banner.is_none(), p));
    for rgb in BANNER_SWATCHES {
        swatches = swatches.child(swatch(Some(rgb), form.banner == Some(rgb), p));
    }

    let draft = form.draft();
    let changed = form.changed(&s.me.profile);
    let mut actions = row().w_full().gap(8.0).center_y().child(
        button("profile/save-details", "Save profile", Kind::Primary, p)
            .disabled(!changed || draft.is_err())
            .on_press(|s: &mut State| s.save_profile_details()),
    );
    if changed {
        actions = actions.child(
            button("profile/reset-details", "Undo changes", Kind::Ghost, p)
                .on_press(|s: &mut State| s.reset_profile_details()),
        );
    }
    actions = actions.child(spacer());
    if let Err(why) = &draft {
        actions = actions.child(text(why.clone()).font(theme::LABEL).color(p.danger).shrink().wrap());
    }

    let preview_profile = preview(form, &s.me.profile);
    let preview = CardData { profile: &preview_profile, ..CardData::of_me(s) };
    let preview = el()
        .key("profile/preview")
        .w(CARD_WIDTH)
        .radius(12.0)
        .border(1.0, p.separator)
        .clip_rounded(12.0)
        .fill(p.sidebar)
        .child(card_body(s, &preview, false, p));

    col()
        .w_full()
        .gap(22.0)
        .child(
            card(p)
                .child(field("About me", Some(&bio_hint), bio, p))
                .child(field(
                    "Links",
                    Some(&format!(
                        "Up to {MAX_LINKS} web links (http or https). Your card shows where each one goes."
                    )),
                    links,
                    p,
                ))
                .child(field("Banner colour", Some("The strip across the top of your card."), swatches, p))
                .child(
                    text("Your bio, links and banner colour go only to the servers you connect to, like your nickname. Each of those servers keeps a copy.")
                        .font(theme::LABEL)
                        .color(p.faint)
                        .w_full()
                        .wrap(),
                )
                .child(actions),
        )
        .child(
            col()
                .gap(8.0)
                .child(text("PREVIEW").font(theme::SECTION).color(p.muted))
                .child(preview),
        )
}

/// "that isn't a valid web address" as a sentence.
fn sentence(msg: &str) -> String {
    let mut chars = msg.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect::<String>() + ".").unwrap_or_default()
}

/// What the preview shows while you type: whatever parts of the form are valid so far.
fn preview(form: &crate::profile::ProfileForm, saved: &UserProfile) -> UserProfile {
    if let Ok(draft) = form.draft() {
        return draft;
    }
    let bio = profile::clean_bio(&form.bio.text).unwrap_or_else(|_| saved.bio.clone());
    let links = form
        .links
        .iter()
        .filter_map(|(label, url)| profile::clean_link(&label.text, &url.text).ok())
        .collect::<Vec<ProfileLink>>();
    UserProfile { bio, banner: form.banner, links }
}

fn swatch(rgb: Option<[u8; 3]>, selected: bool, p: &Palette) -> El {
    let (key, label) = match rgb {
        Some([r, g, b]) => (format!("profile/banner-{r:02x}{g:02x}{b:02x}"), format!("Banner #{r:02x}{g:02x}{b:02x}")),
        None => ("profile/banner-none".to_owned(), "No banner colour".to_owned()),
    };
    let mut s = el()
        .key(key)
        .role("radio")
        .label(label.clone())
        .help(label)
        .checked(selected)
        .size(28.0, 28.0)
        .radius(14.0)
        .center();
    s = match rgb {
        Some([r, g, b]) => s.fill(Color::srgb_u8(r, g, b)),
        None => s.fill(p.chrome).border(1.5, p.faint).child(icon(&icons::CLOSE, 16.0).color(p.faint)),
    };
    if selected {
        s = s.outline(2.0, 2.0, p.text);
    }
    s.on_press(move |s: &mut State| s.set_profile_banner(rgb))
}
