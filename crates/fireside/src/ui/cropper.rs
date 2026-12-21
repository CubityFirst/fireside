//! "Crop your picture": frames a new profile picture before it's uploaded. A Rust port of
//! the `image-cropper` component from cube-components: drag to move, wheel, pinch, slider or
//! buttons to zoom, rotate in quarter turns, and the keyboard for all of it.
//!
//! Framing is kept apart from the viewport's pixel size: pan is measured in crop radii (1 = one
//! radius) and zoom is a multiplier on the smallest scale that still fills the cutout.
//!
//! Apply renders the cutout's square at up to [`OUTPUT`] pixels and encodes it with
//! [`crate::picture::encode`]. If nothing was moved, the file goes up as picked instead, since
//! pictures are drawn centred and cropped to a circle anyway: that keeps animated GIFs moving,
//! which a crop can't.

use std::f32::consts::FRAC_PI_2;
use std::sync::Arc;

use fast_image_resize::images::{Image as FirImage, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use rune::image::{ImageLimits, probe_raster, raster_rgba_contain};
use rune::{Color, Cursor, Drag, El, Key, KeyEvent, MagnifyEvent, Phase, Pixels, Tx, WheelEvent};
use rune::{col, el, row, spacer, text};

use super::widgets::{Kind, button, icon_button};
use crate::icons;
use crate::state::State;
use crate::theme::{self, Palette};

const MAX_ZOOM: f32 = 4.0;
/// Zoom factor for the zoom buttons.
const ZOOM_STEP: f32 = 1.25;
/// Zoom factor for one +/- key press.
const KEY_ZOOM_STEP: f32 = 1.1;
/// The dialog matches the channel dialog's width and padding; the viewport fills it.
const DIALOG_W: f32 = 460.0;
const DIALOG_PADDING: f32 = 22.0;
/// The viewport, in points.
const VIEW_W: f32 = DIALOG_W - 2.0 * DIALOG_PADDING;
const VIEW_H: f32 = 300.0;
/// Gap between the cutout and the edge of the viewport.
const CROP_INSET: f32 = 16.0;
/// The cutout's radius in points.
const RADIUS: f32 = VIEW_H.min(VIEW_W) / 2.0 - CROP_INSET;
/// Largest side of the saved picture: twice the biggest size a picture is drawn at.
pub const OUTPUT: u32 = 512;
/// Pictures are decoded so their short side is at most this: enough for [`OUTPUT`] pixels at
/// [`MAX_ZOOM`], without holding a 48-megapixel photo in memory.
const DECODE_SHORT_SIDE: u32 = OUTPUT * MAX_ZOOM as u32;
/// Cap on the decoded picture's long side, for panoramas.
const DECODE_LONG_SIDE: u32 = 8192;

const VIEWPORT: &str = "cropper/viewport";

/// A picture being framed.
pub struct Cropper {
    /// The file as picked, sent untouched when the framing is left alone.
    original: Vec<u8>,
    animated: bool,
    /// Decoded (and possibly scaled down), straight alpha.
    w: u32,
    h: u32,
    rgba: Arc<[u8]>,
    pixels: Pixels,
    /// See [`cutout_mask`].
    mask: Pixels,
    pub zoom: f32,
    /// Offset of the picture's centre from the cutout's, in crop radii.
    pub pan: [f32; 2],
    /// Quarter turns clockwise.
    pub turns: i32,
    /// Why Apply failed, shown in the dialog.
    error: Option<String>,
}

impl Cropper {
    pub fn open(original: Vec<u8>) -> Result<Cropper, String> {
        let unreadable = |e: rune::image::ImageError| format!("couldn't read the image ({e})");
        let [sw, sh] = probe_raster(&original, ImageLimits::default()).map_err(unreadable).map(|info| {
            let [w, h] = info.upright_size.unwrap_or(info.encoded_size);
            [w.max(1), h.max(1)]
        })?;
        let scale = (DECODE_SHORT_SIDE as f32 / sw.min(sh) as f32)
            .min(DECODE_LONG_SIDE as f32 / sw.max(sh) as f32)
            .min(1.0);
        let fit = |side: u32| ((side as f32 * scale).ceil() as u32).max(1);
        let (w, h, rgba) =
            raster_rgba_contain(&original, fit(sw), fit(sh), ImageLimits::default()).map_err(unreadable)?;
        let rgba: Arc<[u8]> = rgba.into();
        Ok(Cropper {
            animated: crate::picture::is_animated(&original),
            original,
            w,
            h,
            pixels: Pixels::from_shared(w, h, rgba.clone()),
            mask: cutout_mask(),
            rgba,
            zoom: 1.0,
            pan: [0.0, 0.0],
            turns: 0,
            error: None,
        })
    }

    fn quarter(&self) -> u32 {
        self.turns.rem_euclid(4) as u32
    }

    /// Minimum zoom, centred, unrotated: how the picture is drawn without cropping.
    pub fn is_default(&self) -> bool {
        self.zoom == 1.0 && self.pan == [0.0, 0.0] && self.quarter() == 0
    }

    fn clamp(&self, pan: [f32; 2], zoom: f32) -> [f32; 2] {
        clamp_pan(pan, zoom, self.w, self.h, self.quarter())
    }

    /// Zoom to `next`, keeping the point (`mx`, `my`) still: relative to the viewport's centre,
    /// in crop radii.
    pub fn zoom_to(&mut self, next: f32, mx: f32, my: f32) {
        let z = next.clamp(1.0, MAX_ZOOM);
        if z == self.zoom || !z.is_finite() {
            return;
        }
        let ratio = z / self.zoom;
        let around = [mx * (1.0 - ratio) + self.pan[0] * ratio, my * (1.0 - ratio) + self.pan[1] * ratio];
        self.zoom = z;
        self.pan = self.clamp(around, z);
    }

    /// Zoom around a point given in viewport points.
    fn zoom_at(&mut self, factor: f32, x: f32, y: f32) {
        self.zoom_to(self.zoom * factor, (x - VIEW_W / 2.0) / RADIUS, (y - VIEW_H / 2.0) / RADIUS);
    }

    pub fn rotate(&mut self, clockwise: bool) {
        self.turns += if clockwise { 1 } else { -1 };
        self.pan = self.clamp(self.pan, self.zoom);
    }

    pub fn reset(&mut self) {
        self.zoom = 1.0;
        self.pan = [0.0, 0.0];
        self.turns = 0;
    }

    /// Move by (`dx`, `dy`) points, as far as the edges allow.
    fn nudge(&mut self, dx: f32, dy: f32) {
        self.pan = self.clamp([self.pan[0] + dx / RADIUS, self.pan[1] + dy / RADIUS], self.zoom);
    }

    /// Whether Save uploads the file as picked: nothing was moved and it's already acceptable.
    fn keeps_original(&self) -> bool {
        self.is_default() && fireside_proto::image::validate(&self.original).is_ok()
    }

    /// What Save uploads: the file itself if [`Self::keeps_original`], otherwise the cutout's
    /// square, rendered and encoded.
    pub fn result(&self) -> Result<Vec<u8>, String> {
        if self.keeps_original() {
            return Ok(self.original.clone());
        }
        let (side, rgba) = self.render();
        crate::picture::encode(side, side, &rgba, fireside_proto::MAX_IMAGE_BYTES)
    }

    /// The square under the cutout, as straight-alpha RGBA: (side, pixels). The side is
    /// [`OUTPUT`], or less when the picture has fewer pixels than that across the cutout.
    pub fn render(&self) -> (u32, Vec<u8>) {
        let (rw, rh, rotated) = rotate_quarters(&self.rgba, self.w, self.h, self.quarter());
        let k = units_per_pixel(self.zoom, self.w, self.h) as f64;
        // The cutout spans 2 radii; the pan moves the picture, so the cutout moves against it.
        let side = (2.0 / k).min(rw.min(rh) as f64);
        let cx = rw as f64 / 2.0 - self.pan[0] as f64 / k;
        let cy = rh as f64 / 2.0 - self.pan[1] as f64 / k;
        let left = (cx - side / 2.0).clamp(0.0, rw as f64 - side);
        let top = (cy - side / 2.0).clamp(0.0, rh as f64 - side);
        let out = (side.round() as u32).clamp(1, OUTPUT);

        let src = ImageRef::new(rw, rh, &rotated, PixelType::U8x4).expect("buffer matches its size");
        let mut dst = FirImage::new(out, out, PixelType::U8x4);
        let options = ResizeOptions::new()
            .resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom))
            .crop(left, top, side, side);
        Resizer::new().resize(&src, &mut dst, &options).expect("same pixel types");
        (out, dst.into_vec())
    }
}

