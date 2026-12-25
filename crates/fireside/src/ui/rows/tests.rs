//! The lists with only the near rows built against the same ones with every row built: what's on
//! screen has to be the same, whatever happens to them.

use fireside_core::dm::{DmEvent, DmMessage};
use fireside_core::{Event, ServerEvent};
use fireside_proto::{Reaction, ServerMsg, TextMessage};
use rune::{Env, Key, KeyEvent, Mods, Runtime};

use super::super::emoji_picker::COMPOSER;
use super::*;
use crate::replies::{CHAT_SCROLL, DM_SCROLL};

const WINDOW: (f32, f32) = (1240.0, 780.0);
const NEAR: usize = 0;
const ALL: usize = 1;

/// The same app twice, with the near rows built and with all of them.
struct Twins {
    apps: [Runtime<State>; 2],
    area: &'static str,
    /// What the keys of its rows start with.
    row: &'static str,
}

/// An element on screen: its key and place.
type Seen = (String, [f32; 4]);

impl Twins {
    fn new(area: &'static str, row: &'static str, scene: fn(&mut State)) -> Self {
        let app = |all| {
            let mut s = crate::offline_state();
            crate::ensure_image_cache(&mut s);
            scene(&mut s);
            s.rows.all.set(all);
            Runtime::new(s, crate::ui::view, WINDOW, Env::new(true, 1.0))
        };
        let mut twins = Twins { apps: [app(false), app(true)], area, row };
        twins.same("opened");
        twins
    }

    fn chat() -> Self {
        Twins::new(CHAT_SCROLL, "msg-", |s| {
            crate::demo(s);
            s.select_text_channel(1);
            let messages = (1..=240).map(message).collect();
            s.apply(says(ServerMsg::History { channel: 1, messages }));
        })
    }

    fn both(&mut self, mut change: impl FnMut(&mut Runtime<State>)) {
        self.apps.iter_mut().for_each(&mut change);
    }

    fn apply(&mut self, msg: ServerMsg) {
        self.both(|rt| rt.update(|s, _| s.apply(says(msg.clone()))));
    }

    /// Draws one, and says whether anything still moves.
    fn frame(&mut self) -> bool {
        let mut moving = false;
        self.both(|rt| moving |= rt.frame(1.0 / 60.0));
        moving
    }

    /// The rows on screen, and what in them has a key.
    fn seen(&self, app: usize) -> Vec<Seen> {
        let all = self.apps[app].elements();
        let Some(area) = all.iter().find(|e| e.key.as_deref() == Some(self.area)).map(|e| e.rect) else {
            return Vec::new();
        };
        let shown =
            all.iter().filter(|e| !e.exiting && e.rect[1] < area[1] + area[3] && e.rect[1] + e.rect[3] > area[1]);
        shown.filter_map(|e| Some((e.key.clone().filter(|k| k.starts_with(self.row))?, e.rect))).collect()
    }

    /// The parts of the list's place on screen with nothing in them, together.
    fn blank(&self, app: usize) -> f32 {
        let all = self.apps[app].elements();
        let area = all.iter().find(|e| e.key.as_deref() == Some(self.area)).unwrap().rect;
        let (mut at, mut blank) = (area[1], 0.0);
        // Between rows there's never more than 12.
        let mut gap = |from: f32, to: f32| blank += (to - from - 12.0).max(0.0);
        for (_, [_, y, _, h]) in self.seen(app) {
            gap(at, y);
            at = at.max(y + h);
        }
        gap(at, area[1] + area[3]);
        blank
    }

    fn compare(&self, what: &str, frame: impl std::fmt::Display) {
        let (near, all) = (self.seen(NEAR), self.seen(ALL));
        let keys = |seen: &[Seen]| seen.iter().map(|(k, r)| format!("{k} {r:.0?}")).collect::<Vec<_>>();
        assert_eq!(near.len(), all.len(), "{what}, frame {frame}: {:#?} != {:#?}", keys(&near), keys(&all));
        for ((a, at), (b, there)) in near.iter().zip(&all) {
            let apart = at.iter().zip(there).any(|(a, b)| (a - b).abs() > 0.1);
            assert!(a == b && !apart, "{what}, frame {frame}: {a} {at:?} != {b} {there:?}");
        }
        let of = |app: usize| {
            let rt = &self.apps[app];
            let focus = rt.elements().into_iter().find(|e| e.focused).map(|e| (e.path, e.rect.map(f32::round)));
            (rt.scroll_pinned(self.area), rt.selected_text(), focus, rt.state.hovered_message)
        };
        assert_eq!(of(NEAR), of(ALL), "{what}, frame {frame}");
    }

