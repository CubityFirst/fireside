//! Scheduled messages: the "Send later" menu by the composer, the list of what's waiting above
//! it, and reading times people type ("tomorrow 9am", "fri 17:30", "in 2h") in local time.
//!
//! The server keeps the messages and posts them (see `fireside_proto::scheduled`), so they go
//! out whether or not this app is running then.

use fireside_proto::scheduled::{MAX_SCHEDULE_AHEAD_SECS, SCHEDULE_GRACE_SECS};
use fireside_proto::{ChannelId, ClientMsg, ScheduledId, ScheduledText};
use jiff::civil::{Date, Weekday};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, ToSpan, Zoned};
use rune::{TextEdit, Tx};

use crate::state::{Server, State, Status};
use crate::ui::emoji_picker::COMPOSER;

/// The protocol version that added scheduled messages; older servers don't get the button.
pub const SINCE: u32 = 18;

/// Key of the custom time field in the menu.
pub const CUSTOM_FIELD: &str = "send-later/custom";
/// The hour a day without a time means ("tomorrow", "monday").
const MORNING: i8 = 9;
/// The hour "tonight" means.
const EVENING: i8 = 20;
/// The hour before which it's still last night.
const NIGHT_END: i8 = 5;

#[derive(Default)]
pub struct ScheduleUi {
    /// The open "Send later" menu.
    pub menu: Option<SendLater>,
    /// The list above the composer is expanded.
    pub list_open: bool,
}

pub struct SendLater {
    /// The server it was opened on, and the channel the message is for. It closes once the message
    /// box writes elsewhere.
    pub server: u64,
    pub channel: ChannelId,
    pub custom: TextEdit,
}

/// One quick choice in the menu.
pub struct Preset {
    pub label: &'static str,
    pub at: Zoned,
}

/// What the custom time field holds.
#[derive(Debug, Clone, PartialEq)]
pub enum Custom {
    Empty,
    Unreadable,
    Past,
    TooFar,
    At(Zoned),
}

pub fn now() -> Zoned {
    Zoned::now()
}

/// A Unix time in this computer's time zone.
pub fn local(unix: i64) -> Zoned {
    Timestamp::from_second(unix).unwrap_or(Timestamp::UNIX_EPOCH).to_zoned(TimeZone::system())
}

pub fn presets(now: &Zoned) -> Vec<Preset> {
    let mut out = Vec::new();
    let mut add = |label, at: Option<Zoned>| out.extend(at.map(|at| Preset { label, at }));
    add("In 30 minutes", now.checked_add(30.minutes()).ok());
    add("In 1 hour", now.checked_add(1.hour()).ok());
    add("In 3 hours", now.checked_add(3.hours()).ok());
    let tomorrow = now.date().tomorrow().ok();
    add("Tomorrow morning", tomorrow.and_then(|d| at(d, (MORNING, 0), now.time_zone())));
    // The coming Monday (next week's, on a Monday), unless that's tomorrow anyway.
    if tomorrow.is_some_and(|d| d.weekday() != Weekday::Monday) {
        let monday = tomorrow.and_then(|d| next_weekday(d, Weekday::Monday));
        add("Monday morning", monday.and_then(|d| at(d, (MORNING, 0), now.time_zone())));
    }
    out
}

/// Reads the custom time field against `now`.
pub fn custom(input: &str, now: &Zoned) -> Custom {
    if input.trim().is_empty() {
        return Custom::Empty;
    }
    let Some(at) = parse(input, now) else { return Custom::Unreadable };
    let (secs, now_secs) = (at.timestamp().as_second(), now.timestamp().as_second());
    if secs < now_secs - SCHEDULE_GRACE_SECS {
        Custom::Past
    } else if secs > now_secs + MAX_SCHEDULE_AHEAD_SECS {
        Custom::TooFar
    } else {
        Custom::At(at)
    }
}

