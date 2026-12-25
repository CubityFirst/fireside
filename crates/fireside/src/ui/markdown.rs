//! Discord-flavoured markdown for chat messages, parsed and styled on the client. Message bodies
//! stay plain text on the wire.
//!
//! Inline: `**bold**`, `*italic*` / `_italic_`, `__underline__`, `~~strikethrough~~`,
//! `` `code` ``, `||spoilers||`, bare `https://` URLs and `<https://…>` links, `\` escapes. Links to
//! messages (`fireside://…/message/…`, see [`fireside_core::message_link`]) are links too, and no
//! other `fireside://` address is. So are links to channels (see [`fireside_proto::channel_link`]).
//! Blocks: ```` ``` ```` fenced code (an optional language tag is dropped), `> ` quotes and
//! `>>> ` (quotes the rest of the message). No HTML and no images: everything else is text.
//!
//! [`parse`] is pure (and tested below); [`message`] turns its blocks into Rune elements.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use fireside_core::message_link;
use fireside_proto::{channel_link, mention};
use rune::{Color, El, Link, Span, TextDecoration, Tx, col, el, rich, row, text};

use super::channel_links::chip;
use super::{custom_emoji, widgets};
use crate::channel_links::{self, Links};
use crate::state::State;
use crate::theme::{self, Palette};

// ---------------------------------------------------------------------------------------------
// Parsing

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub code: bool,
    /// Which spoiler of the message this text is inside (numbered from 0).
    pub spoiler: Option<u16>,
}

/// A stretch of text with one style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub style: Style,
    /// The address, for links, or the [token](channel_link::token) of a link to a channel.
    pub link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    /// Lines of text (line breaks kept).
    Text(Vec<Run>),
    /// `> ` lines.
    Quote(Vec<Run>),
    /// A fenced code block's contents, shown as typed.
    Code(String),
}

/// How deep styles may nest before markers are shown as text (keeps hostile input cheap).
const MAX_DEPTH: u8 = 12;

/// Splits a message into blocks and their styled runs.
pub fn parse(body: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut spoilers = 0u16;
    let mut rest = body;
    loop {
        let Some((before, code, after)) = split_code_block(rest) else {
            text_blocks(rest, &mut blocks, &mut spoilers);
            break;
        };
        text_blocks(before, &mut blocks, &mut spoilers);
        blocks.push(Block::Code(code.to_owned()));
        rest = after;
    }
    blocks
}

/// The first ```` ```fenced``` ```` block in `s`: (text before, code, text after). A language tag
/// on the opening line is dropped, as are blank lines around the code and one line break on
/// either side of the block.
///
/// The server's IRC gateway finds blocks and their tags the same way (`code_block` in
/// `fireside-server/src/irc/text.rs`), so that IRC is missing only what's hidden here. Change
/// the two together.
fn split_code_block(s: &str) -> Option<(&str, &str, &str)> {
    let mut from = 0;
    let open = loop {
        let at = from + s[from..].find("```")?;
        if !is_escaped(s, at) {
            break at;
        }
        from = at + 3;
    };
    let inner_start = open + 3;
    let close = inner_start + s[inner_start..].find("```")?;
    let mut code = &s[inner_start..close];
    // ```lang\n…: the first line is a tag if it's one word and code follows it.
    if let Some(nl) = code.find('\n') {
        let tag = &code[..nl];
        if !tag.is_empty() && tag.chars().all(|c| c.is_ascii_alphanumeric() || "+-_#.".contains(c)) {
            code = &code[nl + 1..];
        }
    }
    let code = code.trim_matches('\n');
    if code.is_empty() {
        return None;
    }
    let before = s[..open].strip_suffix('\n').unwrap_or(&s[..open]);
    let after = &s[close + 3..];
    let after = after.strip_prefix('\n').unwrap_or(after);
    Some((before, code, after))
}

/// Whether the byte at `at` is escaped by an odd number of backslashes before it.
fn is_escaped(s: &str, at: usize) -> bool {
    s.as_bytes()[..at].iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 1
}

/// Text outside code blocks: paragraphs and quotes.
fn text_blocks(s: &str, blocks: &mut Vec<Block>, spoilers: &mut u16) {
    if s.trim().is_empty() {
        return;
    }
    let mut para: Vec<&str> = Vec::new();
    let mut quote: Vec<&str> = Vec::new();
    let flush = |lines: &mut Vec<&str>, blocks: &mut Vec<Block>, spoilers: &mut u16, quoted: bool| {
        let joined = lines.join("\n");
        lines.clear();
        let joined = joined.trim_matches('\n');
        if joined.trim().is_empty() {
            return;
        }
        let runs = parse_inline(joined, spoilers);
        blocks.push(if quoted { Block::Quote(runs) } else { Block::Text(runs) });
    };
    let mut lines = s.split('\n');
    while let Some(line) = lines.next() {
        if let Some(q) = line.strip_prefix(">>> ") {
            // Everything from here on is quoted.
            flush(&mut para, blocks, spoilers, false);
            quote.push(q);
            quote.extend(lines.by_ref());
            break;
        }
        if let Some(q) = line.strip_prefix("> ").or((line == ">").then_some("")) {
            flush(&mut para, blocks, spoilers, false);
            quote.push(q);
        } else {
            flush(&mut quote, blocks, spoilers, true);
            para.push(line);
        }
    }
    flush(&mut para, blocks, spoilers, false);
    flush(&mut quote, blocks, spoilers, true);
}

