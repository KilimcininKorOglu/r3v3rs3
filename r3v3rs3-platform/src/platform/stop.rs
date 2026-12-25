//! How a long backup step ends when the platform shuts down.
//!
//! The steps take the shutdown token as a parameter, because a restore uses the same functions
//! and must run to its end: a restore passes a token that nobody cancels. A stopped step returns
//! [`Error::PlatformDisabled`] like any other error, so its caller cleans up on the usual path.

use r3v3rs3_api::error::Error;
use std::future::Future;
use tokio_util::sync::CancellationToken;

/// The token of a step that a shutdown must not cut, such as a step of a restore.
pub(super) fn never() -> CancellationToken {
    CancellationToken::new()
}

/// Fails once the shutdown began.
pub(super) fn ensure_running(stop: &CancellationToken) -> Result<(), Error> {
    if stop.is_cancelled() {
        return Err(Error::PlatformDisabled);
    }
    Ok(())
}

/// The result of `work`, or an error as soon as the shutdown begins. The work is dropped then,
/// so it must leave nothing behind that needs a cleanup. After the shutdown began it does not
/// start at all.
pub(super) async fn unless_stopped<T>(
    stop: &CancellationToken,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    ensure_running(stop)?;
    stop.run_until_cancelled(work)
        .await
        .unwrap_or_else(|| Err(Error::PlatformDisabled.into()))
}

/// Whether a step failed because the platform shuts down.
pub(super) fn is_stopped(err: &anyhow::Error) -> bool {
    matches!(err.downcast_ref::<Error>(), Some(Error::PlatformDisabled))
}