/// Pixels per point in [`cutout_mask`], so its edge stays smooth on HiDPI screens.
const MASK_SCALE: f32 = 2.0;
/// How opaque the dim surround is. Rune blends in linear light, where black darkens less than
/// in a browser's sRGB blending: 0.8 here looks like the web component's 0.55.
const DIM: f32 = 0.8;

/// The dim surround: translucent black over the viewport, clear inside the cutout, with an
/// antialiased edge. Drawn as a picture because Rune has no mask or even-odd fill to cut a hole.
fn cutout_mask() -> Pixels {
    let (w, h) = ((VIEW_W * MASK_SCALE) as u32, (VIEW_H * MASK_SCALE) as u32);
    let (cx, cy, r) = (w as f32 / 2.0, h as f32 / 2.0, RADIUS * MASK_SCALE);
    let rgba = (0..h)
        .flat_map(|y| {
            (0..w).flat_map(move |x| {
                let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                let coverage = (d - r + 0.5).clamp(0.0, 1.0);
                [0, 0, 0, (coverage * DIM * 255.0).round() as u8]
            })
        })
        .collect();
    Pixels::from_rgba(w, h, rgba)
}

/// Crop radii per source pixel. At zoom 1 the picture's short side spans the cutout exactly.
fn units_per_pixel(zoom: f32, w: u32, h: u32) -> f32 {
    2.0 * zoom / w.min(h) as f32
}