    /// Every frame from now on is the same, until nothing moves.
    fn same(&mut self, what: &str) {
        self.same_after(what, 0);
    }

    /// The same once `late` frames have gone by, and never blank before that.
    fn same_after(&mut self, what: &str, late: usize) {
        self.follow(what, late, 0.0);
    }

    /// The same once nothing moves, and until then never blanker than with every row built, by more
    /// than `spare`. Rune slides rows that were there to their new places, but not ones just built.
    fn settles(&mut self, what: &str, spare: f32) {
        self.follow(what, usize::MAX, spare);
    }

    fn follow(&mut self, what: &str, late: usize, spare: f32) {
        for frame in 0..90 {
            let moving = self.frame();
            if frame < late {
                let (near, all) = (self.blank(NEAR), self.blank(ALL));
                assert!(near < all + 30.0 + spare, "{what}, frame {frame}: {near} blank instead of {all}");
            } else {
                self.compare(what, frame);
            }
            if !moving && frame >= 3 && (late == usize::MAX || frame > late + 2) {
                break;
            }
        }
        self.compare(what, "at rest");
    }

    /// Down for positive `by`.
    fn wheel(&mut self, x: f32, by: f32) {
        self.both(|rt| rt.wheel(x, 300.0, by));
        self.same_after(&format!("wheel {by}"), 2);
    }

    fn key(&mut self, key: Key, mods: Mods) {
        self.both(|rt| rt.key(KeyEvent { key: key.clone(), mods }));
    }

    fn jump(&mut self, to: i64) {
        self.both(|rt| rt.update(|s, tx| s.jump_to(1, to, tx)));
        self.keep_highlight();
        self.same(&format!("jump to {to}"));
    }

    /// Doesn't let the highlight from a jump run out, which goes by the real time: that builds the
    /// view again, wherever the glide has got to by then.
    fn keep_highlight(&mut self) {
        self.both(|rt| rt.update(|s, _| s.replies.flash.as_mut().unwrap().1 = i64::MAX));
    }

    /// How many rows are built, of how many when all of them are.
    fn built(&mut self) -> (usize, usize) {
        self.both(|rt| rt.invalidate());
        self.frame();
        let rows = |rt: &Runtime<State>| {
            rt.elements().iter().filter(|e| e.key.as_deref().is_some_and(|k| is_row(k, self.row))).count()
        };
        (rows(&self.apps[NEAR]), rows(&self.apps[ALL]))
    }
}

fn is_row(key: &str, row: &str) -> bool {
    key.strip_prefix(row).is_some_and(|id| !id.contains('/'))
}

fn says(msg: ServerMsg) -> Event {
    Event::Server { server: 1, event: ServerEvent::Message(msg) }
}

fn message(id: i64) -> TextMessage {
    let body = match id.rem_euclid(9) {
        0 => "Yes, see https://example.com/notes for the list.\n> are you sure\nQuite".to_owned(),
        1 => "```rust\nfn main() {}\n```\nthat prints what you'd **expect**".to_owned(),
        2 => format!("This one is long enough to go over more than a single line of the chat. {}", "Word. ".repeat(30)),
        _ => format!("message {id}"),
    };
    let author = ["Moss", "Juniper", "Wren"][(id.rem_euclid(17) % 3) as usize];
    crate::chat_message(id, author, 1_790_000_000 + id * 45, &body, None)
}

fn tall(id: i64) -> TextMessage {
    let body = (0..60).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
    TextMessage { body, ..message(id) }
}

fn edited(m: TextMessage) -> ServerMsg {
    ServerMsg::MessageEdited(TextMessage { edited_at: Some(1), ..m })
}

fn older(rt: &mut Runtime<State>, first: i64) {
    rt.update(|s, tx| {
        let list = s.servers[0].messages.get_mut(&1).unwrap();
        let before = list[0].id;
        list.splice(0..0, (first..before).map(message));
        s.rows.aim(CHAT_SCROLL, crate::replies::row_key(before));
        tx.scroll_center_in(CHAT_SCROLL, crate::replies::row_key(before));
    });
}

#[test]
fn few_rows_are_built() {
    let mut t = Twins::chat();
    let (near, all) = t.built();
    assert!(all >= 240 && near < 80, "{near} of {all}");
    t.jump(100);
    let (near, _) = t.built();
    assert!(near < 80, "{near}");
}

