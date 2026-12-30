//! The mandatory rules of the OAuth RFCs for the authorization server and the MCP endpoint. Each
//! test names the section that its expected values come from.

use super::*;
use reqwest::header::{HeaderMap, LOCATION, PRAGMA, WWW_AUTHENTICATE};

/// Sends the form to the token endpoint and returns the status, the headers and the JSON answer.
async fn token_answer(
    addr: SocketAddr,
    form: &[(&str, &str)],
) -> anyhow::Result<(StatusCode, HeaderMap, Value)> {
    let response = Client::new()
        .post(format!("http://{addr}/oauth/token"))
        .form(form)
        .send()
        .await?;
    let (status, headers) = (response.status(), response.headers().clone());
    let text = response.text().await?;
    let body = serde_json::from_str(&text).with_context(|| format!("{status}: {text}"))?;
    Ok((status, headers, body))
}

/// RFC 9728 section 3.1 puts the path of the resource after the well-known name, section 2 names
/// the bearer methods, and section 3.3 needs the URL of the resource in the document. RFC 8414
/// section 2: without `token_endpoint_auth_methods_supported` a client must assume
/// `client_secret_basic`, which this server does not support.
#[tokio::test]
async fn the_metadata_follows_its_rfcs() -> anyhow::Result<()> {
    let dir = TempDir::new("mcp-rfc-metadata")?;
    with_admin(&dir.0, |addr| async move {
        let client = Client::new();
        let origin = format!("http://{addr}");
        let server = format!("{origin}/.well-known/oauth-authorization-server");
        let server: Value = client.get(server).send().await?.json().await?;
        let methods = &server["token_endpoint_auth_methods_supported"];
        assert_eq!(methods, &json!(["none"]));

        let url = format!("{origin}/.well-known/oauth-protected-resource/api/mcp");
        let response = client.get(&url).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        let resource: Value = response.json().await?;
        assert_eq!(resource["resource"], json!(format!("{origin}/api/mcp")));
        assert_eq!(resource["bearer_methods_supported"], json!(["header"]));

        let refused = client.post(format!("{origin}/api/mcp")).send().await?;
        let challenge = refused.headers()[WWW_AUTHENTICATE].to_str()?;
        let named = format!("resource_metadata=\"{url}\"");
        assert!(challenge.contains(&named), "{challenge}");
        Ok(())
    })
    .await
}

/// RFC 7591 section 3.2.1: the answer returns all registered metadata under the names of the
/// request. Section 3.2.2: a refusal is `400` with an `error` code.
#[tokio::test]
async fn a_registration_answer_follows_its_rfc() -> anyhow::Result<()> {
    let dir = TempDir::new("mcp-rfc-register")?;
    with_admin(&dir.0, |addr| async move {
        let url = format!("http://{addr}/oauth/register");
        let client = Client::new();
        let refused = [
            (json!({ "client_name": "x" }), "invalid_redirect_uri"),
            (
                json!({ "redirect_uris": ["https://client.example.com/"], "client_name": 7 }),
                "invalid_client_metadata",
            ),
        ];
        for (body, expected) in refused {
            let answer = client.post(&url).json(&body).send().await?;
            assert_eq!(answer.status(), StatusCode::BAD_REQUEST, "{body}");
            let answer: Value = answer.json().await?;
            assert_eq!(answer["error"], json!(expected), "{body}: {answer}");
        }

        let request = json!({
            "redirect_uris": ["https://client.example.com/callback"],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
        });
        let answer = client.post(&url).json(&request).send().await?;
        assert_eq!(answer.status(), StatusCode::CREATED);
        let answer: Value = answer.json().await?;
        for field in ["redirect_uris", "grant_types", "response_types"] {
            assert_eq!(answer[field], request[field], "{field}: {answer}");
        }
        Ok(())
    })
    .await
}

