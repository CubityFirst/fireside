//! Signing in with an account at a server's provider: the part between getting a link and having
//! a code to hand in (see [`fireside_proto::sign_in`] for all of it). The person does it in their
//! browser, which then brings the code to this machine: natively to a port listened on here, in
//! the browser build to the page itself, which is loaded afresh ([`returned`]).

use fireside_proto::sign_in::{CODE_PARAM, DENIED, ERROR_PARAM};
use url::Url;

use crate::{Event, ServerEvent, ServerId, Sink, rt};

/// What the browser came back with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// To hand in as a [`fireside_proto::sign_in::Code`]: [`crate::Command::Send`] it as
    /// `FinishSignIn`, or [`crate::Command::UseSignInCode`].
    Code(String),
    /// The provider turned them away, or they cancelled.
    Denied,
    Failed,
    /// Nobody came back.
    TimedOut,
    /// Only the server's own site can do it in a browser: this one.
    Elsewhere(String),
}

/// What the address the browser came back to says, if that's what it is.
pub fn returned(address: &str) -> Option<Answer> {
    let url = Url::parse(address).ok()?;
    let param = |name| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    match (param(CODE_PARAM), param(ERROR_PARAM)) {
        (_, Some(error)) => Some(if error == DENIED { Answer::Denied } else { Answer::Failed }),
        (Some(code), None) => Some(if code.is_empty() { Answer::Failed } else { Answer::Code(code) }),
        (None, None) => None,
    }
}

/// `link` from a server, if it's fit to open: encrypted, or on this machine.
pub fn safe(link: &str) -> Option<Url> {
    let url = Url::parse(link).ok()?;
    let local = match url.host()? {
        url::Host::Domain(name) => name == "localhost",
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    };
    (url.scheme() == "https" || (url.scheme() == "http" && local)).then_some(url)
}

/// Takes `link` to where it can be opened ([`ServerEvent::SignInReady`]) and waits for the browser
/// to come back ([`ServerEvent::SignInBack`]). Aborting the task stops waiting.
pub(crate) fn begin(server: ServerId, link: String, sink: Sink) -> rt::Task {
    rt::spawn(async move {
        let emit = |event| sink(Event::Server { server, event });
        let answer = match safe(&link) {
            Some(url) => wait(url, |url| emit(ServerEvent::SignInReady { url })).await,
            None => {
                tracing::warn!("a server's sign-in link isn't an https:// address");
                Some(Answer::Failed)
            }
        };
        if let Some(answer) = answer {
            emit(ServerEvent::SignInBack(answer));
        }
    })
}

/// The answer arrives with the next page, if this is the server's own site.
#[cfg(web)]
async fn wait(url: Url, ready: impl Fn(String)) -> Option<Answer> {
    let here = web_sys::window().and_then(|w| w.location().origin().ok());
    let site = url.origin().ascii_serialization();
    if here.as_ref() != Some(&site) {
        return Some(Answer::Elsewhere(site));
    }
    ready(url.into());
    None
}

#[cfg(not(web))]
async fn wait(mut url: Url, ready: impl Fn(String)) -> Option<Answer> {
    let listening = async {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        std::io::Result::Ok((listener, port))
    };
    let (listener, port) = match listening.await {
        Ok(listening) => listening,
        Err(e) => {
            tracing::warn!("couldn't listen for the browser: {e}");
            return Some(Answer::Failed);
        }
    };
    url.query_pairs_mut().append_pair(fireside_proto::sign_in::PORT_PARAM, &port.to_string());
    ready(url.into());
    Some(rt::timeout(loopback::PATIENCE, loopback::listen(listener)).await.unwrap_or(Answer::TimedOut))
}

/// The page the browser ends up on, served from this machine.
#[cfg(not(web))]
mod loopback {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;

    use super::{Answer, returned};
    use crate::rt;

    /// The server's links last as long, and its codes as long again.
    pub const PATIENCE: Duration = Duration::from_secs(20 * 60);
    /// How long one request may take to arrive. Browsers open connections they don't use.
    const REQUEST: Duration = Duration::from_secs(30);
    const MAX_REQUEST: usize = 16 * 1024;