/// "today at 18:30", "tomorrow at 09:00", "Wednesday at 09:00", "Thu 24 Dec at 18:00", or with the
/// year when it isn't this one.
pub fn describe(at: &Zoned, now: &Zoned) -> String {
    let time = at.strftime("%H:%M");
    let day = match days_between(now.date(), at.date()) {
        0 => "today".to_owned(),
        1 => "tomorrow".to_owned(),
        2..=6 => at.strftime("%A").to_string(),
        _ if at.year() == now.year() => at.strftime("%a %-d %b").to_string(),
        _ => at.strftime("%-d %b %Y").to_string(),
    };
    format!("{day} at {time}")
}

/// [`describe`] with a capital first letter, to start a line.
pub fn describe_capitalized(at: &Zoned, now: &Zoned) -> String {
    let text = describe(at, now);
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

fn days_between(from: Date, to: Date) -> i64 {
    from.until(to).map(|s| i64::from(s.get_days())).unwrap_or(0)
}

fn at(date: Date, (hour, minute): (i8, i8), tz: &TimeZone) -> Option<Zoned> {
    date.at(hour, minute, 0, 0).to_zoned(tz.clone()).ok()
}

/// The next `weekday` on or after `from`.
fn next_weekday(from: Date, weekday: Weekday) -> Option<Date> {
    let ahead = (weekday.to_monday_zero_offset() - from.weekday().to_monday_zero_offset()).rem_euclid(7);
    from.checked_add(i64::from(ahead).days()).ok()
}

/// How a day without a full date moves forward when the time it names has passed.
#[derive(Clone, Copy)]
enum Roll {
    /// An exact date: stays (and is refused as past).
    None,
    /// Only a time: tomorrow.
    Day,
    /// A weekday: the same one next week.
    Week,
    /// A date without a year: next year.
    Year,
}

/// Reads a time typed in the menu: `18:30`, `6pm`, `6:30 pm`, `noon`, `tomorrow 9am`,
/// `fri 17:00`, `24 dec 18:00`, `2026-12-24 18:00`, `tonight 8`, or `in 2h`, `in 1h 30m`, `in 3
/// days`. A time alone is the next time it comes round; a day alone is 09:00, and `tonight` 20:00.
pub fn parse(input: &str, now: &Zoned) -> Option<Zoned> {
    let text = input.trim().to_lowercase();
    if let Some(span) = parse_in(&text) {
        return now.checked_add(span).ok();
    }
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !matches!(*w, "" | "at" | "on" | "next" | "this"))
        .collect();
    if words.is_empty() {
        return None;
    }
    let (mut day, mut time) = (None, None);
    let mut i = 0;
    while i < words.len() {
        if day.is_none()
            && let Some((d, used)) = parse_day(&words[i..], now.date())
        {
            day = Some(d);
            i += used;
        } else if time.is_none()
            && let Some((hour, minute, bare, used)) = parse_time(words[i], words.get(i + 1).copied())
        {
            time = Some(((hour, minute), bare));
            i += used;
        } else {
            return None;
        }
    }
    let (date, mut roll) = day.unwrap_or((now.date(), Roll::Day));
    let tonight = words.contains(&"tonight");
    let ((mut hour, minute), bare) = time.unwrap_or(((if tonight { EVENING } else { MORNING }, 0), false));
    if tonight {
        match hour {
            12 if bare => hour = 0,
            NIGHT_END..12 if bare => hour += 12,
            _ => {}
        }
        // After midnight is still tonight.
        if hour < NIGHT_END {
            roll = Roll::Day;
        }
    }
    let mut result = at(date, (hour, minute), now.time_zone())?;
    if result <= *now {
        let step: Span = match roll {
            Roll::None => return Some(result),
            Roll::Day => 1.day(),
            Roll::Week => 7.days(),
            Roll::Year => 1.year(),
        };
        result = at(date.checked_add(step).ok()?, (hour, minute), now.time_zone())?;
    }
    Some(result)
}