/// Styles the inline markup of `s`. `spoilers` numbers spoilers across the whole message.
pub fn parse_inline(s: &str, spoilers: &mut u16) -> Vec<Run> {
    let mut out = Vec::new();
    inline(s, Style::default(), 0, spoilers, &mut out);
    merge(out)
}

/// Joins neighbouring runs with the same style (escapes and failed markers split them).
fn merge(runs: Vec<Run>) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::with_capacity(runs.len());
    for run in runs {
        match out.last_mut() {
            Some(last) if last.style == run.style && last.link.is_none() && run.link.is_none() => {
                last.text.push_str(&run.text)
            }
            _ if run.text.is_empty() => {}
            _ => out.push(run),
        }
    }
    out
}

/// Byte length of a `:name:` at the start of `s` whose name has an underscore (otherwise markdown
/// can't touch it).
fn emoji_name_len(s: &str) -> Option<usize> {
    let name = &s[1..];
    let len = name.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(name.len());
    (len > 0 && name[len..].starts_with(':') && name[..len].contains('_')).then_some(len + 2)
}

fn inline(s: &str, style: Style, depth: u8, spoilers: &mut u16, out: &mut Vec<Run>) {
    let b = s.as_bytes();
    let mut buf = String::new();
    let mut i = 0;
    let flush = |buf: &mut String, out: &mut Vec<Run>| {
        if !buf.is_empty() {
            out.push(Run { text: std::mem::take(buf), style, link: None });
        }
    };
    // Parses `s[range]` with `inner` style, after the plain text so far.
    let styled = |buf: &mut String, out: &mut Vec<Run>, range: (usize, usize), inner: Style, spoilers: &mut u16| {
        flush(buf, out);
        inline(&s[range.0..range.1], inner, depth + 1, spoilers, out);
    };
    while i < b.len() {
        let rest = &s[i..];
        let nest = depth < MAX_DEPTH;
        match b[i] {
            b'\\' if rest[1..].starts_with(|c: char| c.is_ascii_punctuation()) => {
                buf.push(b[i + 1] as char);
                i += 2;
                continue;
            }
            b'`' => {
                let ticks = rest.len() - rest.trim_start_matches('`').len();
                if let Some(end) = find_ticks(s, i + ticks, ticks) {
                    flush(&mut buf, out);
                    let mut code = &s[i + ticks..end];
                    // `` ` x ` `` keeps "x": one space each side is padding.
                    if code.len() > 2 && code.starts_with(' ') && code.ends_with(' ') && code.trim() != "" {
                        code = &code[1..code.len() - 1];
                    }
                    out.push(Run { text: code.to_owned(), style: Style { code: true, ..style }, link: None });
                    i = end + ticks;
                } else {
                    buf.push_str(&rest[..ticks]);
                    i += ticks;
                }
                continue;
            }
            b'<' if ["<http://", "<https://", "<fireside://"].iter().any(|s| rest.starts_with(s)) => {
                if let Some(end) = rest.find(['>', ' ', '\n']).filter(|&e| rest.as_bytes()[e] == b'>')
                    && (rest[1..].starts_with("http") || message_link::parse(&rest[1..end]).is_some())
                {
                    let url = &rest[1..end];
                    flush(&mut buf, out);
                    out.push(Run { text: url.to_owned(), style, link: Some(url.to_owned()) });
                    i += end + 1;
                    continue;
                }
            }
            b'h' if (rest.starts_with("http://") || rest.starts_with("https://"))
                && !s[..i].ends_with(|c: char| c.is_alphanumeric()) =>
            {
                let len = url_len(rest);
                if len > rest.find("//").unwrap_or(0) + 2 {
                    flush(&mut buf, out);
                    out.push(Run { text: rest[..len].to_owned(), style, link: Some(rest[..len].to_owned()) });
                    i += len;
                    continue;
                }
            }
            b'f' if rest.starts_with("fireside://") && !s[..i].ends_with(|c: char| c.is_alphanumeric()) => {
                let len = url_len(rest);
                if message_link::parse(&rest[..len]).is_some() {
                    flush(&mut buf, out);
                    out.push(Run { text: rest[..len].to_owned(), style, link: Some(rest[..len].to_owned()) });
                    i += len;
                    continue;
                }
            }
            b'#' if let Some((len, _)) = channel_link::token_at(&s[..i], rest) => {
                flush(&mut buf, out);
                out.push(Run { text: rest[..len].to_owned(), style, link: Some(rest[..len].to_owned()) });
                i += len;
                continue;
            }
            // An emoji name like `:_wave_:` stays whole, so the server's emoji can be drawn over it;
            // its underscores aren't italics.
            b':' if let Some(len) = emoji_name_len(rest) => {
                buf.push_str(&rest[..len]);
                i += len;
                continue;
            }
            b'|' if nest && rest.starts_with("||") => {
                if let Some(close) = find_close(s, i + 2, "||", false) {
                    let n = *spoilers;
                    *spoilers = spoilers.saturating_add(1);
                    styled(&mut buf, out, (i + 2, close), Style { spoiler: Some(n), ..style }, spoilers);
                    i = close + 2;
                    continue;
                }
            }
            b'*' if nest && rest.starts_with("**") => {
                if let Some(close) = find_close(s, i + 2, "**", true) {
                    styled(&mut buf, out, (i + 2, close), Style { bold: true, ..style }, spoilers);
                    i = close + 2;
                    continue;
                }
            }
            b'_' if nest && rest.starts_with("__") => {
                if let Some(close) = find_close(s, i + 2, "__", true) {
                    styled(&mut buf, out, (i + 2, close), Style { underline: true, ..style }, spoilers);
                    i = close + 2;
                    continue;
                }
            }
            b'~' if nest && rest.starts_with("~~") => {
                if let Some(close) = find_close(s, i + 2, "~~", false) {
                    styled(&mut buf, out, (i + 2, close), Style { strike: true, ..style }, spoilers);
                    i = close + 2;
                    continue;
                }
            }
            b'*' | b'_' if nest => {
                if let Some(close) = find_emphasis(s, i) {
                    styled(&mut buf, out, (i + 1, close), Style { italic: true, ..style }, spoilers);
                    i = close + 1;
                    continue;
                }
            }
            _ => {}
        }
        let c = rest.chars().next().unwrap_or_default();
        buf.push(c);
        i += c.len_utf8();
    }
    flush(&mut buf, out);
}

