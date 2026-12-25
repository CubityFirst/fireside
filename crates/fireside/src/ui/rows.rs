//! Long scrolling lists that build only the rows near what's on screen.
//!
//! A row is built until it's been drawn once, which tells its height. After that, rows far from
//! the screen are left out, and a gap exactly as high as they were stands in for them. The list is
//! as long as with every row built, so jumps, the scroll bar and staying at the bottom come out
//! the same. Rows that matter wherever they are get built too: the one a jump goes to, the one with
//! the focus or selected text, and the next ones Tab can reach.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use rune::{Anim, El, Live, ScrollPos, ScrollSource, Tx, col, el};

use crate::state::State;

#[cfg(test)]
mod tests;

/// How high a list is taken to be before it's been on screen: more than most windows.
const UNSEEN: f32 = 2000.0;
/// How high a row is taken to be until it's been drawn. It's built whatever this says.
const ROW: f32 = 56.0;
/// How many screens around where a jump goes are built. Rune starts gliding up to two screens away,
/// with one more in sight there if the jump goes to either end of the list. The other half is so
/// [`Shown::scrolled`] doesn't ask for more on the way: a new view would cut the glide short.
const AROUND_JUMP: f32 = 3.6;
/// How many screens either way are built while a message above or on screen grows or shrinks. What's
/// under it moves by as much, and brings what was further away into sight.
const AROUND_CHANGE: f32 = 3.6;

/// One row of a list.
pub struct Row {
    pub id: u128,
    /// The space above it.
    pub gap: f32,
    /// Its height, if that's always the same. Otherwise it's measured.
    pub height: Option<f32>,
    /// Changes when its height might (see [`look`]).
    pub look: u64,
    /// Built wherever it is.
    pub keep: bool,
}

/// What a list is besides its rows.
pub struct List {
    /// Its scrolling element's key.
    pub name: &'static str,
    /// Which list it shows, as the same element can show one channel and then another.
    pub of: u64,
    /// Its rows' width, or anything that changes with it.
    pub width: f32,
    /// What's under it in the scrolling element.
    pub below: f32,
    /// It opens at its bottom and stays there.
    pub from_bottom: bool,
}

/// A hash of what a row's height depends on.
pub fn look(of: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    of.hash(&mut hasher);
    hasher.finish()
}

/// Every list's row heights and where it's scrolled to.
#[derive(Default)]
pub struct Lists {
    lists: RefCell<HashMap<&'static str, Rc<RefCell<Shown>>>>,
    views: Cell<u64>,
    /// The system's text size.
    text: Cell<f32>,
    /// Builds every row, to compare with.
    #[cfg(test)]
    all: Cell<bool>,
}

/// A row that's been built.
struct Known {
    look: u64,
    /// Tab stops in it.
    stop: bool,
    drawn: Rc<Drawn>,
}

/// A row's height as it was last drawn, and as laid out while that may not be the same: a row that's
/// on screen grows and shrinks over several frames.
struct Drawn {
    /// No height until it's been drawn.
    rect: Live<[f32; 4]>,
    laid: Cell<Laid>,
    /// It was last built away from those near the screen, with others left out in between.
    apart: Cell<bool>,
}

/// How high a row is laid out.
#[derive(Clone, Copy, PartialEq)]
enum Laid {
    /// Rune says so in the frame after it's first drawn.
    Unknown,
    High(f32),
    AsDrawn,
    /// It was left out before it was drawn at this height.
    LeftOut(f32),
}

impl Drawn {
    fn new() -> Rc<Self> {
        Rc::new(Drawn { rect: Live::new([0.0; 4]), laid: Cell::new(Laid::Unknown), apart: Cell::new(false) })
    }

    /// 0 until it's been drawn.
    fn height(&self) -> f32 {
        let drawn = self.rect.get()[3];
        match self.laid.get() {
            Laid::High(laid) if (drawn - laid).abs() > 0.5 => laid,
            Laid::High(_) => {
                self.laid.set(Laid::AsDrawn);
                drawn
            }
            Laid::LeftOut(laid) => laid,
            Laid::Unknown | Laid::AsDrawn => drawn,
        }
    }

    /// Whether it may not be drawn at its full height yet.
    fn settling(&self) -> bool {
        self.height() == 0.0 || matches!(self.laid.get(), Laid::Unknown | Laid::High(_))
    }

    /// It's built in this view, or left out.
    fn build(&self, built: bool) {
        match self.laid.get() {
            Laid::High(laid) if !built => self.laid.set(Laid::LeftOut(laid)),
            Laid::LeftOut(_) if built => self.laid.set(Laid::Unknown),
            _ => {}
        }
    }
}

/// A row in the last view.
struct Placed {
    gap: f32,
    height: f32,
    /// If its height is measured.
    drawn: Option<Rc<Drawn>>,
    built: bool,
    /// Built for being near the screen, or where a jump goes.
    near: bool,
}

