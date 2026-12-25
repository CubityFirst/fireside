//! Message text between Fireside (markdown-ish, multi-line, up to 4000 bytes) and IRC (one line
//! of about 400 bytes, with control-code formatting).

const BOLD: char = '\u{2}';
const COLOR: char = '\u{3}';
const HEX_COLOR: char = '\u{4}';
const RESET: char = '\u{f}';
const MONOSPACE: char = '\u{11}';
const REVERSE: char = '\u{16}';
const ITALIC: char = '\u{1d}';
const STRIKE: char = '\u{1e}';
const UNDERLINE: char = '\u{1f}';

/// Most IRC lines one Fireside message is sent as. A full-length message with no line breaks
/// takes about 12, so it's messages of many lines that are cut: without this, 4000 bytes can be
/// 2000 lines, to every IRC client in the channel and again each time history is read.
pub const MAX_LINES: usize = 16;

/// A Fireside message as the IRC lines it's sent in: [`to_irc`] with lines over `max` bytes
/// split, and at most `most` of them ([`MAX_LINES`], less any lines sent ahead of the message's
/// own). A message that would be more ends in a line saying how many were left out.
///
/// The same text always gives the same lines, so the `<id>-<n>` msgids made by numbering them
/// agree between a message sent live and the same one read from history.
pub fn lines(body: &str, max: usize, most: usize) -> Vec<String> {
    let most = most.max(1);
    let mut lines: Vec<String> = to_irc(body).iter().flat_map(|piece| split(piece, max)).map(str::to_owned).collect();
    if lines.len() > most {
        let left_out = lines.len() - (most - 1);
        lines.truncate(most - 1);
        lines.push(format!("({left_out} more lines in the Fireside app)"));
    }
    lines
}

/// The lines of a Fireside message as IRC text: bold, italics, strikethrough and inline code
/// become IRC formatting and `[text](url)` becomes `text (url)`. Blank lines are skipped. Image
/// links stay as bare URLs, which is all IRC clients can show.
///
/// A code block is sent as its code, without the fences and language tag, which the app doesn't
/// show either. Anything else the app shows is sent, so nothing can be said in the app and kept
/// from IRC: a fence that opens no block there loses only its backticks here.
///
/// Control characters in the message are left out ([`clean`]), so the only ones in a line are
/// the formatting codes this puts there.
pub fn to_irc(body: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut rest = body;
    while let Some((before, code, after)) = code_block(rest) {
        parts.extend([before, code]);
        rest = after;
    }
    parts.push(rest);
    parts.into_iter().flat_map(str::lines).filter_map(line).collect()
}

/// The first fenced code block in `s`: (the text before it, its code, the text after it).
///
/// These are the rules of the app's `split_code_block` (`crates/fireside/src/ui/markdown.rs`),
/// and the two change together: what's left out here must be only what the app leaves out too.
/// That's the fences and, when code follows it, a one-word language tag on the opening line. A
/// fence that's escaped, is never closed or has no code after it opens no block.
fn code_block(s: &str) -> Option<(&str, &str, &str)> {
    let mut from = 0;
    let open = loop {
        let at = from + s[from..].find("```")?;
        // Escaped by an odd number of backslashes before it.
        if s[..at].bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 0 {
            break at;
        }
        from = at + 3;
    };
    let close = open + 3 + s[open + 3..].find("```")?;
    let mut code = &s[open + 3..close];
    if let Some((tag, rest)) = code.split_once('\n')
        && !tag.is_empty()
        && tag.chars().all(|c| c.is_ascii_alphanumeric() || "+-_#.".contains(c))
    {
        code = rest;
    }
    (!code.trim_matches('\n').is_empty()).then_some((&s[..open], code, &s[close + 3..]))
}

