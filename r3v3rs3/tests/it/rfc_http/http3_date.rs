//! RFC 9110 section 6.6.1: a recipient with a clock adds `Date` to a response without one when it
//! forwards the response.

use super::{ok, upstream, with_http3};

const UPSTREAM_DATE: &str = "Tue, 15 Nov 1994 08:12:31 GMT";

fn reply(head: &str) -> String {
    if head.starts_with("GET /dated ") {
        ok(&format!("Date: {UPSTREAM_DATE}\r\n"), "ok")
    } else {
        ok("", "ok")
    }
}

#[tokio::test]
async fn an_http3_response_has_a_date() -> anyhow::Result<()> {
    let upstream = upstream(reply).await?;
    with_http3(&upstream, |mut client, url| async move {
        let mut stream = client.get(&url, &[]).await?;
        let response = stream.recv_response().await?;
        let dates: Vec<_> = response.headers().get_all("date").iter().collect();
        assert_eq!(dates.len(), 1, "{:?}", response.headers());
        assert!(dates[0].to_str()?.ends_with(" GMT"));

        let mut stream = client.get(&format!("{url}dated"), &[]).await?;
        let response = stream.recv_response().await?;
        let dates: Vec<_> = response.headers().get_all("date").iter().collect();
        assert_eq!(dates, [UPSTREAM_DATE]);
        Ok(())
    })
    .await
}