/// The next unescaped `delim` at or after `from` with something before it. With `greedy`, a
/// marker that's followed by another of its character closes one later, so `***x***` reads as
/// bold around `*x*`.
fn find_close(s: &str, from: usize, delim: &str, greedy: bool) -> Option<usize> {
    let b = s.as_bytes();
    let mut j = from;
    while j < b.len() {
        if b[j] == b'\\' {
            j += 2;
            continue;
        }
        if b[j] == b':'
            && let Some(len) = emoji_name_len(&s[j..])
        {
            j += len;
            continue;
        }
        // Bytes, not `&s[j..]`: `j` steps through multi-byte characters.
        if b[j..].starts_with(delim.as_bytes()) && j > from {
            let followed = greedy && b.get(j + delim.len()) == Some(&delim.as_bytes()[0]);
            if !followed {
                return Some(j);
            }
        }
        j += 1;
    }
    None
}

/// The closing marker of single-character emphasis (`*x*` or `_x_`) opened at `open`.
///
/// `*` needs text right inside both markers (`* x *` isn't italic). `_` must sit on word
/// boundaries, so `snake_case_names` stay as typed. Doubled markers inside (`*a **b** c*`)
/// are skipped over.
fn find_emphasis(s: &str, open: usize) -> Option<usize> {
    let b = s.as_bytes();
    let m = b[open];
    let after_open = s[open + 1..].chars().next()?;
    if after_open.is_whitespace() || after_open == m as char {
        return None;
    }
    if m == b'_' && s[..open].ends_with(|c: char| c.is_alphanumeric()) {
        return None;
    }
    let mut j = open + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b':' if let Some(len) = emoji_name_len(&s[j..]) => j += len,
            c if c == m && b.get(j + 1) == Some(&m) => j += 2,
            c if c == m => {
                let before_close = s[..j].chars().next_back()?;
                let after_close = s[j + 1..].chars().next();
                let ok = j > open + 1
                    && !before_close.is_whitespace()
                    && (m == b'*' || !after_close.is_some_and(|c| c.is_alphanumeric()));
                if ok {
                    return Some(j);
                }
                j += 1;
            }
            _ => j += 1,
        }
    }
    None
}

/// Where a run of exactly `n` backticks starts at or after `from`.
pub(super) fn find_ticks(s: &str, from: usize, n: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut j = from;
    while j < b.len() {
        if b[j] == b'`' {
            let run = b[j..].iter().take_while(|&&c| c == b'`').count();
            if run == n && j > from {
                return Some(j);
            }
            j += run;
        } else {
            j += 1;
        }
    }
    None
}