/// `in 2h`, `in 1 hour 30 minutes`, `45m`, `in a day`: a length of time from now.
fn parse_in(text: &str) -> Option<Span> {
    let rest = text.strip_prefix("in ").unwrap_or(text);
    // Runs of digits and runs of letters; spaces and commas only separate them.
    let mut tokens: Vec<String> = Vec::new();
    let mut last_digit: Option<bool> = None;
    for c in rest.chars() {
        let digit = if c.is_ascii_digit() {
            true
        } else if c.is_alphabetic() {
            false
        } else if c.is_whitespace() || c == ',' {
            last_digit = None;
            continue;
        } else {
            return None;
        };
        match tokens.last_mut() {
            Some(t) if last_digit == Some(digit) => t.push(c),
            _ => tokens.push(c.to_string()),
        }
        last_digit = Some(digit);
    }
    let mut tokens = tokens.iter().map(String::as_str).filter(|t| *t != "and");
    let mut minutes: i64 = 0;
    let mut any = false;
    while let Some(count) = tokens.next() {
        let n: i64 = if matches!(count, "a" | "an") { 1 } else { count.parse().ok()? };
        let per = match tokens.next()? {
            "m" | "min" | "mins" | "minute" | "minutes" => 1,
            "h" | "hr" | "hrs" | "hour" | "hours" => 60,
            "d" | "day" | "days" => 24 * 60,
            "w" | "wk" | "wks" | "week" | "weeks" => 7 * 24 * 60,
            _ => return None,
        };
        minutes = minutes.checked_add(n.checked_mul(per)?)?;
        any = true;
    }
    // Far past anything the server takes, but small enough for a span.
    (any && minutes <= 366 * 24 * 60).then(|| minutes.minutes())
}

/// `9`, `09:30`, `21:30`, `9pm`, `9:30am`, `9 pm`, `noon`, `midnight`, whether it's only numbers, and
/// how many words it took.
fn parse_time(word: &str, next: Option<&str>) -> Option<(i8, i8, bool, usize)> {
    match word {
        "noon" | "midday" => return Some((12, 0, false, 1)),
        "midnight" => return Some((0, 0, false, 1)),
        _ => {}
    }
    let (mut core, mut pm, mut used) = (word, None, 1);
    for (suffix, is_pm) in [("am", false), ("pm", true), ("a", false), ("p", true)] {
        if let Some(rest) = word.strip_suffix(suffix) {
            (core, pm) = (rest, Some(is_pm));
            break;
        }
    }
    if pm.is_none() {
        match next {
            Some("am") => (pm, used) = (Some(false), 2),
            Some("pm") => (pm, used) = (Some(true), 2),
            _ => {}
        }
    }
    let number = |s: &str, max_len| {
        (!s.is_empty() && s.len() <= max_len && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<i8>().ok())?
    };
    let (hour, minute) = match core.split_once([':', '.']) {
        Some((h, m)) if m.len() == 2 => (number(h, 2)?, number(m, 2)?),
        Some(_) => return None,
        None => (number(core, 2)?, 0),
    };
    if minute > 59 {
        return None;
    }
    let hour = match pm {
        Some(pm) if (1..=12).contains(&hour) => hour % 12 + if pm { 12 } else { 0 },
        Some(_) => return None,
        None if hour <= 23 => hour,
        None => return None,
    };
    Some((hour, minute, pm.is_none(), used))
}

/// `today`, `tonight`, `tomorrow`, a weekday, `2026-12-24`, `24 dec`, `dec 24th`, and how many words it took.
fn parse_day(words: &[&str], today: Date) -> Option<((Date, Roll), usize)> {
    let first = *words.first()?;
    match first {
        "today" | "tonight" => return Some(((today, Roll::None), 1)),
        "tomorrow" | "tmr" | "tmrw" | "tomorow" => return Some(((today.tomorrow().ok()?, Roll::None), 1)),
        _ => {}
    }
    if let Some(weekday) = weekday(first) {
        return Some(((next_weekday(today, weekday)?, Roll::Week), 1));
    }
    if first.len() == 10
        && let Ok(date) = first.parse::<Date>()
    {
        return Some(((date, Roll::None), 1));
    }
    let second = *words.get(1)?;
    let (day, month) = match (day_of_month(first), month(second)) {
        (Some(d), Some(m)) => (d, m),
        _ => (day_of_month(second)?, month(first)?),
    };
    let date = Date::new(today.year(), month, day).ok()?;
    Some(((date, Roll::Year), 2))
}