#[test]
fn stays_at_the_bottom() {
    let mut t = Twins::chat();
    t.apply(ServerMsg::Text(message(1001)));
    t.settles("one arrives", 0.0);
    t.apply(ServerMsg::Text(tall(1002)));
    t.settles("a tall one arrives", 0.0);
    t.apply(ServerMsg::Text(message(1003)));
    t.settles("one after it", 0.0);
    t.apply(ServerMsg::MessageDeleted { channel: 1, message: 1002 });
    t.settles("the tall one is deleted", 0.0);
    t.apply(edited(tall(1001)));
    t.settles("one grows", 0.0);
    for size in [(1000.0, 600.0), (700.0, 900.0), WINDOW] {
        t.both(|rt| rt.set_viewport(size, 1.0));
        t.settles("resized", 0.0);
    }
    t.both(|rt| rt.set_viewport(WINDOW, 1.5));
    t.settles("moved to another display", 0.0);
}

#[test]
fn keeps_its_place_further_back() {
    let mut t = Twins::chat();
    t.wheel(700.0, -4000.0);
    t.apply(ServerMsg::Text(message(1001)));
    t.settles("one arrives", 0.0);
    t.apply(ServerMsg::MessageDeleted { channel: 1, message: 40 });
    t.settles("one above is deleted", 0.0);
    t.apply(edited(tall(41)));
    t.settles("one above grows", 0.0);
    t.apply(ServerMsg::MessageDeleted { channel: 1, message: 41 });
    t.settles("the tall one goes", 0.0);
    t.both(|rt| rt.set_viewport((900.0, 600.0), 1.0));
    t.settles("smaller", 0.0);
    t.both(|rt| rt.set_viewport(WINDOW, 1.0));
    t.settles("back to size", 0.0);
    // Older pages arrive above, and what was on top stays in the middle of the screen.
    for first in [-99, -199] {
        t.both(|rt| older(rt, first));
        t.settles("older messages", 0.0);
    }
}

/// The view is built again just as a jump lands: the highlight from the last one runs out.
#[test]
fn a_redraw_during_a_jump_changes_nothing() {
    let mut t = Twins::chat();
    let mut first = 1;
    for to in [100, 20, 230, 3] {
        t.jump(to);
        t.both(|rt| rt.update(|s, _| s.replies.flash.as_mut().unwrap().1 = crate::slow_mode::now_ms() + 150));
        t.settles("highlighted", 0.0);
        first -= 20;
        t.both(|rt| older(rt, first));
        std::thread::sleep(std::time::Duration::from_millis(200));
        t.settles(&format!("older messages as the highlight on {to} runs out"), 0.0);
    }
}

#[test]
fn jumps_land_in_the_first_frame() {
    let mut t = Twins::chat();
    for to in [100, 101, 1, 240, 30, 239, 120] {
        t.jump(to);
    }
    // Then the scroll bar's and the keyboard's.
    for by in [-1e6, 1e6, -3000.0, -200.0, -900.0, 5000.0] {
        t.wheel(700.0, by);
    }
    // Another channel, or page, and back.
    let elsewhere: [fn(&mut State); 2] = [|s| s.select_text_channel(2), |s| s.open_add()];
    let back: [fn(&mut State); 2] = [|s| s.select_text_channel(1), |s| s.select(0)];
    let trips = elsewhere.into_iter().zip(back);
    for (from, (away, back)) in [50, 50, 200, 200].into_iter().zip(trips.clone().chain(trips)) {
        t.jump(from);
        t.both(|rt| rt.update(|s, _| away(s)));
        t.frame();
        t.frame();
        t.both(|rt| rt.update(|s, _| back(s)));
        t.settles(&format!("away from {from} and back"), 0.0);
    }
    // From the top, and from the bottom.
    for by in [-1e6, 1e6] {
        t.wheel(700.0, by);
        t.both(|rt| rt.update(|s, _| s.open_add()));
        t.frame();
        t.both(|rt| rt.update(|s, _| s.select(0)));
        t.settles("another page and back", 0.0);
    }
    // A channel with nothing in it leaves you at the top of the next one.
    t.jump(100);
    t.both(|rt| {
        rt.update(|s, _| {
            s.servers[0].messages.insert(2, Vec::new());
            s.select_text_channel(2);
        });
    });
    t.frame();
    t.frame();
    t.both(|rt| rt.update(|s, _| s.select_text_channel(1)));
    t.settles("back from an empty channel", 0.0);
}

