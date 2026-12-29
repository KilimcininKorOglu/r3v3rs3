//! RFC 9114 section 4.2: a message with connection-specific fields is malformed, and `TE` holds no
//! other value than `trailers`. Section 4.1.2: a malformed request is a stream error of the type
//! `H3_MESSAGE_ERROR`, and the connection goes on.

use super::{ok, upstream, with_http3};
use h3::error::{Code, StreamError};

const MALFORMED: [(&str, &str); 7] = [
    ("connection", "x-a"),
    ("keep-alive", "timeout=5"),
    ("proxy-connection", "close"),
    ("transfer-encoding", "chunked"),
    ("upgrade", "websocket"),
    ("te", "gzip"),
    ("te", "trailers, gzip"),
];

#[tokio::test]
async fn an_http3_request_with_connection_headers_is_malformed() -> anyhow::Result<()> {
    let upstream = upstream(|_| ok("", "ok")).await?;
    with_http3(&upstream, |mut client, url| async move {
        for header in MALFORMED {
            let mut stream = client.get(&url, &[header]).await?;
            let answer = stream.recv_response().await;
            assert!(
                matches!(
                    answer,
                    Err(StreamError::RemoteTerminate { code, .. }) if code == Code::H3_MESSAGE_ERROR
                ),
                "{header:?}: {answer:?}"
            );
        }
        let mut stream = client.get(&url, &[("te", "trailers")]).await?;
        assert_eq!(stream.recv_response().await?.status(), 200);
        Ok(())
    })
    .await
}