fn weekday(word: &str) -> Option<Weekday> {
    Some(match word {
        "mon" | "monday" => Weekday::Monday,
        "tue" | "tues" | "tuesday" => Weekday::Tuesday,
        "wed" | "weds" | "wednesday" => Weekday::Wednesday,
        "thu" | "thur" | "thurs" | "thursday" => Weekday::Thursday,
        "fri" | "friday" => Weekday::Friday,
        "sat" | "saturday" => Weekday::Saturday,
        "sun" | "sunday" => Weekday::Sunday,
        _ => return None,
    })
}

fn month(word: &str) -> Option<i8> {
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let word = word.trim_end_matches('.');
    if word.len() < 3 {
        return None;
    }
    let found = MONTHS.iter().position(|m| m.starts_with(word)).or_else(|| (word == "sept").then_some(8))?;
    Some(found as i8 + 1)
}

fn day_of_month(word: &str) -> Option<i8> {
    let digits = ["st", "nd", "rd", "th"].iter().find_map(|s| word.strip_suffix(s)).unwrap_or(word);
    let day: i8 = digits.parse().ok()?;
    (1..=31).contains(&day).then_some(day)
}

impl Server {
    /// Your scheduled messages to show in `channel`: those for it, and failed ones whose channel
    /// is gone (they have nowhere else to show).
    pub fn scheduled_in(&self, channel: ChannelId) -> Vec<&ScheduledText> {
        self.scheduled
            .iter()
            .filter(|m| m.channel == channel || (m.failed.is_some() && self.channel(m.channel).is_none()))
            .collect()
    }
}

impl State {
    pub fn toggle_send_later(&mut self, tx: &mut Tx) {
        let Some((server, channel)) = self.writing_in() else { return };
        if self.schedule.menu.is_some() {
            return self.close_send_later(tx);
        }
        self.chat.picker = None;
        if self.gifs.picker.is_some() {
            self.close_gif_picker(tx);
        }
        self.schedule.menu = Some(SendLater { server, channel, custom: TextEdit::new("") });
        tx.focus_when_shown(CUSTOM_FIELD, false);
    }

    pub fn close_send_later(&mut self, tx: &mut Tx) {
        self.schedule.menu = None;
        tx.focus(COMPOSER, false);
    }

    /// The menu, if it's open for the channel you're looking at.
    pub fn send_later_menu(&self) -> Option<&SendLater> {
        self.schedule.menu.as_ref().filter(|m| self.writes_to(m.server, m.channel))
    }

    /// Schedules the draft for `at` (Unix seconds) and closes the menu. Only in the channel the
    /// menu was opened in, and while you may write there.
    pub fn schedule_draft(&mut self, at: i64, tx: &mut Tx) {
        let here = self.send_later_menu().is_some() && self.can_schedule();
        self.schedule.menu = None;
        if here {
            self.submit_draft(Some(at));
        }
        tx.focus(COMPOSER, false);
    }

    /// Return in the custom time field: schedules if it reads as a time that's allowed.
    pub fn schedule_custom(&mut self, tx: &mut Tx) {
        let Some(menu) = &self.schedule.menu else { return };
        if self.draft.text.trim().is_empty() || !self.can_schedule() {
            return;
        }
        if let Custom::At(at) = custom(&menu.custom.text, &now()) {
            self.schedule_draft(at.timestamp().as_second(), tx);
        }
    }

    pub fn cancel_scheduled(&mut self, id: ScheduledId) {
        self.send(ClientMsg::CancelScheduled { id });
    }

