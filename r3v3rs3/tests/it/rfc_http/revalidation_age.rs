//! RFC 9111 section 4: a cache sends the current age of a stored response in `Age`. Section 4.2.3:
//! the `Age` of the received response is part of it.

use super::{cached_proxy, get, ok, raw, upstream, values, with_proxies};
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

/// The age that the upstream server reports with every response.
const UPSTREAM_AGE: u64 = 58;

fn reply(_: &str) -> String {
    let headers = format!(
        "Cache-Control: max-age=60, stale-while-revalidate=60\r\n\
         Age: {UPSTREAM_AGE}\r\n"
    );
    ok(&headers, "ok")
}

/// Sends the request until the cache answers with the state, and returns that answer.
async fn answer_with(addr: SocketAddr, state: &str) -> anyhow::Result<String> {
    let started = Instant::now();
    loop {
        let answer = raw(addr, &get("localhost", "")).await?;
        if values(&answer, "x-cache") == [state] {
            return Ok(answer);
        }
        let waited = started.elapsed();
        anyhow::ensure!(waited < Duration::from_secs(10), "no {state}: {answer}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_background_revalidation_keeps_the_age_of_the_upstream() -> anyhow::Result<()> {
    let upstream = upstream(reply).await?;
    with_proxies(
        vec![cached_proxy("localhost", &upstream)],
        |port| async move {
            let addr = port.socket_addr();
            answer_with(addr, "MISS").await?;
            // The stored response gets stale after two seconds, and the first stale answer starts the
            // revalidation. The next HIT is the response that it stored.
            answer_with(addr, "STALE").await?;
            let answer = answer_with(addr, "HIT").await?;
            let age: u64 = values(&answer, "age").concat().parse()?;
            assert!(age >= UPSTREAM_AGE, "{answer}");
            Ok(())
        },
    )
    .await
}
