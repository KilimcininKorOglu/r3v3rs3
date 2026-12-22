//! Watches a request body while r3v3rs3 sends it to an upstream server or reads it into memory,
//! so the request timeout can start when the body ends and a body that stops moving can fail.

use super::error::ProxyError;
use bytes::Bytes;
use http_body_util::BodyExt;
use http_body_util::combinators::BoxBody;
use hyper::Request;
use hyper::body::{Body, Frame, SizeHint};
use pin_project_lite::pin_project;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

type ProxyBody = BoxBody<Bytes, anyhow::Error>;

/// The progress of one request body.
#[derive(Debug)]
pub struct BodyProgress {
    start: Instant,
    /// Nanoseconds from `start` to the last frame of the body.
    last_frame: AtomicU64,
    /// True while the body waits for the client to send more data.
    waits_on_client: AtomicBool,
    /// True when the body of the client failed, for example because it was malformed, ended
    /// early or passed the size limit.
    client_failed: AtomicBool,
    done: AtomicBool,
    finished: Notify,
}

impl BodyProgress {
    /// Wraps the request body. A request without a body, or with an empty body, is done at once.
    pub fn apply(req: Request<ProxyBody>) -> (Request<ProxyBody>, Arc<Self>) {
        let progress = Arc::new(Self {
            start: Instant::now(),
            last_frame: AtomicU64::new(0),
            waits_on_client: AtomicBool::new(false),
            client_failed: AtomicBool::new(false),
            done: AtomicBool::new(req.body().is_end_stream()),
            finished: Notify::new(),
        });
        if progress.is_done() {
            return (req, progress);
        }
        let body = progress.clone();
        let req = req.map(|inner| {
            BoxBody::new(ProgressBody {
                inner,
                progress: body,
            })
        });
        (req, progress)
    }

    /// True when the body of the client failed.
    pub fn client_failed(&self) -> bool {
        self.client_failed.load(Ordering::Acquire)
    }

    /// True when the whole body was sent.
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// Waits until the whole body was sent.
    pub async fn finished(&self) {
        let notified = self.finished.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.is_done() {
            notified.await;
        }
    }

    /// The time since the last frame of the body, or since the start before the first frame.
    /// No instant is computed from the request timeout, so a timeout beyond the range of the
    /// clock is no limit instead of an overflow.
    pub fn idle(&self) -> Duration {
        let last_frame = Duration::from_nanos(self.last_frame.load(Ordering::Acquire));
        self.start.elapsed().saturating_sub(last_frame)
    }

    /// The error of a body that stalled. A body that waits for the client is a request timeout
    /// (RFC 9110 §15.5.9). A body that the upstream server does not read is an upstream timeout
    /// (RFC 9110 §15.6.5).
    pub fn stall_error(&self) -> ProxyError {
        if self.waits_on_client.load(Ordering::Acquire) {
            ProxyError::RequestTimeout
        } else {
            ProxyError::UpstreamTimeout
        }
    }

    fn record_frame(&self) {
        let elapsed = u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.last_frame.store(elapsed, Ordering::Release);
    }

    fn finish(&self) {
        self.done.store(true, Ordering::Release);
        self.finished.notify_waiters();
    }
}

/// Reads the whole body. The outer error is [`ProxyError::RequestTimeout`] when no part of the
/// body arrives for `limit`, and `Duration::ZERO` waits without a limit. The inner error is the
/// error of the body.
pub async fn read_whole<B>(body: B, limit: Duration) -> Result<Result<Bytes, B::Error>, ProxyError>
where
    B: Body<Data = Bytes>,
{
    let mut body = std::pin::pin!(body);
    let mut data = Vec::new();
    loop {
        let frame = if limit.is_zero() {
            body.frame().await
        } else {
            tokio::time::timeout(limit, body.frame())
                .await
                .map_err(|_| ProxyError::RequestTimeout)?
        };
        match frame {
            None => return Ok(Ok(Bytes::from(data))),
            Some(Ok(frame)) => {
                if let Ok(chunk) = frame.into_data() {
                    data.extend_from_slice(&chunk);
                }
            }
            Some(Err(err)) => return Ok(Err(err)),
        }
    }
}

pin_project! {
    struct ProgressBody {
        #[pin]
        inner: ProxyBody,
        progress: Arc<BodyProgress>,
    }
}

impl Body for ProgressBody {
    type Data = Bytes;
    type Error = anyhow::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, anyhow::Error>>> {
        let mut this = self.project();
        let poll = this.inner.as_mut().poll_frame(cx);
        let progress = this.progress;
        progress
            .waits_on_client
            .store(poll.is_pending(), Ordering::Release);
        match &poll {
            Poll::Ready(Some(Ok(_))) => {
                progress.record_frame();
                if this.inner.is_end_stream() {
                    progress.finish();
                }
            }
            Poll::Ready(None) => progress.finish(),
            Poll::Ready(Some(Err(_))) => progress.client_failed.store(true, Ordering::Release),
            Poll::Pending => {}
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