/// Keeps the cutout covered by the picture.
fn clamp_pan(pan: [f32; 2], zoom: f32, w: u32, h: u32, quarter: u32) -> [f32; 2] {
    let (w, h) = if quarter % 2 == 1 { (h, w) } else { (w, h) };
    let k = units_per_pixel(zoom, w, h);
    let max_x = (w as f32 * k / 2.0 - 1.0).max(0.0);
    let max_y = (h as f32 * k / 2.0 - 1.0).max(0.0);
    [pan[0].clamp(-max_x, max_x), pan[1].clamp(-max_y, max_y)]
}

/// Turns an RGBA image `quarter` quarter turns clockwise: (width, height, pixels).
fn rotate_quarters(rgba: &[u8], w: u32, h: u32, quarter: u32) -> (u32, u32, std::borrow::Cow<'_, [u8]>) {
    let (w, h) = (w as usize, h as usize);
    let (ow, oh) = if quarter % 2 == 1 { (h, w) } else { (w, h) };
    if quarter.is_multiple_of(4) {
        return (w as u32, h as u32, rgba.into());
    }
    let mut out = vec![0u8; rgba.len()];
    for y in 0..oh {
        for x in 0..ow {
            // The source pixel that lands at (x, y).
            let (sx, sy) = match quarter % 4 {
                1 => (y, h - 1 - x),
                2 => (w - 1 - x, h - 1 - y),
                _ => (w - 1 - y, x),
            };
            let (from, to) = ((sy * w + sx) * 4, (y * ow + x) * 4);
            out[to..to + 4].copy_from_slice(&rgba[from..from + 4]);
        }
    }
    (ow as u32, oh as u32, out.into())
}

// ---------------------------------------------------------------------------------------------
// State

impl State {
    /// Opens the cropper on a picked file, or explains why it can't.
    pub fn open_cropper(&mut self, bytes: Vec<u8>) {
        match Cropper::open(bytes) {
            Ok(cropper) => self.cropper = Some(cropper),
            Err(why) => self.error = Some(format!("Can't use that picture: {why}.")),
        }
    }