/// RFC 6749 section 10.4: a refresh token stays bound to its client. The refused request does not
/// end the grant. Section 5.1: an answer with a token carries `Pragma: no-cache`.
#[tokio::test]
async fn a_refresh_token_works_only_for_its_client() -> anyhow::Result<()> {
    let dir = TempDir::new("mcp-rfc-refresh")?;
    with_admin(&dir.0, |addr| async move {
        let (_, refresh) = obtain_tokens_in_flow(addr).await?;
        let form = |client| {
            [
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.as_str()),
                ("client_id", client),
            ]
        };
        let (status, _, body) = token_answer(addr, &form("another-client")).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], json!("invalid_grant"));

        let (status, _, body) = token_answer(addr, &form(CLIENT_ID)).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        Ok(())
    })
    .await
}

/// RFC 6749 section 5.1.
#[tokio::test]
async fn a_token_answer_is_not_cached_by_an_old_cache() -> anyhow::Result<()> {
    let dir = TempDir::new("mcp-rfc-pragma")?;
    with_admin(&dir.0, |addr| async move {
        let (_, refresh) = obtain_tokens_in_flow(addr).await?;
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.as_str()),
        ];
        let (status, headers, body) = token_answer(addr, &form).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers.get(PRAGMA).context("no Pragma")?, "no-cache");
        Ok(())
    })
    .await
}

/// RFC 6749 section 3.2: a parameter without a value counts as omitted and a parameter comes only
/// once. Section 5.2: each refusal is `400` with an `error` code.
#[tokio::test]
async fn a_malformed_token_request_is_an_invalid_request() -> anyhow::Result<()> {
    let dir = TempDir::new("mcp-rfc-token")?;
    with_admin(&dir.0, |addr| async move {
        let code = ("grant_type", "authorization_code");
        let cases: [&[(&str, &str)]; 4] = [
            &[
                code,
                ("code", ""),
                ("redirect_uri", REDIRECT_URI),
                ("client_id", CLIENT_ID),
                ("code_verifier", "x"),
            ],
            &[("grant_type", "refresh_token"), ("refresh_token", "")],
            &[("code", "x")],
            &[code, code],
        ];
        let mut failures = Vec::new();
        for form in cases {
            let (status, _, body) = token_answer(addr, form).await?;
            if status != StatusCode::BAD_REQUEST || body["error"] != json!("invalid_request") {
                failures.push(format!("{form:?}: {status} {body}"));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
        Ok(())
    })
    .await
}

/// RFC 9110 section 11.1: the name of the authentication scheme is case-insensitive. RFC 6750
/// section 3.1: a refused token is `invalid_token`, and a request without one gets no error code.
#[tokio::test]
async fn the_bearer_scheme_has_no_case() -> anyhow::Result<()> {
    let dir = TempDir::new("mcp-rfc-bearer")?;
    with_admin(&dir.0, |addr| async move {
        let token = access_token(&addr).await?;
        let get = |path: &str, value: String| {
            let request = Client::new().get(format!("http://{addr}{path}"));
            request.header("authorization", value).send()
        };
        for path in ["/api/ports", "/api/metrics", "/api/mcp"] {
            let upper = get(path, format!("Bearer {token}")).await?.status();
            let lower = get(path, format!("bearer {token}")).await?.status();
            assert_ne!(upper, StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(lower, upper, "{path}");
        }
        Ok(())
    })
    .await
}

/// RFC 6750 section 3.1: a refused token is `invalid_token`, and a request without a token gets no
/// error code.
#[tokio::test]
async fn a_refused_token_is_named_in_the_challenge() -> anyhow::Result<()> {
    let dir = TempDir::new("mcp-rfc-challenge")?;
    with_admin(&dir.0, |addr| async move {
        let url = format!("http://{addr}/api/mcp");
        let anonymous = Client::new().post(&url).send().await?;
        let challenge = anonymous.headers()[WWW_AUTHENTICATE].to_str()?;
        assert!(!challenge.contains("error="), "{challenge}");
        let refused = Client::new()
            .post(&url)
            .bearer_auth("unknown")
            .send()
            .await?;
        let challenge = refused.headers()[WWW_AUTHENTICATE].to_str()?;
        assert!(challenge.contains("error=\"invalid_token\""), "{challenge}");
        Ok(())
    })
    .await
}
