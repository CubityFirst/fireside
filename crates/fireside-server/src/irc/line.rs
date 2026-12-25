//! IRC message lines: parsing what clients send and building what the server sends.
//!
//! The grammar is small enough to own: optional `@tags`, optional `:source`, a command, then up
//! to 15 parameters, the last of which may start with `:` and contain spaces.

use tokio::io::{AsyncRead, AsyncReadExt};

/// Longest line accepted from a client: 8191 bytes of tags plus a 512-byte message.
pub const MAX_INPUT: usize = 8191 + 512;
/// Longest message part (everything after the tags, including CRLF) the server sends.
pub const MAX_OUTPUT: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub tags: Vec<(String, String)>,
    pub source: Option<String>,
    /// Uppercased.
    pub command: String,
    pub params: Vec<String>,
}

impl Message {
    pub fn param(&self, i: usize) -> Option<&str> {
        self.params.get(i).map(String::as_str)
    }

    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

/// Parses one line (without its line ending). `None` for an empty or malformed line.
pub fn parse(line: &str) -> Option<Message> {
    let mut rest = line.trim_end_matches(['\r', '\n']).trim_start_matches(' ');
    let mut tags = Vec::new();
    if let Some(after) = rest.strip_prefix('@') {
        let (raw, tail) = after.split_once(' ')?;
        for tag in raw.split(';').filter(|t| !t.is_empty()) {
            let (key, value) = tag.split_once('=').unwrap_or((tag, ""));
            tags.push((key.to_owned(), unescape_tag(value)));
        }
        rest = tail.trim_start_matches(' ');
    }
    let mut source = None;
    if let Some(after) = rest.strip_prefix(':') {
        let (src, tail) = after.split_once(' ')?;
        source = Some(src.to_owned());
        rest = tail.trim_start_matches(' ');
    }
    let (command, mut rest) = rest.split_once(' ').unwrap_or((rest, ""));
    if command.is_empty() {
        return None;
    }
    let mut params = Vec::new();
    loop {
        rest = rest.trim_start_matches(' ');
        if rest.is_empty() {
            break;
        }
        if let Some(trailing) = rest.strip_prefix(':') {
            params.push(trailing.to_owned());
            break;
        }
        if params.len() == 14 {
            params.push(rest.to_owned());
            break;
        }
        let (param, tail) = rest.split_once(' ').unwrap_or((rest, ""));
        params.push(param.to_owned());
        rest = tail;
    }
    Some(Message { tags, source, command: command.to_ascii_uppercase(), params })
}

fn unescape_tag(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(':') => out.push(';'),
            Some('s') => out.push(' '),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

fn escape_tag(value: &str, out: &mut String) {
    for c in value.chars() {
        match c {
            ';' => out.push_str("\\:"),
            ' ' => out.push_str("\\s"),
            '\\' => out.push_str("\\\\"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
}

/// Builds one outgoing line. Line breaks and NULs in parameters become spaces, so nothing a user
/// typed can start a second command. So does U+0001, which the server never sends, so nothing
/// can make a line CTCP either.
///
/// ```text
/// Line::new("server", "NOTICE").arg("alice").text("hi")  =>  ":server NOTICE alice :hi"
/// ```
pub struct Line {
    tags: String,
    body: String,
}

impl Line {
    pub fn new(source: &str, command: &str) -> Self {
        let mut body = String::with_capacity(64);
        if !source.is_empty() {
            body.push(':');
            push_clean(&mut body, source);
            body.push(' ');
        }
        body.push_str(command);
        Self { tags: String::new(), body }
    }

    pub fn tag(mut self, key: &str, value: &str) -> Self {
        self.tags.push(if self.tags.is_empty() { '@' } else { ';' });
        self.tags.push_str(key);
        if !value.is_empty() {
            self.tags.push('=');
            escape_tag(value, &mut self.tags);
        }
        self
    }

    /// A middle parameter. Spaces would split it, so they become underscores; an empty one
    /// becomes `*`.
    pub fn arg(mut self, arg: &str) -> Self {
        self.body.push(' ');
        if arg.is_empty() {
            self.body.push('*');
        } else {
            let start = self.body.len();
            push_clean(&mut self.body, arg);
            let cleaned = self.body[start..].replace(' ', "_");
            self.body.truncate(start);
            if cleaned.starts_with(':') {
                self.body.push('_');
            }
            self.body.push_str(&cleaned);
        }
        self
    }

    /// The last parameter, which may contain spaces. Finishes the line.
    pub fn text(mut self, text: &str) -> String {
        self.body.push_str(" :");
        push_clean(&mut self.body, text);
        self.done()
    }

    /// Finishes a line whose last parameter was given with [`Line::arg`].
    pub fn done(self) -> String {
        if self.tags.is_empty() { self.body } else { format!("{} {}", self.tags, self.body) }
    }
}

fn push_clean(out: &mut String, s: &str) {
    out.extend(s.chars().map(|c| if matches!(c, '\r' | '\n' | '\0' | '\u{1}') { ' ' } else { c }));
}

/// Reads CRLF- (or LF-) terminated lines with a length cap. `next_line` is cancellation safe,
/// so it can sit in a `tokio::select!` next to other work.
pub struct LineReader<R> {
    inner: R,
    buf: Vec<u8>,
    /// How much of `buf` is known to hold no line ending.
    scanned: usize,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, buf: Vec::with_capacity(1024), scanned: 0 }
    }

    /// The next line, decoded as UTF-8 (invalid bytes become U+FFFD), or `None` at end of stream.
    pub async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        loop {
            if let Some(i) = self.buf[self.scanned..].iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.buf.drain(..=self.scanned + i).collect();
                self.scanned = 0;
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            self.scanned = self.buf.len();
            if self.buf.len() > MAX_INPUT {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "input line too long"));
            }
            let mut chunk = [0u8; 4096];
            let n = self.inner.read(&mut chunk).await?;
            if n == 0 {
                return Ok(None);
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tags_source_and_trailing() {
        let m = parse("@time=x;+typing=active;msgid=a\\sb :nick!u@h PRIVMSG #chan :hello there").unwrap();
        assert_eq!(m.tags[0], ("time".into(), "x".into()));
        assert_eq!(m.tags[1], ("+typing".into(), "active".into()));
        assert_eq!(m.tags[2], ("msgid".into(), "a b".into()));
        assert_eq!(m.source.as_deref(), Some("nick!u@h"));
        assert_eq!(m.command, "PRIVMSG");
        assert_eq!(m.params, ["#chan", "hello there"]);
    }

    #[test]
    fn parses_plain_commands() {
        let m = parse("nick  alice").unwrap();
        assert_eq!((m.command.as_str(), m.params.as_slice()), ("NICK", &["alice".to_owned()][..]));
        let m = parse("USER a 0 * :Real Name\r\n").unwrap();
        assert_eq!(m.params, ["a", "0", "*", "Real Name"]);
        let m = parse("PRIVMSG #c ::-)").unwrap();
        assert_eq!(m.params, ["#c", ":-)"]);
        let m = parse("CAP REQ :").unwrap();
        assert_eq!(m.params, ["REQ", ""]);
        assert!(parse("").is_none());
        assert!(parse("   ").is_none());
        assert!(parse(":only-a-source").is_none());
    }

    #[test]
    fn builds_lines_safely() {
        let line = Line::new("srv", "PRIVMSG").tag("time", "a b;c").arg("#c").text("hi\r\nQUIT");
        assert_eq!(line, "@time=a\\sb\\:c :srv PRIVMSG #c :hi  QUIT");
        assert_eq!(Line::new("", "PING").arg("").arg(":x y").done(), "PING * _:x_y");
        let ctcp = Line::new("a!b@c", "PRIVMSG").arg("#c").text("\u{1}VERSION\u{1}");
        assert_eq!(ctcp, ":a!b@c PRIVMSG #c : VERSION ");
    }

    #[tokio::test]
    async fn reads_lines_and_caps_length() {
        let data: &[u8] = b"NICK a\r\nUSER b\npartial";
        let mut r = LineReader::new(data);
        assert_eq!(r.next_line().await.unwrap().as_deref(), Some("NICK a"));
        assert_eq!(r.next_line().await.unwrap().as_deref(), Some("USER b"));
        assert_eq!(r.next_line().await.unwrap(), None);

        let long = vec![b'x'; MAX_INPUT + 10];
        let mut r = LineReader::new(&long[..]);
        assert!(r.next_line().await.is_err());
    }
}