impl Placed {
    /// Its height as drawn by now, or 0 before that.
    fn height(&self) -> f32 {
        self.drawn.as_ref().filter(|_| self.built).map_or(self.height, |drawn| drawn.rect.get()[3])
    }

    fn settling(&self) -> bool {
        self.drawn.as_ref().is_some_and(|drawn| drawn.settling())
    }
}

struct Shown {
    /// The view it was last in.
    view: u64,
    /// The width of its rows, the system's text size and the display's scale: what every height
    /// depends on.
    width: (f32, f32),
    scale: f32,
    below: f32,
    known: HashMap<u64, HashMap<u128, Known>>,
    placed: Vec<Placed>,
    at: Option<At>,
    /// Which list was shown last.
    of: u64,
    /// The space above it in what scrolls.
    above: Cell<Option<f32>>,
    /// The row a jump is going to, until it's on screen.
    aim: Option<Aim>,
    /// Its place in the last view's rows.
    aimed: Option<usize>,
    focused: Option<u128>,
    selected: Option<u128>,
    /// How far the rows are moved for a frame (see [`Shown::slip`]).
    slip: Live<[f32; 2]>,
}

enum Aim {
    Key(String),
    Id(u128),
}

/// Where a list is scrolled to: what's at the top of the screen, from the list's own top, and how
/// high the screen is.
#[derive(Clone, Copy)]
struct At {
    top: f32,
    height: f32,
    bottom: bool,
}

impl Lists {
    /// A new view is being built.
    pub fn begin_view(&self, text: f32) {
        self.views.set(self.views.get() + 1);
        self.text.set(text);
    }

    fn get(&self, name: &'static str) -> Rc<RefCell<Shown>> {
        let new = || {
            Rc::new(RefCell::new(Shown {
                view: 0,
                width: (0.0, 0.0),
                scale: 0.0,
                below: 0.0,
                known: HashMap::new(),
                placed: Vec::new(),
                at: None,
                of: 0,
                above: Cell::new(None),
                aim: None,
                aimed: None,
                focused: None,
                selected: None,
                slip: Live::new([0.0; 2]),
            }))
        };
        self.lists.borrow_mut().entry(name).or_insert_with(new).clone()
    }

    /// The next view scrolls list `name` to the row keyed `key`, so builds that and what's around it.
    pub fn aim(&self, name: &'static str, key: String) {
        self.get(name).borrow_mut().aim = Some(Aim::Key(key));
    }