    pub fn apply_crop(&mut self) {
        let Some(cropper) = &mut self.cropper else { return };
        match cropper.result() {
            Ok(bytes) => {
                self.cropper = None;
                self.command(fireside_core::Command::SetAvatar(Some(bytes)));
            }
            Err(why) => cropper.error = Some(format!("Couldn't save the picture: {why}.")),
        }
    }

    fn crop_mut(&mut self) -> Option<&mut Cropper> {
        self.cropper.as_mut()
    }
}

// ---------------------------------------------------------------------------------------------
// View

/// The dialog over everything else, or `None` when nothing is being cropped. Laid out like the
/// channel dialog: a well with a hint under it, then a secondary action on the left of the
/// buttons.
pub fn overlay(s: &State, p: &Palette) -> Option<El> {
    let c = s.cropper.as_ref()?;
    let title = "Crop profile picture";

    let hint = match (c.animated, c.keeps_original(), c.is_default()) {
        (true, true, _) => "It's animated, and keeps moving if you save it without cropping.",
        (true, false, true) => "It's animated, but too big to keep moving: it saves as a still picture.",
        (true, false, false) => "Cropping an animation saves it as a still picture.",
        (false, ..) => "Drag to move it, scroll to zoom. It shows as a circle everywhere.",
    };
    let mut body = col()
        .w_full()
        .gap(12.0)
        .child(viewport(c, p))
        .child(controls(c, p))
        .child(text(hint).font(theme::LABEL).color(p.faint).w_full().wrap());
    if let Some(error) = &c.error {
        body = body.child(text(error.clone()).font(theme::LABEL).color(p.danger).w_full().wrap());
    }

    let mut reset = button("cropper/reset", "Reset", Kind::Ghost, p).help("Reset (0)").on_press(|s: &mut State| {
        if let Some(c) = s.crop_mut() {
            c.reset();
        }
    });
    if c.is_default() {
        reset = reset.disabled(true).dim(0.5);
    }
    let buttons = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(reset)
        .child(spacer())
        .child(button("cropper/cancel", "Cancel", Kind::Ghost, p).on_press(|s: &mut State| s.cropper = None))
        .child(button("cropper/apply", "Save", Kind::Primary, p).on_press(|s: &mut State| s.apply_crop()));

    let card = col()
        .key("cropper")
        .role("dialog")
        .label(title)
        .modal_tx(true, |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.cropper = None
        })
        .w(DIALOG_W)
        .padding(DIALOG_PADDING)
        .gap(20.0)
        .radius(12.0)
        .fill(p.surface)
        .border(1.0, p.separator)
        .shadow(8.0, 28.0, Color::BLACK.alpha(0.35))
        .child(text(title).font(theme::HEADING).color(p.text))
        .child(body)
        .child(buttons);
    Some(
        el().key("cropper/scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(Color::BLACK.alpha(0.5))
            .center()
            .child(card),
    )
}

