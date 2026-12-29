//! RFC 9112 section 3.2.4: a client that asks for the options of a whole server sends only `*` as
//! the request target. r3v3rs3 is the client of the upstream server.

use super::{echo, proxy, raw, split, upstream, with_proxies};

#[tokio::test]
async fn an_options_request_for_the_server_keeps_its_asterisk() -> anyhow::Result<()> {
    let upstream = upstream(echo).await?;
    let proxies = vec![
        proxy("localhost", &upstream),
        proxy("base.test", &format!("{upstream}base/")),
    ];
    with_proxies(proxies, |port| async move {
        for (host, target, expected) in [
            ("localhost", "*", "*"),
            ("base.test", "*", "*"),
            ("localhost", "/*", "/*"),
            ("base.test", "/a", "/base/a"),
        ] {
            let request =
                format!("OPTIONS {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            let answer = raw(port.socket_addr(), &request).await?;
            let line = split(&answer).1.lines().next();
            let expected = format!("OPTIONS {expected} HTTP/1.1");
            assert_eq!(line, Some(expected.as_str()), "{answer}");
        }
        Ok(())
    })
    .await
}