#[test]
fn tab_reaches_every_link() {
    let mut t = Twins::chat();
    for shift in [true, false] {
        t.both(|rt| rt.click(COMPOSER));
        t.same("in the message box");
        for n in 0..15 {
            t.key(Key::Tab, Mods { shift, ..Mods::default() });
            t.same_after(&format!("tab {n}, shift {shift}"), 3);
        }
    }
    // The focus stays where it is while scrolled away.
    t.wheel(700.0, 3000.0);
    t.wheel(700.0, -9000.0);
    t.key(Key::Tab, Mods::default());
    t.same_after("tab after scrolling away", 3);
}

#[test]
fn selected_text_stays_selected() {
    let mut t = Twins::chat();
    t.jump(101);
    let (_, [x, y, _, h]) = t.seen(ALL).into_iter().find(|(k, _)| k == "msg-101").unwrap();
    let (x, y) = (x + 60.0, y + h - 14.0);
    t.both(|rt| {
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
    });
    t.same("pressed");
    t.both(|rt| rt.pointer_move(x + 60.0, y));
    t.same("dragged");
    t.both(|rt| rt.pointer_up(x + 60.0, y));
    t.same("let go");
    assert!(t.apps[NEAR].selected_text().is_some_and(|s| !s.is_empty()));
    t.wheel(700.0, 1e6);
    t.apply(ServerMsg::Text(message(1001)));
    t.settles("one arrives", 0.0);
    t.apply(ServerMsg::MessageDeleted { channel: 1, message: 100 });
    t.settles("the one above goes", 0.0);
    assert!(t.apps[NEAR].selected_text().is_some_and(|s| !s.is_empty()));
}

#[test]
fn an_edit_far_away_keeps_the_focus() {
    let mut t = Twins::chat();
    t.both(|rt| {
        let me = rt.state.servers[0].me().unwrap().uid.clone();
        rt.update(|s, _| s.apply(says(edited(TextMessage { author_uid: me.clone(), ..message(31) }))));
    });
    t.same("one is yours");
    t.both(|rt| rt.update(|s, tx| s.start_editing(1, 31, tx)));
    t.same_after("editing", 1);
    t.key(Key::Text("x".into()), Mods::default());
    t.wheel(700.0, 1e6);
    t.key(Key::Text("y".into()), Mods::default());
    t.same_after("typed while out of sight", 2);
    let text = |app: usize| t.apps[app].state.edit.field.text.clone();
    assert!(text(NEAR).contains("xy") && text(NEAR) == text(ALL), "{:?}", text(NEAR));
    t.key(Key::Escape, Mods::default());
    t.same_after("done", 2);
}

/// Everything at random, always from the same seeds.
#[test]
fn the_same_whatever_happens() {
    for seed in 1..=2u64 {
        let mut rng = seed * 0x9E37_79B9;
        let mut below = |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % n) as i64
        };
        let mut t = Twins::chat();
        let mut next = 1000;
        for step in 0..15 {
            let some = 1 + below(240);
            let what = below(10);
            next += 1;
            match what {
                0 | 1 => t.apply(ServerMsg::Text(if below(4) == 0 { tall(next) } else { message(next) })),
                2 => t.apply(ServerMsg::MessageDeleted { channel: 1, message: some }),
                3 => t.apply(edited(if below(2) == 0 { tall(some) } else { message(some) })),
                4 => {
                    let reactions = vec![Reaction { emoji: "👍".into(), count: 1, uids: vec!["them".into()] }];
                    t.both(|rt| {
                        rt.update(|s, _| {
                            let list = s.servers[0].messages.get_mut(&1).unwrap();
                            if let Some(m) = list.iter_mut().find(|m| m.id == some) {
                                m.reactions.clone_from(&reactions);
                            }
                        });
                    });
                }
                5 => {
                    let size = (800.0 + below(600) as f32, 500.0 + below(500) as f32);
                    t.both(|rt| rt.set_viewport(size, 1.0));
                }
                6 | 7 => {
                    let by = below(6000) as f32 - 3500.0;
                    t.both(|rt| rt.wheel(500.0, 300.0, by));
                }
                8 => {
                    t.both(|rt| rt.update(|s, tx| s.jump_to(1, some, tx)));
                    t.keep_highlight();
                }
                _ => {
                    let first = t.apps[NEAR].state.servers[0].messages[&1][0].id;
                    t.both(|rt| older(rt, first - 20));
                }
            }
            // One further up that grows by half a screen leaves part of a frame blank: its new
            // height isn't known until it's drawn.
            t.settles(&format!("seed {seed}, step {step}, {what} on {some}"), if what == 3 { 100.0 } else { 0.0 });
        }
    }
}

