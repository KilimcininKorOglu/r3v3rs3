//! RFC 9110 section 11.6.1: a server that generates a 401 response sends `WWW-Authenticate` with
//! at least one challenge. A sign-in with a form and a cookie has no registered scheme, so
//! r3v3rs3 names it `Cookie`; `Basic` would open the password dialog of the browser.

use super::{ok, proxy, upstream, with_proxies};
use r3v3rs3_api::{
    policy::{AuthPolicy, OidcAuth},
    proxy::HttpProxy,
};
use reqwest::{Response, header::WWW_AUTHENTICATE};

fn assert_challenge(response: &Response) {
    assert_eq!(response.status(), 401);
    let challenges = response.headers().get_all(WWW_AUTHENTICATE);
    let challenges: Vec<_> = challenges.iter().collect();
    assert_eq!(challenges, ["Cookie realm=\"r3v3rs3\""]);
}

#[tokio::test]
async fn a_session_sign_in_names_its_challenge() -> anyhow::Result<()> {
    let upstream = upstream(|_| ok("", "secret")).await?;
    let session = HttpProxy {
        auth: AuthPolicy::Session,
        ..proxy("localhost", &upstream)
    };
    with_proxies(vec![session], |port| async move {
        let client = reqwest::Client::new();
        let refused = client.post(port.http_url("/")).send().await?;
        assert_challenge(&refused);

        let sign_in = client
            .post(port.http_url("/.r3v3rs3/auth/login"))
            .form(&[("username", "nobody"), ("password", "wrong")]);
        assert_challenge(&sign_in.send().await?);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_oidc_sign_in_names_its_challenge() -> anyhow::Result<()> {
    let upstream = upstream(|_| ok("", "secret")).await?;
    let oidc = HttpProxy {
        auth: AuthPolicy::Oidc(Box::new(OidcAuth {
            issuer_url: String::new(),
            authorization_url: "https://idp.example.com/authorize".into(),
            token_url: "https://idp.example.com/token".into(),
            userinfo_url: String::new(),
            client_id: "client".into(),
            client_secret: "secret".into(),
            client_secret_set: true,
            scopes: vec!["openid".into()],
            allowed_emails: vec!["alice@example.com".into()],
        })),
        ..proxy("localhost", &upstream)
    };
    with_proxies(vec![oidc], |port| async move {
        let request = reqwest::Client::new().post(port.http_url("/"));
        assert_challenge(&request.send().await?);
        Ok(())
    })
    .await
}