    /// The list. `stop` says whether Tab stops in a row, `key` is its element's key, and `build`
    /// builds it. The element it scrolls in goes through [`Lists::watch`].
    pub fn rows(
        &self,
        list: List,
        rows: &[Row],
        stop: impl Fn(usize) -> bool,
        key: impl Fn(usize) -> String,
        mut build: impl FnMut(usize) -> El,
    ) -> El {
        let shared = self.get(list.name);
        let shown = &mut *shared.borrow_mut();
        let been_away = shown.view + 1 < self.views.get();
        shown.view = self.views.get();
        let width = (list.width, self.text.get());
        if shown.width != width {
            shown.width = width;
            shown.known.clear();
        }
        shown.below = list.below;
        if shown.of != list.of {
            shown.of = list.of;
            shown.above.set(None);
        }
        let known = shown.known.entry(list.of).or_default();

        let mut placed = Vec::with_capacity(rows.len());
        let (mut tops, mut stops) = (Vec::with_capacity(rows.len()), Vec::new());
        let mut end = 0.0;
        for (i, row) in rows.iter().enumerate() {
            let (height, drawn) = match row.height {
                Some(height) => (height, None),
                None => {
                    let new = || Known { look: row.look, stop: stop(i), drawn: Drawn::new() };
                    let row_known = known.entry(row.id).or_insert_with(new);
                    if row_known.look != row.look {
                        *row_known = new();
                    } else if row_known.drawn.laid.get() == Laid::Unknown && row_known.drawn.height() > 0.0 {
                        // It would have been said by now if it weren't.
                        row_known.drawn.laid.set(Laid::AsDrawn);
                    }
                    if row_known.stop {
                        stops.push(i);
                    }
                    (row_known.drawn.height(), Some(row_known.drawn.clone()))
                }
            };
            let kept = row.keep || shown.focused == Some(row.id) || shown.selected == Some(row.id);
            tops.push(end + row.gap);
            end += row.gap + if height > 0.0 { height } else { ROW };
            placed.push(Placed { gap: row.gap, height, drawn, built: kept || height == 0.0, near: false });
        }
        let bottom = |i: usize| tops.get(i + 1).map_or(end, |top| top - rows[i + 1].gap);

        // What's on screen and as much again above and below, and the same around where a jump goes.
        let (top, height) = match shown.at {
            Some(at) if at.bottom && list.from_bottom => (end - at.height, at.height),
            Some(at) => (at.top, at.height),
            None => (if list.from_bottom { end - UNSEEN } else { 0.0 }, UNSEEN),
        };
        let mut near = vec![(top - height, top + 2.0 * height)];
        if let Some(at) = shown.at {
            // It might not follow the bottom: another channel starts from where this one was.
            let changed = placed.iter().zip(&tops).any(|(row, &top)| top < at.top + at.height && row.settling());
            let around = if changed { AROUND_CHANGE } else { 1.0 } * at.height;
            near.push((at.top - around, at.top + at.height + around));
            if been_away && list.from_bottom {
                // Rune puts it back where it was, and says nothing if that's all as before. If it
                // has forgotten, the list starts from its bottom.
                near.push((end - UNSEEN, end));
            }
        }
        let aim = shown.aim.as_ref().and_then(|aim| match aim {
            Aim::Key(aim) => (0..rows.len()).find(|&i| key(i) == *aim),
            Aim::Id(id) => rows.iter().position(|row| row.id == *id),
        });
        if let Some(i) = aim {
            near.push((tops[i] - AROUND_JUMP * height, bottom(i) + AROUND_JUMP * height));
        }
        for (i, place) in placed.iter_mut().enumerate() {
            place.near = near.iter().any(|&(from, to)| bottom(i) >= from && tops[i] <= to);
            #[cfg(test)]
            (place.near |= self.all.get());
            place.built |= place.near;
        }
        // The rows Tab goes to next, from what's on screen, from the focused row, and from either
        // end of the list.
        let focused = shown.focused.and_then(|id| rows.iter().position(|r| r.id == id));
        let around = [Some(near[0]), focused.map(|i| (tops[i], bottom(i)))];
        for (from, to) in around.into_iter().flatten() {
            let before = stops.partition_point(|&i| tops[i] < from).checked_sub(1);
            let after = stops.partition_point(|&i| bottom(i) <= to);
            for i in [before, Some(after)].into_iter().flatten().filter_map(|at| stops.get(at)) {
                placed[*i].built = true;
            }
        }
        for &i in stops.first().into_iter().chain(stops.last()) {
            placed[i].built = true;
        }

        // Rune slides rows that were there to their new places, but not ones just built. That would
        // leave a hole where older messages arrive above during a jump, or next to one that was
        // built on its own. Those go straight to where they belong.
        let mut snaps = Vec::with_capacity(rows.len());
        for run in placed.chunk_by(|a, b| a.built == b.built) {
            let apart = !run.iter().any(|row| row.near);
            snaps.extend(run.iter().map(|row| {
                let was_apart = row.drawn.as_ref().is_some_and(|drawn| drawn.apart.replace(apart));
                aim.is_some() || apart || was_apart
            }));
        }

        let mut out = col().w_full().live_offset(&shown.slip);
        let mut left_out = 0.0;
        for (i, place) in placed.iter().enumerate() {
            if let Some(drawn) = &place.drawn {
                drawn.build(place.built);
            }
            if !place.built {
                left_out += place.gap + place.height;
                continue;
            }
            if left_out > 0.0 {
                out = out.child(el().w_full().h(left_out));
                left_out = 0.0;
            }
            let mut row = build(i).mt(place.gap);
            if snaps[i] {
                row = row.frame_motion(Anim::INSTANT);
            }
            if let Some(drawn) = &place.drawn {
                row = row.drawn_rect_into(&drawn.rect);
                if drawn.settling() {
                    let drawn = drawn.clone();
                    row = row.on_layout_any(move |[_, _, _, height], tx| {
                        drawn.laid.set(Laid::High(height));
                        tx.live_only();
                    });
                }
                let (id, list) = (rows[i].id, shared.clone());
                row = row.on_selection_change(move |_: &mut State, change, tx| {
                    tx.live_only();
                    keep(&mut list.borrow_mut().selected, id, change.selection().is_some());
                });
                if stops.binary_search(&i).is_ok() {
                    let list = shared.clone();
                    row = row.on_focus_within_change(move |_: &mut State, inside, tx| {
                        let shown = &mut *list.borrow_mut();
                        keep(&mut shown.focused, id, inside);
                        if inside {
                            // It's scrolled into sight next, and Tab goes on from it.
                            shown.aim = Some(Aim::Id(id));
                        } else {
                            tx.live_only();
                        }
                    });
                }
            }
            out = out.child(row);
        }
        if left_out > 0.0 {
            out = out.child(el().w_full().h(left_out));
        }
        shown.placed = placed;
        shown.aimed = aim;
        out
    }