    /// The first answer a browser brings.
    pub async fn listen(listener: TcpListener) -> Answer {
        let (tx, mut answers) = mpsc::channel(1);
        // Dropped, and so closed, with this.
        let mut visits = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                Some(answer) = answers.recv() => return answer,
                Some(_) = visits.join_next() => {}
                visit = listener.accept() => match visit {
                    Ok((stream, _)) => {
                        let tx = tx.clone();
                        visits.spawn(async move {
                            if let Ok(Some(answer)) = rt::timeout(REQUEST, serve(stream)).await {
                                let _ = tx.send(answer).await;
                            }
                        });
                    }
                    Err(e) => {
                        tracing::debug!("a browser didn't get through: {e}");
                        rt::sleep(Duration::from_millis(50)).await;
                    }
                },
            }
        }
    }

    /// Answers one request, and returns what it brought.
    async fn serve(mut stream: TcpStream) -> Option<Answer> {
        let mut request = Vec::new();
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            if request.len() > MAX_REQUEST || stream.read_buf(&mut request).await.ok()? == 0 {
                return None;
            }
        }
        let answer = answer_in(&request);
        let (status, title, what) = match &answer {
            None => ("404 Not Found", "There's nothing here", "Go back to Fireside."),
            Some(Answer::Code(_)) => ("200 OK", "Almost there", "Go back to Fireside. You can close this page."),
            Some(Answer::Denied) => {
                ("200 OK", "You weren't signed in", "Go back to Fireside. You can close this page.")
            }
            Some(_) => ("200 OK", "That didn't work", "Go back to Fireside and try again. You can close this page."),
        };
        let page = format!(include_str!("sign_in.html"), title = title, what = what);
        let reply = format!(
            "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\n\
             cache-control: no-store\r\nreferrer-policy: no-referrer\r\nx-content-type-options: nosniff\r\n\
             content-security-policy: default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'\r\n\
             connection: close\r\n\r\n{page}",
            page.len()
        );
        // The answer counts even if the page doesn't make it.
        let _ = stream.write_all(reply.as_bytes()).await;
        let _ = stream.shutdown().await;
        answer
    }

    /// What a `GET /?…` brings.
    pub fn answer_in(request: &[u8]) -> Option<Answer> {
        let line = request.split(|b| *b == b'\r').next()?;
        let target = std::str::from_utf8(line).ok()?.strip_prefix("GET ")?.split(' ').next()?;
        returned(&format!("http://127.0.0.1{target}")).filter(|_| target.starts_with("/?"))
    }
}

#[cfg(all(test, not(web)))]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::mpsc;

    use super::*;

    const LINK: &str = "https://chat.example.com/auth/start?ticket=abc";

    fn start(link: &str) -> (rt::Task, mpsc::UnboundedReceiver<ServerEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let sink: Sink = Arc::new(move |event| {
            if let Event::Server { server: 7, event } = event {
                let _ = tx.send(event);
            }
        });
        (begin(7, link.to_owned(), sink), rx)
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<ServerEvent>) -> ServerEvent {
        tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("an event").expect("an event")
    }

    /// The port in the link that's opened.
    async fn port(rx: &mut mpsc::UnboundedReceiver<ServerEvent>) -> u16 {
        let ServerEvent::SignInReady { url } = next(rx).await else { panic!("not ready") };
        url.strip_prefix(&format!("{LINK}&port=")).expect("the link, with a port").parse().unwrap()
    }

    async fn visit(port: u16, target: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes()).await.unwrap();
        let mut page = String::new();
        stream.read_to_string(&mut page).await.unwrap();
        page
    }

    #[tokio::test]
    async fn the_browser_brings_the_code_here() {
        let (_task, mut rx) = start(LINK);
        let port = port(&mut rx).await;
        // One a browser opened and doesn't use doesn't hold up the rest.
        let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        for other in ["/favicon.ico", "/", "/?a=b", "/other?sign_in=x"] {
            assert!(visit(port, other).await.starts_with("HTTP/1.1 404"), "{other}");
        }
        let page = visit(port, "/?sign_in=a-code_1").await;
        assert!(page.starts_with("HTTP/1.1 200") && page.contains("Go back to Fireside"), "{page}");
        assert!(!page.contains("a-code_1"));
        assert!(matches!(next(&mut rx).await, ServerEvent::SignInBack(Answer::Code(code)) if code == "a-code_1"));
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err(), "done listening");
    }

    #[tokio::test]
    async fn being_turned_away_isnt_a_failure() {
        for (target, answer) in [("/?sign_in_error=denied", Answer::Denied), ("/?sign_in_error=x", Answer::Failed)] {
            let (_task, mut rx) = start(LINK);
            let port = port(&mut rx).await;
            visit(port, target).await;
            let ServerEvent::SignInBack(got) = next(&mut rx).await else { panic!("not back") };
            assert_eq!(got, answer);
        }
    }

    #[tokio::test]
    async fn stops_listening_when_told_to() {
        let (task, mut rx) = start(LINK);
        let port = port(&mut rx).await;
        task.abort();
        assert!(rx.recv().await.is_none(), "it's over, without a word");
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[tokio::test]
    async fn opens_only_links_that_are_safe() {
        for link in ["http://chat.example.com/auth/start", "file:///c:/x.exe", "javascript:alert(1)", "calc", ""] {
            let (_task, mut rx) = start(link);
            assert!(matches!(next(&mut rx).await, ServerEvent::SignInBack(Answer::Failed)), "{link}");
        }
        assert!(safe("http://localhost:7780/auth/start").is_some());
        assert!(safe("http://localhost.example.com/").is_none());
    }
}