fn viewport(c: &Cropper, p: &Palette) -> El {
    let (cx, cy) = (VIEW_W / 2.0, VIEW_H / 2.0);
    let scale = units_per_pixel(c.zoom, c.w, c.h) * RADIUS;
    let (iw, ih) = (c.w as f32 * scale, c.h as f32 * scale);
    let picture = el()
        .pin(Some(cx - iw / 2.0 + c.pan[0] * RADIUS), Some(cy - ih / 2.0 + c.pan[1] * RADIUS), None, None)
        .size(iw, ih)
        .pixels(&c.pixels)
        .rotate(c.turns as f32 * FRAC_PI_2);

    // A circle of `radius` drawn as a border `width` wide, centred on the cutout.
    let ring = |radius: f32, width: f32, color: Color| {
        let outer = radius + width;
        el().pin(Some(cx - outer), Some(cy - outer), None, None)
            .size(outer * 2.0, outer * 2.0)
            .radius(outer)
            .border(width, color)
    };
    let dim = el().pin(Some(0.0), Some(0.0), None, None).size(VIEW_W, VIEW_H).pixels(&c.mask);
    el().key(VIEWPORT)
        .role("application")
        .label("Crop area")
        .help("Drag or use the arrow keys to move the picture (Shift for bigger steps). Plus and minus zoom, R rotates, 0 resets.")
        .focusable(true)
        // Keys work straight away: the dialog opens with the picture focused.
        .autofocus()
        .size(VIEW_W, VIEW_H)
        .radius(8.0)
        .clip_rounded(8.0)
        // The same well as a text field, so a picture narrower than the cutout sits in it.
        .fill(p.chrome)
        .cursor(Cursor::Grab)
        .child(picture)
        .child(dim)
        .child(ring(RADIUS - 2.0, 4.0, Color::BLACK.alpha(0.35)))
        .child(ring(RADIUS - 0.75, 1.5, Color::WHITE.alpha(0.9)))
        .on_drag(|s: &mut State, d: &mut Drag, _: &mut Tx| {
            let Some(c) = s.crop_mut() else { return };
            if d.phase == Phase::Down {
                d.data_xy = c.pan;
                return;
            }
            c.pan = c.clamp([d.data_xy[0] + d.dx / RADIUS, d.data_xy[1] + d.dy / RADIUS], c.zoom);
        })
        .on_wheel(|s: &mut State, e: WheelEvent, _: &mut Tx| {
            let Some(c) = s.crop_mut() else { return false };
            let factor = match e.ticks {
                Some(ticks) => 1.2f32.powf(ticks),
                None => (e.dy * 0.005).exp(),
            };
            c.zoom_at(factor, e.x, e.y);
            true
        })
        .on_magnify(|s: &mut State, e: MagnifyEvent, _: &mut Tx| {
            let Some(c) = s.crop_mut() else { return false };
            c.zoom_at(1.0 + e.delta, e.x, e.y);
            true
        })
        .on_key(|s: &mut State, e: &KeyEvent, _: &mut Tx| {
            let Some(c) = s.crop_mut() else { return false };
            if e.mods.cmd || e.mods.alt || e.mods.ctrl {
                return false;
            }
            let step = if e.mods.shift { 20.0 } else { 5.0 };
            match &e.key {
                Key::Left => c.nudge(-step, 0.0),
                Key::Right => c.nudge(step, 0.0),
                Key::Up => c.nudge(0.0, -step),
                Key::Down => c.nudge(0.0, step),
                Key::Text(t) => match t.as_str() {
                    "+" | "=" => c.zoom_to(c.zoom * KEY_ZOOM_STEP, 0.0, 0.0),
                    "-" | "_" => c.zoom_to(c.zoom / KEY_ZOOM_STEP, 0.0, 0.0),
                    "r" => c.rotate(true),
                    "R" => c.rotate(false),
                    "0" => c.reset(),
                    _ => return false,
                },
                _ => return false,
            }
            true
        })
}