    /// Follows the scrolling of `view`, the element keyed `name`, after its list was built.
    pub fn watch(&self, name: &'static str, view: El) -> El {
        let shown = self.get(name);
        if shown.borrow().view != self.views.get() {
            // Nothing in it for now, though it's still there and scrolled to somewhere.
            let mut shown = shown.borrow_mut();
            shown.view = self.views.get();
            shown.placed.clear();
            shown.above.set(None);
            shown.aimed = None;
        }
        let after = shown.clone();
        view.on_scroll_offset(move |at| {
            let shown = shown.borrow();
            shown.slip.set([0.0, shown.slip(at)]);
        })
        .on_scroll_offset_state(move |_: &mut State, at, tx: &mut Tx| {
            if !after.borrow_mut().scrolled(at, tx.scale()) {
                tx.live_only();
            }
        })
    }
}

/// Notes that row `id` is the one, or no longer is.
fn keep(which: &mut Option<u128>, id: u128, on: bool) {
    if on {
        *which = Some(id);
    } else if *which == Some(id) {
        *which = None;
    }
}

impl Shown {
    /// Where the rows built last end up, one after another as (top, bottom), and how high the list
    /// is. `None` before they've been drawn.
    fn built(&self) -> Option<(Vec<(f32, f32)>, f32)> {
        let (mut runs, mut end): (Vec<(f32, f32)>, f32) = (Vec::new(), 0.0);
        let mut joined = false;
        for row in &self.placed {
            let height = row.height();
            if height == 0.0 {
                return None;
            }
            let from = end;
            end += row.gap + height;
            match runs.last_mut().filter(|_| joined) {
                Some(run) if row.built => run.1 = end,
                None if row.built => runs.push((from, end)),
                _ => {}
            }
            joined = row.built;
        }
        Some((runs, end))
    }

    /// Whether any of row `i` is.
    fn on_screen(&self, i: usize, at: At) -> bool {
        let top = self.placed[..i].iter().map(|row| row.gap + row.height()).sum::<f32>() + self.placed[i].gap;
        top < at.top + at.height && top + self.placed[i].height() > at.top
    }

    fn at(&self, at: ScrollPos, total: f32) -> At {
        // If nothing scrolls, all of it is on screen anyway.
        let mut above = if at.max[1] > 0.0 { at.max[1] + at.viewport[1] - total - self.below } else { 0.0 };
        // How far it scrolls counts a row's full height at once, and `total` only as it's drawn.
        match self.above.get().filter(|_| self.placed.iter().any(Placed::settling)) {
            Some(before) => above = before,
            None if at.max[1] > 0.0 && !self.placed.is_empty() => self.above.set(Some(above)),
            None => {}
        }
        At { top: at.offset[1] - above, height: at.viewport[1], bottom: at.offset[1] >= at.max[1] - 1.0 }
    }

    /// A scroll can go past the rows that are built in one go, as when dragging the scroll bar.
    /// The view that builds the right ones comes a frame later. Until then the nearest are moved
    /// into sight by this much, so there's never a blank frame. A jump builds what's around where
    /// it goes in the same frame, and works out where that is from the rows' real places.
    fn slip(&self, at: ScrollPos) -> f32 {
        if at.source == ScrollSource::Programmatic {
            return 0.0;
        }
        let Some((runs, total)) = self.built() else { return 0.0 };
        let at = self.at(at, total);
        let (from, to) = (at.top.max(0.0), (at.top + at.height).min(total));
        let by = |&(top, bottom): &(f32, f32)| {
            let (least, most) = (to - bottom, from - top);
            (least <= most + 1.0).then(|| 0.0f32.max(least).min(most.max(least)))
        };
        let nearest = runs.iter().filter_map(by).min_by(|a, b| a.abs().total_cmp(&b.abs()));
        nearest.filter(|by| by.abs() > 1.0).unwrap_or(0.0)
    }

    /// It scrolled, or what's in it changed height. True when other rows should be built now.
    fn scrolled(&mut self, at: ScrollPos, scale: f32) -> bool {
        if self.aimed.is_none() || !matches!(at.source, ScrollSource::Programmatic | ScrollSource::None) {
            self.aim = None;
        }
        if self.scale != scale {
            let first = self.scale == 0.0;
            self.scale = scale;
            if !first {
                self.known.clear();
                return true;
            }
        }
        let Some((runs, total)) = self.built() else { return false };
        let at = self.at(at, total);
        self.at = Some(at);
        if self.aimed.is_some_and(|i| self.on_screen(i, at)) {
            self.aim = None;
        }
        // Before the screen gets to the end of what's built.
        let from = (at.top - at.height / 2.0).max(0.0);
        let to = (at.top + at.height * 1.5).min(total);
        from < to && !runs.iter().any(|&(top, bottom)| top <= from + 1.0 && bottom >= to - 1.0)
    }
}
