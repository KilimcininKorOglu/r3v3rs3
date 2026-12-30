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
