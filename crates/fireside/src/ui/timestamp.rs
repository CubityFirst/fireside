//! When a message was sent, in this computer's time zone: "14:53" for today, "Yesterday at 14:53",
//! "1 Sep 2026 00:24" before that, and the whole thing spelled out on hover.

use jiff::Zoned;

use crate::schedule::local;

/// Beside the author's name: the time alone today, "Yesterday at …", otherwise the date and time.
fn beside_name(at: &Zoned, now: &Zoned) -> String {
    let time = at.strftime("%H:%M");
    if at.date() == now.date() {
        time.to_string()
    } else if now.date().yesterday().is_ok_and(|y| y == at.date()) {
        format!("Yesterday at {time}")
    } else {
        at.strftime("%-d %b %Y %H:%M").to_string()
    }
}

/// What sits beside the author's name on the first message of a group.
pub fn header(unix: i64) -> String {
    beside_name(&local(unix), &Zoned::now())
}

/// Just the time of day, for the gutter of a stacked message.
pub fn clock(unix: i64) -> String {
    local(unix).strftime("%H:%M").to_string()
}

/// The full date and time, for the tooltip: "Monday, 1 September 2026 at 00:24".
pub fn full(unix: i64) -> String {
    spelled_out(&local(unix))
}

fn spelled_out(at: &Zoned) -> String {
    at.strftime("%A, %-d %B %Y at %H:%M").to_string()
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use jiff::tz::TimeZone;

    use super::*;

    fn at(unix: i64) -> Zoned {
        Timestamp::from_second(unix).unwrap().to_zoned(TimeZone::UTC)
    }

    #[test]
    fn reads_like_a_chat_app() {
        // 21 Dec 2026 14:53 UTC.
        let now = at(1_797_864_780);
        let secs = now.timestamp().as_second();
        assert_eq!(beside_name(&now, &now), "14:53");
        assert_eq!(beside_name(&at(secs - 14 * 3600 - 53 * 60), &now), "00:00");
        assert_eq!(beside_name(&at(secs - 15 * 3600), &now), "Yesterday at 23:53");
        assert_eq!(beside_name(&at(secs - 3 * 86_400), &now), "18 Dec 2026 14:53");
        assert_eq!(spelled_out(&now), "Monday, 21 December 2026 at 14:53");
    }

    #[test]
    fn nonsense_times_dont_panic() {
        let _ = header(i64::MAX);
        let _ = full(i64::MIN);
    }
}
