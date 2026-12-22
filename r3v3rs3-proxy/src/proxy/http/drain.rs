//! The client connections of a port that stops: every running request gets its answer, and a
//! connection without one closes.

use bytes::Bytes;
use futures::StreamExt;
use http_body_util::{BodyStream, StreamBody, combinators::BoxBody};
use hyper::{
    Response,
    header::{CONTENT_TYPE, HeaderMap},
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::Notify,
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// The time that the last bytes of a connection get to reach the client after its last answer.
const CLOSE_LINGER: Duration = Duration::from_secs(1);

/// Reads the first byte of a connection. `None` means that the port stopped before the client
/// sent it.
pub(super) async fn first_byte<S>(
    stream: &mut S,
    draining: &CancellationToken,
) -> std::io::Result<Option<u8>>
where
    S: AsyncRead + Unpin,
{
    tokio::select! {
        // The client first, so a request that already arrived gets its answer.
        biased;
        byte = stream.read_u8() => byte.map(Some),
        () = draining.cancelled() => Ok(None),
    }
}

/// Ends when the connection must take no further request: after the first answer when `answered`
/// is set, and when the port stops.
pub(super) async fn last_request(answered: Option<Arc<Notify>>, draining: CancellationToken) {
    let Some(answered) = answered else {
        return draining.cancelled().await;
    };
    tokio::select! {
        () = answered.notified() => {},
        () = draining.cancelled() => {},
    }
}

/// Waits until the client got the bytes that `pipe` still holds. An upgraded connection has no
/// end of its own and a client can keep its side open, so the wait is short.
pub(super) async fn finish_pipe(pipe: JoinHandle<()>) {
    if tokio::time::timeout(CLOSE_LINGER, pipe).await.is_err() {
        debug!("the client connection stays open after its last answer");
    }
}

/// Ends when no request holds a clone of `running` and the client got the answers. QUIC keeps the
/// bytes that a slow client did not take yet, and the close of the connection drops them, so the
/// end comes after a time without a sent stream frame.
pub(super) async fn answers_sent(running: &Arc<()>, conn: &quinn::Connection) {
    const INTERVAL: Duration = Duration::from_millis(50);
    let mut sent = conn.stats().frame_tx.stream;
    let mut quiet_since = Instant::now();
    while quiet_since.elapsed() < CLOSE_LINGER {
        tokio::time::sleep(INTERVAL).await;
        let now_sent = conn.stats().frame_tx.stream;
        if Arc::strong_count(running) > 1 || now_sent != sent {
            sent = now_sent;
            quiet_since = Instant::now();
        }
    }
}

/// Ends the body of an event stream when the port stops. The stream has no end of its own, and
/// its client connects again. An event stream that answers another method than `GET` ends with
/// its answer, so it is a running request.
pub(super) fn end_event_stream(
    is_get: bool,
    res: Response<BoxBody<Bytes, anyhow::Error>>,
    draining: &CancellationToken,
) -> Response<BoxBody<Bytes, anyhow::Error>> {
    if !is_get || !is_event_stream(res.headers()) {
        return res;
    }
    let draining = draining.clone().cancelled_owned();
    res.map(|body| BoxBody::new(StreamBody::new(BodyStream::new(body).take_until(draining))))
}

/// Whether the content type is the one of server-sent events.
pub(super) fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        })
}