/// One line of a message as IRC text, or `None` if there's nothing on it to send.
fn line(raw: &str) -> Option<String> {
    let cleaned = clean(raw);
    // A fence here opened no code block, so the app shows the line as text.
    let text = match cleaned.trim_start() {
        fenced if fenced.starts_with("```") => fenced.trim_start_matches("```"),
        _ => cleaned.as_str(),
    };
    if text.trim().is_empty() {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    inline(text, &mut out);
    Some(out)
}

/// `line` without its control characters (C0, DEL and C1): a tab or other white space becomes a
/// space and the rest are dropped.
///
/// Sent on as typed, U+0001 makes a line CTCP to an IRC client (a forged `/me`, a DCC offer, a
/// VERSION request), colour and formatting codes can hide text, and others are escape sequences
/// to a terminal.
fn clean(line: &str) -> String {
    line.chars()
        .filter_map(|c| match c {
            c if !c.is_control() => Some(c),
            c if c.is_whitespace() => Some(' '),
            _ => None,
        })
        .collect()
}

fn inline(mut rest: &str, out: &mut String) {
    'outer: while let Some(c) = rest.chars().next() {
        if c == '\\' {
            let after = &rest[1..];
            match after.chars().next() {
                Some(e) if "\\`*_~[]()#>".contains(e) => {
                    out.push(e);
                    rest = &after[e.len_utf8()..];
                }
                _ => {
                    out.push('\\');
                    rest = after;
                }
            }
            continue;
        }
        if c == '`'
            && let Some(end) = rest[1..].find('`')
            && end > 0
        {
            out.push(MONOSPACE);
            out.push_str(&rest[1..1 + end]);
            out.push(MONOSPACE);
            rest = &rest[2 + end..];
            continue;
        }
        for (delim, code) in [("**", BOLD), ("~~", STRIKE), ("*", ITALIC)] {
            if let Some(after) = rest.strip_prefix(delim)
                && let Some(end) = closer(after, delim)
            {
                out.push(code);
                inline(&after[..end], out);
                out.push(code);
                rest = &after[end + delim.len()..];
                continue 'outer;
            }
        }
        if c == '['
            && let Some((text, url, used)) = link(rest)
        {
            if text == url {
                out.push_str(url);
            } else {
                inline(text, out);
                out.push_str(" (");
                out.push_str(url);
                out.push(')');
            }
            rest = &rest[used..];
            continue;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
}

/// Where the closing `delim` is in `s` (the text after an opening one): not straight away, not
/// after whitespace, and for `*` not part of a `**`.
fn closer(s: &str, delim: &str) -> Option<usize> {
    if s.starts_with(char::is_whitespace) {
        return None;
    }
    let mut i = s.match_indices(delim).map(|(i, _)| i).find(|&i| {
        i > 0
            && !s[..i].ends_with(char::is_whitespace)
            && (delim != "*" || (!s[i + 1..].starts_with('*') && !s[..i].ends_with('*')))
    })?;
    // `***both***`: the bold closes on the last two stars, leaving `*both*` inside.
    while delim.len() > 1 && s[i + delim.len()..].starts_with(&delim[..1]) {
        i += 1;
    }
    Some(i)
}

/// `[text](url)` at the start of `s`: the text, the URL and how many bytes it used. Only for web
/// addresses, so code like `handlers[i](event)` stays as typed.
fn link(s: &str) -> Option<(&str, &str, usize)> {
    let close = s.find("](")?;
    let text = &s[1..close];
    let url_start = close + 2;
    let url_len = s[url_start..].find(')')?;
    let url = &s[url_start..url_start + url_len];
    let web = url.starts_with("https://") || url.starts_with("http://");
    (!text.is_empty() && web && !url.contains(char::is_whitespace)).then_some((text, url, url_start + url_len + 1))
}

/// IRC text as Fireside markdown: bold, italics, strikethrough and monospace become markdown,
/// colours, underline and reverse are dropped.
pub fn from_irc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut open: Vec<&'static str> = Vec::new();
    fn toggle(out: &mut String, open: &mut Vec<&'static str>, md: &'static str) {
        if let Some(i) = open.iter().rposition(|m| *m == md) {
            // Close whatever opened after it too, then reopen those.
            let reopen: Vec<_> = open.drain(i..).collect();
            for m in reopen.iter().rev() {
                out.push_str(m);
            }
            for m in &reopen[1..] {
                out.push_str(m);
                open.push(m);
            }
        } else {
            out.push_str(md);
            open.push(md);
        }
    }
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            BOLD => toggle(&mut out, &mut open, "**"),
            ITALIC => toggle(&mut out, &mut open, "*"),
            STRIKE => toggle(&mut out, &mut open, "~~"),
            MONOSPACE => toggle(&mut out, &mut open, "`"),
            RESET => {
                for m in open.drain(..).rev() {
                    out.push_str(m);
                }
            }
            COLOR => {
                skip_digits(&mut chars, 2);
                if chars.peek() == Some(&',') {
                    let mut ahead = chars.clone();
                    ahead.next();
                    if ahead.peek().is_some_and(char::is_ascii_digit) {
                        chars.next();
                        skip_digits(&mut chars, 2);
                    }
                }
            }
            HEX_COLOR => {
                if skip_hex_color(&mut chars) && chars.peek() == Some(&',') {
                    let mut ahead = chars.clone();
                    ahead.next();
                    if skip_hex_color(&mut ahead) {
                        chars = ahead;
                    }
                }
            }
            UNDERLINE | REVERSE => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    for m in open.into_iter().rev() {
        out.push_str(m);
    }
    out
}

/// IRC text with its formatting gone, for what's shown as plain text in the app.
pub fn plain(text: &str) -> String {
    from_irc(&text.replace([BOLD, ITALIC, STRIKE, MONOSPACE], ""))
}

fn skip_digits(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, max: usize) {
    for _ in 0..max {
        if !chars.peek().is_some_and(char::is_ascii_digit) {
            break;
        }
        chars.next();
    }
}

/// Skips a hex colour, which is always six digits. False, skipping nothing, if there isn't one.
fn skip_hex_color(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> bool {
    let found = chars.clone().take(6).filter(char::is_ascii_hexdigit).count() == 6;
    if found {
        chars.nth(5);
    }
    found
}

/// The text of a CTCP ACTION (`/me waves`), if that's what this is.
pub fn action(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('\u{1}')?;
    let inner = inner.strip_suffix('\u{1}').unwrap_or(inner);
    inner.strip_prefix("ACTION ").or_else(|| (inner == "ACTION").then_some(""))
}

/// True for any other CTCP request (VERSION, PING, ...), which isn't chat.
pub fn is_ctcp(text: &str) -> bool {
    text.starts_with('\u{1}')
}

/// Splits `text` into pieces of at most `max` bytes, at a space where there's one in the last
/// third of the piece, and never inside a character.
pub fn split(text: &str, max: usize) -> Vec<&str> {
    let max = max.max(16);
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        let mut cut = max;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        if let Some(space) = rest[..cut].rfind(' ')
            && space > cut * 2 / 3
        {
            cut = space;
        }
        out.push(&rest[..cut]);
        rest = rest[cut..].strip_prefix(' ').unwrap_or(&rest[cut..]);
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

/// How long ago something was, roughly, for people to read: `just now`, `5 minutes ago`,
/// `1 day ago`.
pub fn ago(secs: i64) -> String {
    let (n, unit) = match secs.max(0) {
        s if s < 60 => return "just now".to_owned(),
        s if s < 3600 => (s / 60, "minute"),
        s if s < 86_400 => (s / 3600, "hour"),
        s => (s / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// Unix seconds as an IRCv3 `server-time` timestamp (`2026-12-20T16:48:16.000Z`).
pub fn server_time(secs: i64) -> String {
    server_time_ms(secs.saturating_mul(1000))
}

/// Unix milliseconds as an IRCv3 `server-time` timestamp.
pub fn server_time_ms(ms: i64) -> String {
    let (secs, millis) = (ms.div_euclid(1000), ms.rem_euclid(1000));
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Parses an IRCv3 timestamp (`YYYY-MM-DDThh:mm:ss[.sss]Z`) into Unix milliseconds.
pub fn parse_server_time(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut date = date.splitn(3, '-').map(|p| p.parse::<i64>().ok().filter(|_| p.bytes().all(|b| b.is_ascii_digit())));
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut hms = hms.splitn(3, ':').map(|p| p.parse::<i64>().ok().filter(|_| p.bytes().all(|b| b.is_ascii_digit())));
    let (hour, minute, second) = (hms.next()??, hms.next()??, hms.next()??);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if frac.len() > 9 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Milliseconds: the first three digits of the fraction.
    let millis = format!("{frac:0<3}")[..3].parse::<i64>().ok()?;
    // Howard Hinnant's days_from_civil.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400) + hour * 3600 + minute * 60 + second) * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_read_naturally() {
        assert_eq!(ago(-5), "just now");
        assert_eq!(ago(59), "just now");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(5 * 60 + 30), "5 minutes ago");
        assert_eq!(ago(3 * 3600), "3 hours ago");
        assert_eq!(ago(86_400), "1 day ago");
    }

    #[test]
    fn markdown_becomes_irc_formatting() {
        assert_eq!(
            to_irc("**bold** and *it* and ~~gone~~"),
            ["\u{2}bold\u{2} and \u{1d}it\u{1d} and \u{1e}gone\u{1e}"]
        );
        assert_eq!(to_irc("`a*b*c`"), ["\u{11}a*b*c\u{11}"]);
        assert_eq!(
            to_irc("see [the docs](https://x.y/z) or https://a.b"),
            ["see the docs (https://x.y/z) or https://a.b"]
        );
        assert_eq!(to_irc("[https://a.b](https://a.b)"), ["https://a.b"]);
        assert_eq!(to_irc("call handlers[i](event)"), ["call handlers[i](event)"]);
        assert_eq!(to_irc("snake_case_name stays, 2 * 3 * 4 too"), ["snake_case_name stays, 2 * 3 * 4 too"]);
        assert_eq!(to_irc("\\*not italic\\*"), ["*not italic*"]);
        assert_eq!(to_irc("one\n\n```rust\nlet x = 1;\n```\ntwo"), ["one", "let x = 1;", "two"]);
        assert_eq!(to_irc("**unclosed"), ["**unclosed"]);
        assert_eq!(to_irc("***both***"), ["\u{2}\u{1d}both\u{1d}\u{2}"]);
    }

    #[test]
    fn control_characters_from_the_app_are_left_out() {
        // CTCP: a DCC offer, a version request, a forged action.
        assert_eq!(to_irc("\u{1}DCC SEND file 2130706433 9 1\u{1}"), ["DCC SEND file 2130706433 9 1"]);
        assert_eq!(to_irc("\u{1}VERSION\u{1}"), ["VERSION"]);
        assert_eq!(to_irc("\u{1}ACTION is now an admin\u{1}"), ["ACTION is now an admin"]);
        // Every control character, wherever it's put: between words, in code, in a link.
        let controls = || (0..=0x9f).filter_map(char::from_u32).filter(|c| c.is_control());
        assert_eq!(controls().count(), 65);
        for c in controls() {
            let got = lines(&format!("a{c}b `c{c}d` [e{c}f](https://g.h/{c}i) {c}"), 400, MAX_LINES);
            assert!(!got.is_empty(), "{c:?}");
            for line in &got {
                assert!(!line.chars().any(|c| c.is_control() && c != MONOSPACE), "{c:?} in {line:?}");
            }
        }
        // White space stays a gap between words; nothing else leaves a trace.
        assert_eq!(to_irc("if x {\n\treturn\ty;\n}"), ["if x {", " return y;", "}"]);
        assert_eq!(to_irc("a\u{b}b\u{85}c"), ["a b c"]);
        assert_eq!(to_irc("be\u{7}ll, del\u{7f}ete, c\u{9b}si, esc\u{1b}[2J"), ["bell, delete, csi, esc[2J"]);
        // Formatting someone typed as IRC codes goes; what the markdown asks for is still made.
        assert_eq!(
            to_irc("\u{2}typed\u{2} \u{3}1,1unseen\u{f} \u{1f}\u{16}\u{4}ff0000x \u{1d}**real** `co\u{11}de`"),
            ["typed 1,1unseen ff0000x \u{2}real\u{2} \u{11}code\u{11}"]
        );
        // Nothing but control characters is nothing to send.
        assert!(to_irc("\u{1}\u{2}\n\u{1b}").is_empty());
    }

    #[test]
    fn a_message_is_at_most_max_lines() {
        // 4000 bytes of one-character lines: 2000 lines before.
        let body = "a\n".repeat(2000);
        let got = lines(body.trim(), 400, MAX_LINES);
        assert_eq!(got.len(), MAX_LINES);
        assert!(got[..MAX_LINES - 1].iter().all(|l| l == "a"));
        assert_eq!(got[MAX_LINES - 1], "(1985 more lines in the Fireside app)");
        // Lines made by splitting long ones count too.
        let got = lines(&format!("{}\n", "x".repeat(100)).repeat(30), 50, MAX_LINES);
        assert_eq!(got.len(), MAX_LINES);
        assert_eq!(got[MAX_LINES - 1], "(45 more lines in the Fireside app)");

        // Up to the limit a message is whole, with no marker; one line over, the last two go.
        let numbered = |n: usize| (0..n).map(|i| format!("line {i}")).collect::<Vec<_>>();
        assert_eq!(lines(&numbered(MAX_LINES).join("\n"), 400, MAX_LINES), numbered(MAX_LINES));
        let mut cut = numbered(MAX_LINES - 1);
        cut.push("(2 more lines in the Fireside app)".to_owned());
        assert_eq!(lines(&numbered(MAX_LINES + 1).join("\n"), 400, MAX_LINES), cut);
        // Fewer when lines are sent ahead of it, as the quote before a reply is.
        assert_eq!(lines("a\nb\nc\nd", 400, 3), ["a", "b", "(2 more lines in the Fireside app)"]);

        // The longest message there can be, as prose, fits: it's cut for line breaks, not length.
        let prose = "word ".repeat(800);
        let got = lines(prose.trim(), 339, MAX_LINES);
        assert_eq!(got.len(), 12);
        assert_eq!(got.join(" "), prose.trim());
        // Short messages are what `to_irc` makes of them.
        assert_eq!(lines("**bold**\nand *it*", 400, MAX_LINES), ["\u{2}bold\u{2}", "and \u{1d}it\u{1d}"]);
    }

    #[test]
    fn text_on_a_fence_line_is_sent() {
        // A code block, as the app shows it: its code, without the fences and language tag.
        assert_eq!(to_irc("```one line```"), ["one line"]);
        assert_eq!(to_irc("```rust\nfn main() {}\n```"), ["fn main() {}"]);
        assert_eq!(to_irc("```\nplain\n```"), ["plain"]);
        assert_eq!(to_irc("```a```\nbetween\n```sh\nb\n```"), ["a", "between", "b"]);
        assert_eq!(to_irc("before ```code``` after"), ["before ", "code", " after"]);
        // More than one word isn't a tag, so the app shows it and so does IRC.
        assert_eq!(to_irc("```not a tag\ncode\n```"), ["not a tag", "code"]);

        // A fence that's never closed opens no block: the app shows the line, backticks and all.
        assert_eq!(to_irc("```text after the fence"), ["text after the fence"]);
        assert_eq!(to_irc("seen\n```seen too"), ["seen", "seen too"]);
        // One word after it is only a language tag where the app takes it for one.
        assert_eq!(to_irc("```word"), ["word"]);
        assert_eq!(to_irc("```one\n```two\n```three"), ["one", "two", "three"]);
        assert_eq!(to_irc("```rust\n```"), ["rust"]);
        assert_eq!(to_irc("  ``````twice"), ["twice"]);
        assert_eq!(to_irc(r"\```escaped```"), ["``\u{11}escaped\u{11}``"]);

        // Lines that are only a fence are still left out.
        assert_eq!(to_irc("one\n```\ntwo"), ["one", "two"]);
        assert!(to_irc("```").is_empty());
        assert!(to_irc("```\n```\n ``` ").is_empty());
    }

    #[test]
    fn no_arrangement_of_fences_hides_text() {
        // Every five of these in a row, which is enough for a whole block with a tag. `a b` is two
        // words, so it's never a language tag, and wherever it's put it has to be sent.
        let parts = ["```", "\n", "a b", "tag", "`", "\\", " ", "\u{1}"];
        for n in 0..parts.len().pow(5) {
            let body: String = (0..5).map(|i| parts[n / parts.len().pow(i) % parts.len()]).collect();
            let sent = to_irc(&body).concat();
            assert_eq!(sent.matches("a b").count(), body.matches("a b").count(), "{body:?} sent as {sent:?}");
            assert!(!sent.contains('\u{1}'), "{body:?} sent as {sent:?}");
        }
    }

    #[test]
    fn irc_formatting_becomes_markdown() {
        assert_eq!(from_irc("\u{2}bold\u{2} \u{1d}it\u{1d}"), "**bold** *it*");
        assert_eq!(from_irc("\u{3}4,12red\u{3} \u{3}3green"), "red green");
        assert_eq!(from_irc("\u{3}5,x"), ",x");
        assert_eq!(from_irc("\u{2}open"), "**open**");
        assert_eq!(from_irc("\u{2}a\u{1d}b\u{f}c"), "**a*b***c");
        assert_eq!(from_irc("\u{1f}under\u{1f}\u{4}ff0000hex"), "underhex");
        assert_eq!(from_irc("\u{4}ff0000,00ff00red\u{4}, hello"), "red, hello");
        assert_eq!(from_irc("\u{4}ff0000,face\u{4}face"), ",faceface");
    }

    #[test]
    fn ctcp_actions() {
        assert_eq!(action("\u{1}ACTION waves\u{1}"), Some("waves"));
        assert_eq!(action("\u{1}ACTION waves"), Some("waves"));
        assert_eq!(action("\u{1}VERSION\u{1}"), None);
        assert!(is_ctcp("\u{1}VERSION\u{1}"));
        assert_eq!(action("hello"), None);
    }

    #[test]
    fn splits_on_spaces_and_char_boundaries() {
        let text = "aaaa bbbb cccc dddd eeee ffff gggg";
        let parts = split(text, 20);
        assert!(parts.iter().all(|p| p.len() <= 20));
        assert_eq!(parts.join(" "), text);
        let emoji = "🔥".repeat(10); // 40 bytes
        let parts = split(&emoji, 18);
        assert!(parts.iter().all(|p| p.len() <= 18));
        assert_eq!(parts.concat(), emoji);
    }

    #[test]
    fn timestamps() {
        assert_eq!(server_time(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(server_time(1_798_217_296), "2026-12-25T16:48:16.000Z");
        assert_eq!(server_time(951_782_400), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn millisecond_timestamps_round_trip() {
        for ms in [0, 1, 999, 1_798_217_296_042, 951_782_399_999, 4_102_444_800_123] {
            assert_eq!(parse_server_time(&server_time_ms(ms)), Some(ms), "{ms}");
        }
        assert_eq!(server_time_ms(1_798_217_296_042), "2026-12-25T16:48:16.042Z");
        assert_eq!(parse_server_time("2026-12-25T16:48:16Z"), Some(1_798_217_296_000));
        assert_eq!(parse_server_time("2026-12-25T16:48:16.5Z"), Some(1_798_217_296_500));
        assert_eq!(parse_server_time("2026-12-25T16:48:16.123456Z"), Some(1_798_217_296_123));
        for bad in ["", "*", "2026-12-25", "2026-12-25T16:48:16", "2026-13-25T16:48:16Z", "2026-12-25T16:48:1xZ"] {
            assert_eq!(parse_server_time(bad), None, "{bad}");
        }
    }
}