#[test]
fn direct_messages() {
    let dm = |n: u8, body: &str| DmMessage {
        id: [n; 16],
        outgoing: n.is_multiple_of(3),
        sent_at: 1_790_000_000 + i64::from(n) * 45,
        body: body.into(),
        stored_on: vec![1],
        reply: None,
        attachments: vec![],
        files_on: vec![],
    };
    let mut t = Twins::new(DM_SCROLL, "dms/msg-", |s| {
        crate::dms(s);
    });
    let add = |t: &mut Twins, new: Vec<DmMessage>| {
        t.both(|rt| {
            rt.update(|s, _| {
                let mut c = s.dms.current().cloned().unwrap();
                c.messages.extend(new.clone());
                s.apply(Event::Dm(DmEvent::Conversation(Box::new(c))));
            });
        });
    };
    add(&mut t, (50..200).map(|n| dm(n, &format!("message {n}{}", " and more".repeat((n % 40).into())))).collect());
    t.settles("a long conversation", 0.0);
    let (near, all) = t.built();
    assert!(all >= 150 && near < 80, "{near} of {all}");
    add(&mut t, vec![dm(201, &"tall\n".repeat(60))]);
    t.settles("a tall one arrives", 0.0);
    t.wheel(700.0, -3000.0);
    add(&mut t, vec![dm(202, "hi")]);
    t.settles("one arrives further down", 0.0);
    for to in [60, 202, 130, 50] {
        t.both(|rt| rt.update(|s, tx| s.dm_jump_to([to; 16], tx)));
        t.keep_highlight();
        t.same("jump");
    }
    t.wheel(700.0, 1e6);
}

#[test]
fn the_member_list() {
    let mut t = Twins::new("members", "member", |s| {
        crate::members(s);
        let person = s.servers[0].users[1].clone();
        for n in 0..150 {
            let user = fireside_proto::UserInfo {
                session: 1000 + n,
                uid: format!("person-{n}"),
                nickname: format!("Person {n}"),
                ..person.clone()
            };
            s.apply(says(ServerMsg::UserJoined(user)));
        }
    });
    let (near, all) = t.built();
    assert!(all >= 150 && near < 80, "{near} of {all}");
    t.wheel(1100.0, 3000.0);
    t.apply(ServerMsg::UserLeft { session: 1003 });
    t.settles("someone above leaves", 0.0);
    t.wheel(1100.0, 1e6);
    for what in ["folded", "shown"] {
        t.both(|rt| rt.update(|s, _| s.toggle_offline_members()));
        t.settles(what, 0.0);
    }
    t.both(|rt| rt.set_viewport((1000.0, 600.0), 1.0));
    t.settles("smaller window", 0.0);
    t.wheel(900.0, -1e6);
}

/// What a redraw of a long chat and a jump in it cost, with the near rows built and with every row:
/// `cargo test --release -p fireside --bins -- --ignored --nocapture redraw_time`.
#[test]
#[ignore = "timing"]
fn redraw_time() {
    while rune::thread_cpu_ns().is_none() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let mut twins = Twins::new(CHAT_SCROLL, "msg-", |s| {
        crate::demo(s);
        s.select_text_channel(1);
        s.apply(says(ServerMsg::History { channel: 1, messages: (1..=2000).map(message).collect() }));
    });
    for (app, what) in [(NEAR, "near rows"), (ALL, "every row")] {
        let mut took: Vec<f64> = (0..15)
            .map(|_| {
                let start = rune::thread_cpu_ns().unwrap();
                twins.apps[app].invalidate();
                twins.apps[app].frame(1.0 / 60.0);
                (rune::thread_cpu_ns().unwrap() - start) / 1e6
            })
            .collect();
        took.sort_by(f64::total_cmp);
        println!("2,000 messages, {what}: {:.2} ms", took[took.len() / 2]);
        // Every frame of each jump, until it's there.
        let (mut worst, mut whole) = (Vec::new(), Vec::new());
        for to in [1000, 200, 1800, 100, 1500, 700, 1999] {
            twins.apps[app].update(|s, tx| s.jump_to(1, to, tx));
            let mut frames = Vec::new();
            while frames.len() < 90 {
                let start = rune::thread_cpu_ns().unwrap();
                let moving = twins.apps[app].frame(1.0 / 60.0);
                frames.push((rune::thread_cpu_ns().unwrap() - start) / 1e6);
                if !moving {
                    break;
                }
            }
            worst.push(frames.iter().copied().fold(0.0, f64::max));
            whole.push(frames.iter().sum());
        }
        for (which, mut took) in [("longest frame", worst), ("all frames", whole)] {
            took.sort_by(f64::total_cmp);
            println!("a jump, {what}, {which}: {:.2} ms", took[took.len() / 2]);
        }
    }
}
