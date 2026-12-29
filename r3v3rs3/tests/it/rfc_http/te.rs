//! RFC 9110 section 10.1.4: a sender of `TE` also names it in `Connection`, so the next server does
//! not forward it. HTTP/2 has no `Connection` (RFC 9113 section 8.2.2).

use super::{echo, http2_client, proxy, upstream, values, with_proxies};

#[tokio::test]
async fn te_is_a_connection_option_of_an_http1_upstream() -> anyhow::Result<()> {
    let upstream = upstream(echo).await?;
    with_proxies(vec![proxy("localhost", &upstream)], |port| async move {
        let client = http2_client()?;
        let request = client.get(port.http_url("/")).header("te", "trailers");
        let received = request.send().await?.text().await?;
        assert_eq!(values(&received, "te"), ["trailers"], "{received}");
        let options = values(&received, "connection").join(",").to_lowercase();
        let mut options = options.split(',').map(str::trim);
        assert!(options.any(|option| option == "te"), "{received}");

        let received = client.get(port.http_url("/")).send().await?.text().await?;
        assert!(values(&received, "te").is_empty(), "{received}");
        assert!(values(&received, "connection").is_empty(), "{received}");
        Ok(())
    })
    .await
}