/// `[-] ----o---- [+]  [rotate]`: the app's slider (as in a person's volume) between zoom
/// buttons.
fn controls(c: &Cropper, p: &Palette) -> El {
    let fraction = (c.zoom - 1.0) / (MAX_ZOOM - 1.0);
    let track = row()
        .w_full()
        .h(4.0)
        .center_y()
        .child(el().grow(fraction).h(4.0).radius(2.0).fill(p.accent))
        .child(el().size(14.0, 14.0).radius(7.0).fill(p.text))
        .child(el().grow(1.0 - fraction).h(4.0).radius(2.0).fill(p.raised));
    let slider = row()
        .key("cropper/zoom")
        .role("slider")
        .label(format!("Zoom {:.0}%", c.zoom * 100.0))
        .grow(1.0)
        .shrink()
        .h(32.0)
        .px(4.0)
        .center_y()
        .child(track)
        .on_drag(|s: &mut State, d: &mut Drag, _: &mut Tx| {
            let Some(c) = s.crop_mut() else { return };
            c.zoom_to(1.0 + (MAX_ZOOM - 1.0) * (d.x / d.w.max(1.0)).clamp(0.0, 1.0), 0.0, 0.0);
        });
    let zoom_button = |key: &str, glyph: &'static rune::Icon, help: &str, enabled: bool, factor: f32| {
        let b = icon_button(key, glyph, help, p.muted, p).on_press(move |s: &mut State| {
            if let Some(c) = s.crop_mut() {
                c.zoom_to(c.zoom * factor, 0.0, 0.0);
            }
        });
        if enabled { b } else { b.disabled(true).dim(0.5) }
    };
    row()
        .w_full()
        .gap(4.0)
        .center_y()
        .child(zoom_button("cropper/zoom-out", &icons::ZOOM_OUT, "Zoom out", c.zoom > 1.0, 1.0 / ZOOM_STEP))
        .child(slider)
        .child(zoom_button("cropper/zoom-in", &icons::ZOOM_IN, "Zoom in", c.zoom < MAX_ZOOM, ZOOM_STEP))
        .child(
            icon_button("cropper/rotate", &icons::ROTATE_RIGHT, "Rotate (R)", p.muted, p).ml(8.0).on_press(
                |s: &mut State| {
                    if let Some(c) = s.crop_mut() {
                        c.rotate(true);
                    }
                },
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `w` x `h` picture whose every pixel says where it came from: red = x, green = y.
    fn coordinates(w: u32, h: u32) -> Vec<u8> {
        (0..h).flat_map(|y| (0..w).flat_map(move |x| [x as u8, y as u8, 0, 255])).collect()
    }

    fn cropper(w: u32, h: u32) -> Cropper {
        let png = rune::image::encode_png_rgba8(w, h, &coordinates(w, h)).unwrap();
        Cropper::open(png).unwrap()
    }

    fn at(rgba: &[u8], side: u32, x: u32, y: u32) -> [u8; 2] {
        let i = ((y * side + x) * 4) as usize;
        [rgba[i], rgba[i + 1]]
    }

    #[test]
    fn rotates_quarter_turns() {
        // 3 wide, 2 tall. Clockwise, the bottom-left corner comes to the top-left.
        let px = coordinates(3, 2);
        let (w, h, cw) = rotate_quarters(&px, 3, 2, 1);
        assert_eq!((w, h), (2, 3));
        assert_eq!(at(&cw, 2, 0, 0), [0, 1]);
        assert_eq!(at(&cw, 2, 1, 0), [0, 0]);
        let (_, _, half) = rotate_quarters(&px, 3, 2, 2);
        assert_eq!(at(&half, 3, 0, 0), [2, 1]);
        let (_, _, ccw) = rotate_quarters(&px, 3, 2, 3);
        assert_eq!(at(&ccw, 2, 0, 0), [2, 0]);
    }

    #[test]
    fn pan_keeps_the_cutout_covered() {
        // A 200x100 picture at zoom 1: 2 radii tall, 4 wide, so it can slide 1 radius sideways.
        assert_eq!(clamp_pan([5.0, 5.0], 1.0, 200, 100, 0), [1.0, 0.0]);
        // Turned a quarter, it can slide up and down instead.
        assert_eq!(clamp_pan([5.0, 5.0], 1.0, 200, 100, 1), [0.0, 1.0]);
        // At zoom 2 it's 4 radii tall: 1 radius of slack vertically.
        assert_eq!(clamp_pan([-5.0, -5.0], 2.0, 200, 100, 0), [-3.0, -1.0]);
    }

    #[test]
    fn untouched_pictures_go_up_as_picked() {
        let c = cropper(80, 60);
        let png = c.original.clone();
        assert_eq!(c.result().unwrap(), png);
    }

    #[test]
    fn crops_what_the_cutout_shows() {
        // 200x100, pushed all the way right: the cutout shows the left square, x 0..100.
        let mut c = cropper(200, 100);
        c.pan = c.clamp([9.0, 0.0], 1.0);
        let (side, rgba) = c.render();
        assert_eq!(side, 100);
        assert!(at(&rgba, side, 0, 0)[0] <= 1);
        assert!((97..=99).contains(&at(&rgba, side, 99, 0)[0]));

        // Zoomed 2x and centred: the middle 50x50, x 75..125, y 25..75.
        let mut c = cropper(200, 100);
        c.zoom_to(2.0, 0.0, 0.0);
        let (side, rgba) = c.render();
        assert_eq!(side, 50);
        let [x, y] = at(&rgba, side, 0, 0);
        assert!((75..=76).contains(&x) && (25..=26).contains(&y), "top-left came from {x},{y}");

        // A quarter turn clockwise, pushed to the top: the rotated picture is 100x200, and its
        // top square came from the source's left side, with the source's bottom on the left.
        let mut c = cropper(200, 100);
        c.rotate(true);
        c.pan = c.clamp([0.0, 9.0], 1.0);
        let (side, rgba) = c.render();
        assert_eq!(side, 100);
        let [x, y] = at(&rgba, side, 0, 0);
        assert!(x <= 1 && y >= 98, "top-left came from {x},{y}");
    }

    #[test]
    fn zoom_keeps_the_point_under_the_pointer() {
        let mut c = cropper(400, 400);
        // Zoom 2x around a point half a radius right of centre: that point stays put, so the
        // picture's centre moves left by half a radius.
        c.zoom_to(2.0, 0.5, 0.0);
        assert!((c.pan[0] + 0.5).abs() < 1e-5 && c.pan[1] == 0.0, "{:?}", c.pan);
    }

    /// Drives the dialog the way a person would: drag, wheel, keys, then Apply.
    #[test]
    fn the_dialog_moves_zooms_and_applies() {
        use rune::{Env, Mods, Runtime};

        let mut s = crate::offline_state();
        crate::avatar_crop(&mut s);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find(VIEWPORT).expect("the cropper shows");
        let crop = |rt: &Runtime<State>| {
            let c = rt.state.cropper.as_ref().unwrap();
            (c.zoom, c.pan, c.turns)
        };

        // The 900x600 picture can only slide sideways at zoom 1.
        let drag = |rt: &mut Runtime<State>, dx: f32, dy: f32| {
            rt.pointer_down(x, y);
            rt.pointer_move(x + dx / 2.0, y + dy / 2.0);
            rt.pointer_move(x + dx, y + dy);
            rt.pointer_up(x + dx, y + dy);
            rt.frame(0.0);
        };
        drag(&mut rt, 30.0, 30.0);
        let (zoom, pan, _) = crop(&rt);
        assert_eq!(zoom, 1.0);
        assert!((pan[0] - 30.0 / RADIUS).abs() < 1e-4 && pan[1] == 0.0, "{pan:?}");
        // It's half a radius wider than the cutout on each side, and stops there.
        drag(&mut rt, 200.0, 0.0);
        assert_eq!(crop(&rt).1, [0.5, 0.0]);

        rt.set_wheel_glide(false);
        rt.wheel_event(WheelEvent::new(0.0, 120.0).at(x, y).phase(rune::GesturePhase::Began).time(Some(1.0)));
        rt.frame(1.0 / 60.0);
        assert!(crop(&rt).0 > 1.0, "the wheel zooms in");

        rt.key(KeyEvent { key: Key::Text("r".into()), mods: Mods::default() });
        rt.key(KeyEvent { key: Key::Text("0".into()), mods: Mods::default() });
        rt.frame(0.0);
        assert_eq!(crop(&rt), (1.0, [0.0, 0.0], 0), "R turned it, 0 reset it");
        rt.key(KeyEvent { key: Key::Text("r".into()), mods: Mods::default() });
        rt.frame(0.0);
        assert_eq!(crop(&rt).2, 1);

        rt.click("cropper/apply");
        rt.frame(0.0);
        assert!(rt.state.cropper.is_none(), "Apply closes the dialog");
        assert!(rt.state.error.is_none());
    }

    #[test]
    fn big_pictures_are_decoded_smaller() {
        let c = cropper(2200, 2100);
        assert!((DECODE_SHORT_SIDE - 1..=DECODE_SHORT_SIDE).contains(&c.w.min(c.h)), "{}x{}", c.w, c.h);
    }
}