    /// Takes a scheduled message back into the composer to change it: it's cancelled, and its
    /// text becomes the draft. Only into an empty composer, so nothing you're writing is lost.
    pub fn edit_scheduled(&mut self, id: ScheduledId, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let Some(m) = server.scheduled.iter().find(|m| m.id == id) else { return };
        let mut draft = server.links().field(&m.body);
        if !self.draft.text.trim().is_empty() {
            if let Some(server) = self.current_mut() {
                server.notice = Some("Send or clear the message you're writing first, then edit this one.".into());
            }
            return;
        }
        self.send(ClientMsg::CancelScheduled { id });
        draft.set_caret(draft.text.len());
        self.draft = draft;
        tx.focus(COMPOSER, false);
    }

    pub fn toggle_scheduled_list(&mut self) {
        self.schedule.list_open = !self.schedule.list_open;
    }

    /// Whether you could schedule in the channel in front of you.
    pub fn can_schedule(&self) -> bool {
        self.current().is_some_and(|s| {
            s.status == Status::Online
                && s.supports(SINCE)
                && s.text_channel.is_some_and(|c| s.can_in(c, fireside_proto::Permissions::SEND_MESSAGES))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Monday 21 December 2026, 14:05, in UTC.
    fn monday() -> Zoned {
        Date::new(2026, 12, 21).unwrap().at(14, 5, 0, 0).to_zoned(TimeZone::UTC).unwrap()
    }

    fn read(input: &str) -> Option<String> {
        parse(input, &monday()).map(|z| z.strftime("%a %Y-%m-%d %H:%M").to_string())
    }

    #[test]
    fn reads_times_of_day() {
        assert_eq!(read("18:30").as_deref(), Some("Mon 2026-12-21 18:30"));
        assert_eq!(read("6pm").as_deref(), Some("Mon 2026-12-21 18:00"));
        assert_eq!(read("6:30 PM").as_deref(), Some("Mon 2026-12-21 18:30"));
        // Already gone today: tomorrow.
        assert_eq!(read("at noon").as_deref(), Some("Tue 2026-12-22 12:00"));
        assert_eq!(read("9am").as_deref(), Some("Tue 2026-12-22 09:00"));
        assert_eq!(read("12am").as_deref(), Some("Tue 2026-12-22 00:00"));
        assert_eq!(read("midnight").as_deref(), Some("Tue 2026-12-22 00:00"));
        assert_eq!(read("14:05").as_deref(), Some("Tue 2026-12-22 14:05"));
    }

    #[test]
    fn reads_days() {
        assert_eq!(read("tomorrow").as_deref(), Some("Tue 2026-12-22 09:00"));
        assert_eq!(read("tomorrow 9am").as_deref(), Some("Tue 2026-12-22 09:00"));
        assert_eq!(read("9am tomorrow").as_deref(), Some("Tue 2026-12-22 09:00"));
        assert_eq!(read("fri 17:00").as_deref(), Some("Fri 2026-12-25 17:00"));
        assert_eq!(read("on friday at 5pm").as_deref(), Some("Fri 2026-12-25 17:00"));
        // Today is Monday: a time still ahead is today, one that's gone is next week.
        assert_eq!(read("monday 18:00").as_deref(), Some("Mon 2026-12-21 18:00"));
        assert_eq!(read("monday").as_deref(), Some("Mon 2026-12-28 09:00"));
        assert_eq!(read("24 dec 18:00").as_deref(), Some("Thu 2026-12-24 18:00"));
        assert_eq!(read("Dec 24th").as_deref(), Some("Thu 2026-12-24 09:00"));
        assert_eq!(read("1 jan").as_deref(), Some("Fri 2027-01-01 09:00"));
        assert_eq!(read("2026-12-31 23:59").as_deref(), Some("Thu 2026-12-31 23:59"));
        assert_eq!(read("fri, 5pm").as_deref(), Some("Fri 2026-12-25 17:00"));
        assert_eq!(read("dec 24, 18:00").as_deref(), Some("Thu 2026-12-24 18:00"));
        // An exact day that's over stays put, so the menu can say it's passed.
        assert_eq!(read("today 8:00").as_deref(), Some("Mon 2026-12-21 08:00"));
    }

    #[test]
    fn tonight_is_in_the_evening() {
        for input in ["tonight", "tonight 8", "8 tonight", "tonight at 8pm", "tonight 20:00"] {
            assert_eq!(read(input).as_deref(), Some("Mon 2026-12-21 20:00"), "{input:?}");
        }
        assert_eq!(read("tonight 9:30").as_deref(), Some("Mon 2026-12-21 21:30"));
        for input in ["tonight midnight", "tonight at 12", "tonight 12am"] {
            assert_eq!(read(input).as_deref(), Some("Tue 2026-12-22 00:00"), "{input:?}");
        }
        assert_eq!(read("tonight 1").as_deref(), Some("Tue 2026-12-22 01:00"));
        assert_eq!(custom("tonight 8am", &monday()), Custom::Past);
    }

    #[test]
    fn reads_lengths_of_time() {
        assert_eq!(read("in 2h").as_deref(), Some("Mon 2026-12-21 16:05"));
        assert_eq!(read("in 1 hour 30 minutes").as_deref(), Some("Mon 2026-12-21 15:35"));
        assert_eq!(read("45m").as_deref(), Some("Mon 2026-12-21 14:50"));
        assert_eq!(read("in a day").as_deref(), Some("Tue 2026-12-22 14:05"));
        assert_eq!(read("in 2 days and 3h").as_deref(), Some("Wed 2026-12-23 17:05"));
    }

    #[test]
    fn refuses_nonsense() {
        for input in ["", "soon", "25:00", "13pm", "9:7", "in", "in 5 parsecs", "32 dec", "tomorrow tomorrow", "9 9"] {
            assert_eq!(read(input), None, "{input:?}");
        }
    }

    #[test]
    fn custom_times_must_be_allowed() {
        let now = monday();
        assert_eq!(custom("  ", &now), Custom::Empty);
        assert_eq!(custom("whenever", &now), Custom::Unreadable);
        assert_eq!(custom("today 8:00", &now), Custom::Past);
        assert_eq!(custom("in 5 weeks", &now), Custom::TooFar);
        assert!(matches!(custom("fri 5pm", &now), Custom::At(_)));
    }

    #[test]
    fn describes_relative_to_today() {
        let now = monday();
        let d = |s: &str| describe(&parse(s, &now).unwrap(), &now);
        assert_eq!(d("18:30"), "today at 18:30");
        assert_eq!(d("tomorrow 9am"), "tomorrow at 09:00");
        assert_eq!(d("thu 9am"), "Thursday at 09:00");
        assert_eq!(d("monday"), "Mon 28 Dec at 09:00");
        assert_eq!(d("2 jan"), "2 Jan 2027 at 09:00");
        assert_eq!(describe_capitalized(&parse("18:30", &now).unwrap(), &now), "Today at 18:30");
    }

    #[test]
    fn presets_skip_monday_when_its_tomorrow() {
        let labels = |now: &Zoned| presets(now).iter().map(|p| p.label).collect::<Vec<_>>();
        let now = monday();
        assert_eq!(labels(&now), ["In 30 minutes", "In 1 hour", "In 3 hours", "Tomorrow morning", "Monday morning"]);
        let monday_preset = presets(&now).pop().unwrap().at;
        assert_eq!(monday_preset.strftime("%a %d %H:%M").to_string(), "Mon 28 09:00");
        let sunday = Date::new(2026, 12, 27).unwrap().at(10, 0, 0, 0).to_zoned(TimeZone::UTC).unwrap();
        assert!(!labels(&sunday).contains(&"Monday morning"));
        let friday = Date::new(2026, 12, 25).unwrap().at(10, 0, 0, 0).to_zoned(TimeZone::UTC).unwrap();
        let monday_preset = presets(&friday).pop().unwrap().at;
        assert_eq!(monday_preset.strftime("%a %d %H:%M").to_string(), "Mon 28 09:00");
    }
}
