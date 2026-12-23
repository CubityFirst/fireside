//! Browsers over WebTransport: an HTTP/3 connection on the server's UDP port, one WebTransport
//! session at [`WEBTRANSPORT_PATH`], and inside it the same control stream and voice datagrams
//! as the app. Files and pictures stay on the control stream here: browsers have no
//! [`fireside_proto::bulk`] streams.
//!
//! This drives h3 directly rather than through `h3-webtransport`, because that crate keeps the
//! session's CONNECT stream to itself and never notices the browser closing the session. A
//! closed tab would otherwise linger, in voice too, until the connection timed out.

use std::future::poll_fn;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use bytes::Bytes;
use fireside_proto::{ClientMsg, ServerMsg, WEBTRANSPORT_PATH, read_frame, web_auth_material, write_frame};
use h3::ext::Protocol;
use h3::proto::frame::Frame;
use h3::quic::BidiStream;
use h3::server::RequestStream;
use h3::stream::BufRecvStream;
use h3::webtransport::SessionId;
use http::{Method, Response, StatusCode};
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::Ctx;
use crate::link::Link;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

type Http3 = h3::server::Connection<h3_quinn::Connection, Bytes>;
type ConnectRecv = RequestStream<h3_quinn::RecvStream, Bytes>;
type WtStream = BufRecvStream<h3_quinn::BidiStream<Bytes>, Bytes>;

pub async fn handle(conn: quinn::Connection, ctx: Arc<Ctx>) -> anyhow::Result<()> {
    let domain = ctx.config().web.domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let mut http3: Http3 = h3::server::builder()
        .enable_webtransport(true)
        .enable_extended_connect(true)
        .enable_datagram(true)
        .max_webtransport_sessions(1)
        .send_grease(true)
        .build(h3_quinn::Connection::new(conn.clone()))
        .await
        .context("HTTP/3 setup")?;

    let request = timeout(HANDSHAKE_TIMEOUT, http3.accept()).await.context("no request")??;
    let request = request.context("closed before sending a request")?;
    let (request, mut stream) = timeout(HANDSHAKE_TIMEOUT, request.resolve_request()).await.context("no headers")??;

    let is_webtransport = request.method() == Method::CONNECT
        && request.extensions().get::<Protocol>() == Some(&Protocol::WEB_TRANSPORT)
        && request.uri().path() == WEBTRANSPORT_PATH;
    let status = if is_webtransport { StatusCode::OK } else { StatusCode::NOT_FOUND };
    // Chrome looks for the draft header before it treats the session as open.
    let response = Response::builder().status(status).header("sec-webtransport-http3-draft", "draft02").body(())?;
    stream.send_response(response).await?;
    if status != StatusCode::OK {
        let _ = stream.finish().await;
        bail!("refused {} {}: {status}", request.method(), request.uri().path());
    }

    let session = SessionId::from(stream.send_id());
    let link = Link::webtransport(conn, stream.send_id().into_inner());
    // The send half stays open for as long as the session lives.
    let (_connect_send, connect_recv) = stream.split();
    let (control_tx, control_rx) = oneshot::channel();
    let driver = tokio::spawn(drive(http3, connect_recv, session, control_tx, link.clone()));

    let result = async {
        let control = timeout(HANDSHAKE_TIMEOUT, control_rx).await.context("no control stream")?;
        let (mut send, mut recv) = control.context("the session ended before it opened a stream")?.split();

        // Browsers can't reach TLS keying material, so they sign a nonce bound to the site's
        // domain, the name their page was served from.
        let first: ClientMsg = timeout(HANDSHAKE_TIMEOUT, read_frame(&mut recv)).await.context("no challenge")??;
        if !matches!(first, ClientMsg::Challenge) {
            bail!("a browser's first message wasn't Challenge");
        }
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("random: {e}"))?;
        write_frame(&mut send, &ServerMsg::Challenge { nonce }).await?;
        let hello: ClientMsg = timeout(HANDSHAKE_TIMEOUT, read_frame(&mut recv)).await.context("no hello")??;
        let keying = web_auth_material(&nonce, &domain);
        crate::conn::session(link.clone(), send, recv, hello, &keying, ctx).await
    }
    .await;
    driver.abort();
    link.close(b"session over");
    result
}

/// Keeps the HTTP/3 connection going for one session. Hands the session's first stream to
/// `control` and drops any others. When the browser closes the session (the CONNECT stream
/// ends) or the connection goes, closes the link so the session's tasks wind down.
async fn drive(
    mut http3: Http3,
    mut connect: ConnectRecv,
    session: SessionId,
    control: oneshot::Sender<WtStream>,
    link: Link,
) {
    let mut control = Some(control);
    loop {
        tokio::select! {
            data = connect.recv_data() => match data {
                // Capsules such as CLOSE_WEBTRANSPORT_SESSION arrive before the end of the stream.
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            },
            accepted = http3.accept() => {
                let Ok(Some(mut resolver)) = accepted else { break };
                let first = timeout(HANDSHAKE_TIMEOUT, poll_fn(|cx| resolver.frame_stream.poll_next(cx))).await;
                if let Ok(Ok(Some(Frame::WebTransportStream(id)))) = first
                    && id == session
                    && let Some(control) = control.take()
                {
                    let _ = control.send(resolver.frame_stream.into_inner());
                }
                // Anything else, like a second stream or a plain HTTP request, is dropped.
            }
        }
    }
    tracing::debug!(remote = %link.remote_address(), "WebTransport session closed");
    link.close(b"WebTransport session closed");
}
