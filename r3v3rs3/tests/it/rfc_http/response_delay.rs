//! RFC 9111 section 4.2.3: a cache interprets the age of a response relative to the time of the
//! request, so the time that the upstream server took for its answer counts.

use super::{cached_proxy, get, ok, raw, slow_upstream, values, with_proxies};
use std::time::Duration;

const DELAY: Duration = Duration::from_secs(2);

fn reply(_: &str) -> String {
    ok("Cache-Control: max-age=60\r\n", "ok")
}

#[tokio::test]
async fn the_time_of_the_answer_counts_as_age() -> anyhow::Result<()> {
    let upstream = slow_upstream(DELAY, reply).await?;
    with_proxies(
        vec![cached_proxy("localhost", &upstream)],
        |port| async move {
            let request = get("localhost", "");
            let answer = raw(port.socket_addr(), &request).await?;
            assert_eq!(values(&answer, "x-cache"), ["MISS"]);
            let answer = raw(port.socket_addr(), &request).await?;
            assert_eq!(values(&answer, "x-cache"), ["HIT"]);
            let age: u64 = values(&answer, "age").concat().parse()?;
            assert!(age >= DELAY.as_secs(), "{answer}");
            Ok(())
        },
    )
    .await
}