/// Length of the bare URL at the start of `s`: up to whitespace or `<`, minus trailing
/// punctuation (`.`, `,`, `)`, …) that more likely ends the sentence. A `)` stays when the URL
/// opened one (Wikipedia links).
pub(super) fn url_len(s: &str) -> usize {
    let mut end = s.find(|c: char| c.is_whitespace() || c == '<').unwrap_or(s.len());
    while end > 0 {
        let last = s[..end].chars().next_back().unwrap_or_default();
        let unbalanced = last == ')' && s[..end].matches('(').count() < s[..end].matches(')').count();
        if ".,:;!?\"'*_~|".contains(last) || unbalanced || last == ']' {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// A message's words on one line without its markup, for search results: spoilers stay hidden, and
/// the server's emoji read `:name:` and links to channels their names.
pub fn plain(body: &str, links: Links) -> String {
    let mut out = String::new();
    for block in parse(body) {
        if !out.is_empty() {
            out.push(' ');
        }
        let runs = match block {
            Block::Text(runs) | Block::Quote(runs) => runs,
            Block::Code(code) => {
                out.push_str(&code);
                continue;
            }
        };
        let mut hidden = None;
        for run in runs {
            if run.style.spoiler.is_some() {
                if hidden != run.style.spoiler {
                    out.push_str("[spoiler]");
                }
            } else if run.link.as_deref().is_some_and(is_message_link) {
                out.push_str("[message link]");
            } else if let Some(channel) = run.link.as_deref().and_then(channel_links::target) {
                out.push_str(&links.label(channel));
            } else {
                out.push_str(&custom_emoji::shown(&run.text, &[]).0);
            }
            hidden = run.style.spoiler;
        }
    }
    out
}

/// Whether a run's link is to a message (the parser lets no other `fireside://` address through).
fn is_message_link(link: &str) -> bool {
    link.starts_with("fireside://")
}

/// Text with nothing but links to messages picked out, for where markdown isn't drawn.
pub fn with_message_links(s: &State, body: &str, p: &Palette) -> El {
    let mut content = String::new();
    let mut links = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find("fireside://") {
        let len = url_len(&rest[at..]);
        content.push_str(&rest[..at]);
        let url = &rest[at..at + len];
        match s.message_link_label(url, None).filter(|_| !content.ends_with(|c: char| c.is_alphanumeric())) {
            Some(label) => {
                let start = content.len();
                content.push_str(&label);
                links.push((start..content.len(), url.to_owned()));
            }
            None => content.push_str(url),
        }
        rest = &rest[at + len..];
    }
    if links.is_empty() {
        return text(body.to_owned());
    }
    content.push_str(rest);
    let spans = links.iter().map(|(r, _)| Span::new(r.start, r.end).color(p.link)).collect();
    let mut t = rich(content, spans);
    for (range, url) in links {
        t = t.link(Link::new(range, url.clone()).help(url));
    }
    t.on_link(|s: &mut State, link: &str, tx: &mut Tx| {
        s.open_message_link(link, tx);
    })
}

/// Parsed messages by body. The chat view draws every frame; parsing each body once keeps that
/// cheap. Cleared wholesale when it gets big.
fn parsed(body: &str) -> Rc<Vec<Block>> {
    thread_local! {
        static CACHE: RefCell<HashMap<String, Rc<Vec<Block>>>> = RefCell::new(HashMap::new());
    }
    CACHE.with_borrow_mut(|cache| {
        if let Some(blocks) = cache.get(body) {
            return blocks.clone();
        }
        if cache.len() > 4096 {
            cache.clear();
        }
        let blocks = Rc::new(parse(body));
        cache.insert(body.to_owned(), blocks.clone());
        blocks
    })
}

// ---------------------------------------------------------------------------------------------
// Drawing

/// The message a spoiler is in: (server bookmark id, message id). Servers number messages
/// independently.
pub type MessageKey = (u64, i64);

/// Mentions to pick out in a message's text as chips.
#[derive(Default)]
pub struct Chips<'a> {
    /// Names of people online. Any `@name` of theirs (or IRC-style `name:` opening the message)
    /// gets a chip, pinged or not.
    pub people: &'a [&'a str],
    /// `@everyone` and `@here` get chips: they really pinged (the author had the permission).
    pub mass: bool,
    /// Roles the message pinged, with their colours. Their `@Role` chips replace any person's.
    pub roles: Vec<(&'a str, Option<Color>)>,
}

/// A message body: styled text, quotes, code blocks. `id` keys which spoilers are revealed.
/// An `edited` message ends with a faint "(edited)", after its last line of text where it ends
/// with one.
pub fn message(s: &State, id: MessageKey, body: &str, chips: &Chips, edited: bool, p: &Palette) -> El {
    let blocks = parsed(body);
    let mut out = col().w_full().gap(4.0);
    for (i, block) in blocks.iter().enumerate() {
        let mark = edited && i + 1 == blocks.len();
        out = out.child(match block {
            // An IRC-style `name:` only counts where the message starts.
            Block::Text(runs) => styled_text(s, id, runs, chips, i == 0, mark, p),
            Block::Quote(runs) => row()
                .w_full()
                .gap(10.0)
                .child(el().w(4.0).h_full().radius(2.0).fill(p.faint))
                .child(col().grow(1.0).shrink().child(styled_text(s, id, runs, chips, false, mark, p))),
            Block::Code(code) => el().w_full().padding(10.0).radius(6.0).fill(p.chrome).border(1.0, p.separator).child(
                rich(code.clone(), vec![Span::new(0, code.len()).mono().size(13.0)])
                    .font(theme::BODY)
                    .color(p.muted)
                    .w_full()
                    .selectable(true),
            ),
        });
    }
    if edited && matches!(blocks.last(), None | Some(Block::Code(_))) {
        out = out.child(edited_mark(p));
    }
    out
}

/// The "(edited)" after a message that has no line of text for it to end.
pub fn edited_mark(p: &Palette) -> El {
    text(EDITED.trim_start()).font(theme::LABEL).color(p.faint).help("This message was edited")
}

/// What follows the last line of an edited message.
const EDITED: &str = " (edited)";

/// Where mention chips fall in one run of text, as (range, text colour, background), in order.
/// `at_start` is true when the run opens the message, where an IRC-style `name:` counts.
fn chip_ranges(text: &str, at_start: bool, chips: &Chips, p: &Palette) -> Vec<(Range<usize>, Color, Color)> {
    let at = |r: &Range<usize>| text[r.start..].starts_with('@');
    let mut out: Vec<(Range<usize>, Color, Color)> = mention::find(text, chips.people)
        .into_iter()
        .map(|m| m.range)
        .filter(|r| at_start || at(r))
        .map(|r| (r, p.mention_text, p.mention))
        .collect();
    if chips.mass {
        out.extend(mention::find_mass(text).into_iter().map(|(r, _)| (r, p.mention_text, p.mention)));
    }
    if !chips.roles.is_empty() {
        let names: Vec<&str> = chips.roles.iter().map(|(name, _)| *name).collect();
        for found in mention::find(text, &names).into_iter().filter(|m| at(&m.range)) {
            let r = found.range;
            // The role is what pinged: drop a person's chip under it.
            out.retain(|(o, ..)| o.end <= r.start || o.start >= r.end);
            let (fg, bg) = match chips.roles[found.who].1 {
                Some(c) => (c, c.alpha(0.18)),
                None => (p.mention_text, p.mention),
            };
            out.push((r, fg, bg));
        }
    }
    out.sort_by_key(|(r, ..)| r.start);
    // Overlaps (an `@here` inside a name, say) keep the first.
    let mut end = 0;
    out.retain(|(r, ..)| {
        let keep = r.start >= end;
        if keep {
            end = r.end;
        }
        keep
    });
    out
}

/// One text element for `runs`, with spans, strikethrough, links, spoilers and mention chips.
/// `at_start` is true for the message's first block.
#[allow(clippy::too_many_arguments)]
fn styled_text(
    s: &State,
    id: MessageKey,
    runs: &[Run],
    chips: &Chips,
    at_start: bool,
    edited: bool,
    p: &Palette,
) -> El {
    let mut content = String::new();
    let mut spans = Vec::new();
    let mut strikes = Vec::new();
    let mut links = Vec::new();
    let mut images = Vec::new();
    let mut pills = Vec::new();
    // Where copying puts back the `#` that a voice channel's icon stands for.
    let mut hashes = Vec::new();
    let custom = custom_emoji::of(s, id.0);
    let to = channel_links::of(s, id.0);
    for run in runs {
        let st = run.style;
        let target = run.link.as_deref().and_then(channel_links::target);
        let chip = target.filter(|_| to.on()).map(|channel| chip(to, channel, p));
        // Nothing to press where the channel isn't one you can see, or on a server from before
        // links, where it's only text.
        let link = run.link.as_ref().filter(|_| target.is_none() || chip.as_ref().is_some_and(|c| c.opens.is_some()));
        // The server's emoji read as `:name:` (code and links stay as written).
        let (run_text, emoji) = if let Some(label) =
            run.link.as_deref().filter(|l| is_message_link(l)).and_then(|l| s.message_link_label(l, Some(id.0)))
        {
            (Cow::Owned(label), Vec::new())
        } else if let Some(chip) = &chip {
            (Cow::Borrowed(chip.text.as_str()), Vec::new())
        } else if st.code || run.link.is_some() {
            (Cow::Borrowed(run.text.as_str()), Vec::new())
        } else {
            custom_emoji::shown(&run.text, custom)
        };
        let start = content.len();
        content.push_str(&run_text);
        let end = content.len();
        let hidden = st.spoiler.is_some_and(|n| !s.chat.revealed.contains(&(id.0, id.1, n)));
        // The run's style over `a..b`, before any mention chip.
        let styled = |a: usize, b: usize| {
            let mut span = Span::new(a, b);
            if st.bold {
                span = span.weight(700.0);
            }
            if st.italic {
                span = span.italic();
            }
            if st.underline {
                span = span.underline(p.text);
            }
            if st.code {
                span = span.mono().bg(p.chrome, 3.0);
            }
            if st.spoiler.is_some() {
                // A closed spoiler is the same colour as its box until pressed.
                span = if hidden { span.color(p.raised).bg(p.raised, 2.0) } else { span.bg(p.surface, 2.0) };
            }
            if link.is_some() && !hidden {
                span = span.color(p.link);
            }
            span
        };
        if st.strike {
            strikes.push(TextDecoration::strikethrough(start..end).color(p.muted));
        }
        if let (Some(n), true) = (st.spoiler, hidden) {
            links.push(Link::new(start..end, format!("spoiler:{n}")).label("Spoiler"));
        }
        if let Some(url) = link
            && !hidden
        {
            let help = chip.as_ref().and_then(|c| c.opens.clone()).unwrap_or_else(|| url.clone());
            links.push(Link::new(start..end, url.clone()).help(help));
        }
        if let Some(chip) = chip.as_ref().filter(|_| !hidden) {
            pills.push((start..end, chip.style));
            hashes.extend(chip.voice.then_some(start));
        }
        // Mentions in plain text (not code, links or closed spoilers) show as chips.
        let found = if st.code || hidden || run.link.is_some() {
            Vec::new()
        } else {
            chip_ranges(&run_text, at_start && start == 0, chips, p)
        };
        let mut push = |span: Span, a: usize, b: usize| {
            if span != Span::new(a, b) {
                spans.push(span);
            }
        };
        let mut from = start;
        for (r, fg, bg) in found {
            let (a, b) = (start + r.start, start + r.end);
            if a > from {
                push(styled(from, a), from, a);
            }
            push(styled(a, b).color(fg).bg(bg, 2.0).weight(700.0), a, b);
            from = b;
        }
        if from < end {
            push(styled(from, end), from, end);
        }
        // The server's own emoji, in plain text (not code, links or closed spoilers).
        if !hidden {
            for (range, e) in emoji {
                images.extend(
                    custom_emoji::inline(s, e, INLINE_EMOJI).map(|i| (start + range.start..start + range.end, i)),
                );
            }
        }
    }
    if edited {
        let start = content.len();
        content.push_str(EDITED);
        spans.push(Span::new(start, content.len()).color(p.faint).size(theme::LABEL.size));
    }
    let mut t = rich(content, spans).font(theme::BODY).color(p.text).w_full().selectable(true);
    for (range, image) in images {
        t = t.inline_image(range, image);
    }
    if !pills.is_empty() {
        // A name too long for the line goes on to the next one, like any other word.
        t = t.pills(pills).wrap_anywhere();
    }
    if !hashes.is_empty() {
        t = t.selection_copy(move |sel| {
            let [only] = sel.texts() else { return None };
            Some(with_hashes(only.text(), only.range(), &hashes))
        });
    }
    if !strikes.is_empty() {
        t = t.text_decorations(strikes);
    }
    if links.is_empty() {
        return t;
    }
    for link in links {
        t = t.link(link);
    }
    t.on_link(move |s: &mut State, link: &str, tx: &mut Tx| {
        match link.strip_prefix("spoiler:").and_then(|n| n.parse().ok()) {
            Some(n) => {
                s.chat.revealed.insert((id.0, id.1, n));
            }
            None if is_message_link(link) => {
                s.open_message_link(link, tx);
            }
            None if let Some(channel) = channel_links::target(link) => s.open_channel_link(id.0, channel),
            None => widgets::open_url(tx, link),
        }
    })
}

/// `selected`, the text at `range`, with a `#` at each of `hashes` in that range.
fn with_hashes(selected: &str, range: Range<usize>, hashes: &[usize]) -> String {
    let (mut out, mut from) = (String::with_capacity(selected.len() + hashes.len()), 0);
    for at in hashes.iter().filter(|at| range.contains(at)).map(|at| at - range.start) {
        out.push_str(&selected[from..at]);
        out.push('#');
        from = at;
    }
    out.push_str(&selected[from..]);
    out
}

/// A message of only 1–3 emoji, drawn large. `server` is its server's bookmark id, for its own
/// emoji.
pub fn jumbo(s: &State, server: u64, body: &str) -> El {
    let (body, emoji) = custom_emoji::shown(body.trim(), custom_emoji::of(s, server));
    let mut t = text(body.into_owned()).font(rune::TextStyle::new(44.0, 400.0)).selectable(true);
    for (range, e) in emoji {
        if let Some(image) = custom_emoji::inline(s, e, JUMBO_EMOJI) {
            t = t.inline_image(range, image);
        }
    }
    t
}

/// Heights of the server's own emoji, in points: in a line of text, and in jumbo messages.
const INLINE_EMOJI: f32 = 19.0;
const JUMBO_EMOJI: f32 = 48.0;

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, style: Style) -> Run {
        Run { text: text.into(), style, link: None }
    }
    fn plain(text: &str) -> Run {
        run(text, Style::default())
    }
    const B: Style = Style { bold: true, italic: false, underline: false, strike: false, code: false, spoiler: None };
    const I: Style = Style { italic: true, ..B_OFF };
    const B_OFF: Style = Style { bold: false, ..B };
    fn inl(s: &str) -> Vec<Run> {
        parse_inline(s, &mut 0)
    }

    #[test]
    fn plain_text_is_one_run() {
        assert_eq!(inl("hello there"), vec![plain("hello there")]);
        assert_eq!(inl(""), vec![]);
    }

    #[test]
    fn bold_italic_underline_strike() {
        assert_eq!(inl("a **b** c"), vec![plain("a "), run("b", B), plain(" c")]);
        assert_eq!(inl("*i* and _j_"), vec![run("i", I), plain(" and "), run("j", I)]);
        assert_eq!(inl("__u__"), vec![run("u", Style { underline: true, ..B_OFF })]);
        assert_eq!(inl("~~gone~~"), vec![run("gone", Style { strike: true, ..B_OFF })]);
        assert_eq!(inl("***both***"), vec![run("both", Style { bold: true, italic: true, ..B_OFF })]);
        assert_eq!(
            inl("__*ui*__"),
            vec![run("ui", Style { underline: true, italic: true, ..B_OFF })],
            "nesting combines styles"
        );
        assert_eq!(inl("*a **b** c*"), vec![run("a ", I), run("b", Style { italic: true, ..B }), run(" c", I)]);
    }

    #[test]
    fn unmatched_and_spaced_markers_stay_literal() {
        assert_eq!(inl("2 * 3 * 4"), vec![plain("2 * 3 * 4")]);
        assert_eq!(inl("**open"), vec![plain("**open")]);
        assert_eq!(inl("snake_case_name"), vec![plain("snake_case_name")]);
        assert_eq!(inl("a ~~ b"), vec![plain("a ~~ b")]);
        assert_eq!(inl("****"), vec![plain("****")]);
    }

    #[test]
    fn emoji_names_stay_whole() {
        assert_eq!(inl("hello :_wave_: and :a__b__c:"), vec![plain("hello :_wave_: and :a__b__c:")]);
        assert_eq!(inl("*hi :_wave_:*"), vec![run("hi :_wave_:", I)], "styles around one still apply");
        assert_eq!(inl("at 12:30 _x_"), vec![plain("at 12:30 "), run("x", I)]);
        assert_eq!(inl("_hi :_wave_:_"), vec![run("hi :_wave_:", I)], "a name can't close emphasis");
        assert_eq!(
            inl("__hi :a__b:__"),
            vec![run("hi :a__b:", Style { underline: true, ..B_OFF })],
            "or a doubled marker"
        );
    }

    #[test]
    fn escapes() {
        assert_eq!(inl(r"\*not italic\*"), vec![plain("*not italic*")]);
        assert_eq!(inl(r"\\*a*"), vec![plain("\\"), run("a", I)]);
        assert_eq!(inl(r"keep \n and \q"), vec![plain(r"keep \n and \q")], "only punctuation escapes");
        assert_eq!(inl(r"**a\**b**"), vec![run("a**b", B)], "an escaped marker can't close");
    }

    #[test]
    fn inline_code_is_verbatim() {
        let code = Style { code: true, ..B_OFF };
        assert_eq!(inl("run `cargo **test**` now"), vec![plain("run "), run("cargo **test**", code), plain(" now")]);
        assert_eq!(inl("``a ` b``"), vec![run("a ` b", code)]);
        assert_eq!(inl("`` `x` ``"), vec![run("`x`", code)]);
        assert_eq!(inl("`open"), vec![plain("`open")]);
    }

    #[test]
    fn links() {
        let runs = inl("see https://example.com/a_b?c=1. ok");
        assert_eq!(runs[0], plain("see "));
        assert_eq!(runs[1].text, "https://example.com/a_b?c=1");
        assert_eq!(runs[1].link.as_deref(), Some("https://example.com/a_b?c=1"));
        assert_eq!(runs[2], plain(". ok"));

        let runs = inl("(https://en.wikipedia.org/wiki/Rust_(programming_language))");
        assert_eq!(runs[1].text, "https://en.wikipedia.org/wiki/Rust_(programming_language)");
        assert_eq!(runs[2], plain(")"));

        // Links to messages, and no other address of ours: an invite mustn't be a click away.
        let link = "fireside://a.example:7710/message/3/12";
        for text in [format!("see {link}."), format!("see <{link}>.")] {
            let runs = inl(&text);
            assert_eq!(runs[1].link.as_deref(), Some(link), "{text}");
            assert_eq!(runs[2], plain("."));
        }
        for text in ["fireside://a.example:7710?key=x", "<fireside://a.example/message/3>", "xfireside://a/message/1/2"]
        {
            assert_eq!(inl(text), vec![plain(text)]);
        }

        let runs = inl("<https://example.com/x>");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].link.as_deref(), Some("https://example.com/x"));

        assert!(inl("javascript:alert(1)").iter().all(|r| r.link.is_none()));
        assert!(inl("xhttps://example.com").iter().all(|r| r.link.is_none()));
        assert!(inl("https://").iter().all(|r| r.link.is_none()));

        let runs = inl("**https://example.com**");
        assert_eq!(runs[0].link.as_deref(), Some("https://example.com"));
        assert!(runs[0].style.bold);
    }

    #[test]
    fn spoilers_are_numbered() {
        let mut n = 0;
        let runs = parse_inline("||a|| and ||**b**||", &mut n);
        assert_eq!(n, 2);
        assert_eq!(runs[0], run("a", Style { spoiler: Some(0), ..B_OFF }));
        assert_eq!(runs[2], run("b", Style { spoiler: Some(1), ..B }));
        assert_eq!(inl("a || b"), vec![plain("a || b")]);
    }

    #[test]
    fn blocks() {
        let blocks = parse("hi\n> quoted **bold**\n> more\nafter");
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0], Block::Text(vec![plain("hi")]));
        assert_eq!(blocks[1], Block::Quote(vec![plain("quoted "), run("bold", B), plain("\nmore")]));
        assert_eq!(blocks[2], Block::Text(vec![plain("after")]));

        let blocks = parse("intro\n>>> all\nof this");
        assert_eq!(blocks[1], Block::Quote(vec![plain("all\nof this")]));

        assert_eq!(parse(">not a quote"), vec![Block::Text(vec![plain(">not a quote")])]);
        assert_eq!(parse("line one\nline two"), vec![Block::Text(vec![plain("line one\nline two")])]);
    }

    #[test]
    fn code_blocks() {
        let blocks = parse("look:\n```rust\nfn main() {\n    **not bold**\n}\n```\nnice");
        assert_eq!(
            blocks,
            vec![
                Block::Text(vec![plain("look:")]),
                Block::Code("fn main() {\n    **not bold**\n}".into()),
                Block::Text(vec![plain("nice")]),
            ]
        );
        assert_eq!(parse("```one line```"), vec![Block::Code("one line".into())]);
        assert_eq!(parse("```\n> not a quote\n```"), vec![Block::Code("> not a quote".into())]);
        assert_eq!(parse("```unclosed"), vec![Block::Text(vec![plain("```unclosed")])]);
        assert_eq!(parse(r"\```x```"), vec![Block::Text(vec![plain("```x```")])]);
    }

    #[test]
    fn non_ascii_inside_markers() {
        assert_eq!(inl("**🔥**"), vec![run("🔥", B)]);
        assert_eq!(
            inl("__café__ ~~né~~"),
            vec![
                run("café", Style { underline: true, ..B_OFF }),
                plain(" "),
                run("né", Style { strike: true, ..B_OFF }),
            ]
        );
        assert_eq!(parse_inline("||日本語||", &mut 0), vec![run("日本語", Style { spoiler: Some(0), ..B_OFF })]);
        assert_eq!(inl("**unclosed 🔥"), vec![plain("**unclosed 🔥")]);

        // Every short mix of markers and multi-byte characters parses without panicking.
        let alphabet: Vec<char> = "*_~|`\\>h\né🔥".chars().collect();
        let mut strings = vec![String::new()];
        for _ in 0..5 {
            strings = strings.iter().flat_map(|s| alphabet.iter().map(move |c| format!("{s}{c}"))).collect();
            for s in &strings {
                let _ = parse(s);
            }
        }
    }

    #[test]
    fn hostile_input_finishes() {
        let deep = "*_~~||**__".repeat(400);
        let _ = parse(&deep);
        let many = "**a ".repeat(1000);
        let _ = parse(&many);
        let quotes = "> ".repeat(2000);
        let _ = parse(&quotes);
    }
}
