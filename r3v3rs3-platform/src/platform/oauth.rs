//! The OAuth authorization of the GitLab and Gitea connections. An admin starts an authorization,
//! the provider sends the browser back to the public callback with a code, and the platform trades
//! the code for tokens. A token that expires is renewed with its refresh token before it is used.
//! The creation of a GitHub App returns to the same callback, see `github_app`.

use super::connections::connection_aad;
use super::provider::{Authorization, GrantError, Site, TokenGrant};
use super::store::{StoredConnection, StoredTokens};
use super::{Platform, not_found};
use crate::cdn::fetch::HttpClient;
use crate::clock::unix_ms;
use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use r3v3rs3_api::container::AppName;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::git_connection::{
    AuthorizeResponse, ConnectionStatus, GitConnectionEntry, GitProvider, ProviderUrl, RedirectUri,
};
use r3v3rs3_api::id::ShortId;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tracing::warn;

/// How long an authorization waits for the callback of the provider.
const AUTHORIZATION_LIFETIME: Duration = Duration::from_secs(600);

/// The most authorizations that wait at the same time. A new one drops the oldest.
const MAX_PENDING: usize = 64;

/// A token is renewed when it expires within this many milliseconds.
const RENEWAL_MARGIN_MS: u64 = 60_000;

/// An authorization or a GitHub App creation that waits for the callback of the provider.
pub(super) struct Pending {
    pub connection: ShortId,
    pub redirect_uri: RedirectUri,
    pub purpose: Purpose,
    /// The account of r3v3rs3 that started the authorization.
    pub username: String,
    pub client: Option<IpAddr>,
    pub created: Instant,
}

/// What the code of the callback completes.
pub(super) enum Purpose {
    /// The authorization of a GitLab or Gitea connection, with the PKCE verifier that only the
    /// token request reveals.
    Authorize { verifier: String },
    /// The creation of the GitHub App of a new connection.
    CreateApp { name: AppName, url: ProviderUrl },
}

/// The waiting authorizations by their `state`. Each state is used once.
#[derive(Default)]
pub(super) struct PendingAuthorizations(std::sync::Mutex<HashMap<String, Pending>>);

impl PendingAuthorizations {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        match self.0.lock() {
            Ok(pending) => pending,
            // The map stays valid when a holder panics.
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub(super) fn insert(&self, state: String, pending: Pending) {
        let mut map = self.lock();
        map.retain(|_, pending| pending.created.elapsed() < AUTHORIZATION_LIFETIME);
        if map.len() >= MAX_PENDING
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, pending)| pending.created)
                .map(|(state, _)| state.clone())
        {
            map.remove(&oldest);
        }
        map.insert(state, pending);
    }

    /// Removes the authorization of `state`. An expired authorization is not returned.
    fn take(&self, state: &str) -> Option<Pending> {
        self.lock()
            .remove(state)
            .filter(|pending| pending.created.elapsed() < AUTHORIZATION_LIFETIME)
    }

    pub(super) fn username(&self, state: &str) -> Option<String> {
        self.lock()
            .get(state)
            .filter(|pending| pending.created.elapsed() < AUTHORIZATION_LIFETIME)
            .map(|pending| pending.username.clone())
    }

    pub(super) fn drop_user(&self, username: &str) {
        let mut map = self.lock();
        map.retain(|_, pending| pending.username != username);
    }
}

/// A connection that an account of the provider authorized, or a new GitHub App connection.
#[derive(Debug)]
pub struct Authorized {
    pub entry: GitConnectionEntry,
    /// The account of r3v3rs3 that started the authorization.
    pub username: String,
    pub client: Option<IpAddr>,
    /// The installation page of a new GitHub App, which the browser opens next.
    pub install_url: Option<String>,
}

/// 32 random bytes in URL-safe base64.
pub(super) fn random_word() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

/// The S256 challenge of a PKCE verifier.
fn challenge_of(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Whether a token that expires at `expires_at` must be renewed before its use.
fn needs_renewal(expires_at: Option<u64>, now: u64) -> bool {
    expires_at.is_some_and(|at| now.saturating_add(RENEWAL_MARGIN_MS) >= at)
}

/// The sealed access token of a connection while it does not expire soon.
fn current_token(stored: &StoredConnection) -> Option<&[u8]> {
    stored
        .access_token
        .as_deref()
        .filter(|_| !needs_renewal(stored.expires_at, unix_ms()))
}

pub(super) fn provider_failed(err: impl Into<anyhow::Error>) -> anyhow::Error {
    Error::GitProviderFailed {
        reason: format!("{:#}", err.into()),
    }
    .into()
}

impl Platform {
    /// The HTTPS client of the provider APIs, built at its first use.
    pub(super) async fn http(&self) -> anyhow::Result<&HttpClient> {
        self.http
            .get_or_try_init(crate::cdn::fetch::build_client)
            .await
    }

    /// Starts an authorization and returns the page of the provider that the admin opens. A
    /// GitHub App is authorized by its installation, so its installation page opens.
    pub async fn authorize_git_connection(
        &self,
        id: ShortId,
        redirect_uri: &RedirectUri,
        username: &str,
        client: Option<IpAddr>,
    ) -> anyhow::Result<AuthorizeResponse> {
        let entry = self.git_connection(id).await?;
        if entry.provider == GitProvider::Github {
            return self.github_install_page(id).await;
        }
        let (state, verifier) = (random_word(), random_word());
        let authorization = Authorization {
            client_id: &entry.client_id,
            redirect_uri: redirect_uri.as_str(),
            state: &state,
            challenge: &challenge_of(&verifier),
        };
        let url = site(&entry).authorize_url(&authorization)?;
        let pending = Pending {
            connection: id,
            redirect_uri: redirect_uri.clone(),
            purpose: Purpose::Authorize { verifier },
            username: username.to_string(),
            client,
            created: Instant::now(),
        };
        self.pending.insert(state, pending);
        Ok(AuthorizeResponse { url })
    }

    /// Drops the authorization of `state`, because the provider reported an error.
    pub fn cancel_git_authorization(&self, state: &str) -> Option<ShortId> {
        self.pending.take(state).map(|pending| pending.connection)
    }

    /// The username of the account that started the pending Git authorization of `state`, if still waiting.
    pub fn pending_git_authorization_username(&self, state: &str) -> Option<String> {
        self.pending.username(state)
    }

    /// Drops any pending Git authorizations started by the account.
    pub fn cancel_git_authorizations_for_user(&self, username: &str) {
        self.pending.drop_user(username);
    }

    /// Trades the code of the callback for the tokens of the connection, or for a new GitHub App.
    /// `issuer` is the address that the provider named in the callback.
    pub async fn finish_git_authorization(
        &self,
        state: &str,
        code: &str,
        issuer: Option<&str>,
    ) -> anyhow::Result<Authorized> {
        let mut pending = self.pending.take(state).ok_or(Error::OauthStateInvalid)?;
        let purpose = std::mem::replace(
            &mut pending.purpose,
            Purpose::Authorize {
                verifier: String::new(),
            },
        );
        match purpose {
            Purpose::Authorize { verifier } => {
                self.finish_authorization(pending, &verifier, code, issuer)
                    .await
            }
            Purpose::CreateApp { name, url } => {
                self.finish_github_app(pending, name, url, code).await
            }
        }
    }

    async fn finish_authorization(
        &self,
        pending: Pending,
        verifier: &str,
        code: &str,
        issuer: Option<&str>,
    ) -> anyhow::Result<Authorized> {
        let entry = self.git_connection(pending.connection).await?;
        check_issuer(&entry, issuer)?;
        let (grant, account) = self.trade_code(&entry, &pending, verifier, code).await?;
        let tokens = self.seal_grant(entry.id, &grant, None)?;
        let redirect_uri = pending.redirect_uri.as_str();
        let stored = tokens.stored();
        if !self
            .store
            .connect_git_connection(entry.id, &account, redirect_uri, &stored)
            .await?
        {
            return Err(not_found(entry.id));
        }
        Ok(Authorized {
            entry: self.git_connection(entry.id).await?,
            username: pending.username,
            client: pending.client,
            install_url: None,
        })
    }

    /// Trades the code for tokens, and returns them with the account that owns them.
    async fn trade_code(
        &self,
        entry: &GitConnectionEntry,
        pending: &Pending,
        verifier: &str,
        code: &str,
    ) -> anyhow::Result<(TokenGrant, String)> {
        let secret = self.client_secret(entry.id).await?;
        let form = [
            ("client_id", entry.client_id.as_str()),
            ("client_secret", secret.as_str()),
            ("code", code),
            ("grant_type", "authorization_code"),
            ("redirect_uri", pending.redirect_uri.as_str()),
            ("code_verifier", verifier),
        ];
        let http = self.http().await?;
        let grant = site(entry)
            .grant(http, &form)
            .await
            .map_err(provider_failed)?;
        let account = site(entry)
            .account(http, &grant.access_token)
            .await
            .map_err(provider_failed)?;
        Ok((grant, account))
    }

    /// The access token of a connected connection, renewed when it expires soon.
    pub async fn git_access_token(
        &self,
        id: ShortId,
    ) -> anyhow::Result<(GitConnectionEntry, String)> {
        let entry = self.git_connection(id).await?;
        if entry.status != ConnectionStatus::Connected {
            return Err(Error::GitConnectionNotConnected { id }.into());
        }
        let stored = self.connection_secrets(id).await?;
        let token = match current_token(&stored) {
            Some(sealed) => self.open_connection_value(id, "access_token", sealed)?,
            None => self.renew_git_token(&entry).await?,
        };
        Ok((entry, token))
    }

    /// Renews the access token, or asks a GitHub App for a token of its installation. One renewal
    /// runs at a time, so a second caller finds the token that the first stored.
    async fn renew_git_token(&self, entry: &GitConnectionEntry) -> anyhow::Result<String> {
        let _renewal = self.renewing.lock().await;
        let id = entry.id;
        let stored = self.connection_secrets(id).await?;
        if let Some(sealed) = current_token(&stored) {
            return self.open_connection_value(id, "access_token", sealed);
        }
        if entry.provider == GitProvider::Github {
            return self.renew_installation_token(entry).await;
        }
        let Some(ref sealed_refresh) = stored.refresh_token else {
            return self
                .expire(entry, None, "the connection has no refresh token")
                .await;
        };
        self.perform_git_token_renewal(entry, &stored, sealed_refresh)
            .await
    }

    async fn perform_git_token_renewal(
        &self,
        entry: &GitConnectionEntry,
        stored: &StoredConnection,
        sealed_refresh: &[u8],
    ) -> anyhow::Result<String> {
        let id = entry.id;
        let refresh = self.open_connection_value(id, "refresh_token", sealed_refresh)?;
        let secret = self.client_secret(id).await?;
        let redirect_uri = stored.redirect_uri.as_deref().unwrap_or_default();
        let form = [
            ("client_id", entry.client_id.as_str()),
            ("client_secret", secret.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.as_str()),
            ("redirect_uri", redirect_uri),
        ];
        match site(entry).grant(self.http().await?, &form).await {
            Ok(grant) => {
                let tokens = self.seal_grant(id, &grant, Some(sealed_refresh.to_vec()))?;
                let renewed = self
                    .store
                    .renew_git_tokens(id, &tokens.stored(), Some(sealed_refresh))
                    .await?;
                if !renewed {
                    return self.current_stored_token(id).await;
                }
                Ok(grant.access_token)
            }
            Err(GrantError::Refused(reason)) => {
                self.expire(entry, Some(sealed_refresh), &reason).await
            }
            Err(GrantError::Failed(err)) => Err(provider_failed(err)),
        }
    }

    /// Reads the decrypted access token from storage if it is still valid.
    pub(super) async fn current_stored_token(&self, id: ShortId) -> anyhow::Result<String> {
        let stored = self.connection_secrets(id).await?;
        if let Some(sealed) = current_token(&stored) {
            return self.open_connection_value(id, "access_token", sealed);
        }
        Err(Error::GitConnectionNotConnected { id }.into())
    }

    /// Marks a connection expired after the provider refused its tokens.
    pub(super) async fn expire(
        &self,
        entry: &GitConnectionEntry,
        current_refresh: Option<&[u8]>,
        reason: &str,
    ) -> anyhow::Result<String> {
        warn!(
            connection = %entry.id,
            reason,
            "the Git provider refused the token renewal, so the connection needs a new authorization"
        );
        let expired = self
            .store
            .expire_git_connection(entry.id, current_refresh)
            .await?;
        if !expired {
            return self.current_stored_token(entry.id).await;
        }
        Err(Error::GitConnectionNotConnected { id: entry.id }.into())
    }

    /// Seals the tokens of a grant. A renewal without a new refresh token keeps the old one.
    fn seal_grant(
        &self,
        id: ShortId,
        grant: &TokenGrant,
        old_refresh: Option<Vec<u8>>,
    ) -> anyhow::Result<SealedTokens> {
        let access_aad = connection_aad(id, "access_token");
        let refresh_aad = connection_aad(id, "refresh_token");
        let refresh = match &grant.refresh_token {
            Some(token) => Some(self.keys().seal(&refresh_aad, token.as_bytes())?),
            None => old_refresh,
        };
        Ok(SealedTokens {
            access: self
                .keys()
                .seal(&access_aad, grant.access_token.as_bytes())?,
            refresh,
            expires_at: grant
                .expires_in
                .map(|seconds| unix_ms().saturating_add(seconds.saturating_mul(1000))),
        })
    }

    pub(super) async fn connection_secrets(
        &self,
        id: ShortId,
    ) -> anyhow::Result<super::store::StoredConnection> {
        self.store
            .git_connection_secrets(id)
            .await?
            .ok_or_else(|| not_found(id))
    }

    async fn client_secret(&self, id: ShortId) -> anyhow::Result<String> {
        let stored = self.connection_secrets(id).await?;
        self.open_connection_value(id, "client_secret", &stored.client_secret)
    }

    fn open_connection_value(
        &self,
        id: ShortId,
        field: &str,
        sealed: &[u8],
    ) -> anyhow::Result<String> {
        let value = self.keys().open(&connection_aad(id, field), sealed)?;
        String::from_utf8(value).with_context(|| format!("the {field} is not UTF-8"))
    }
}

/// Refuses the code of another provider. All connections share one callback, so a hostile provider
/// could send the browser to an honest one and get the code of that provider (RFC 9700 section
/// 4.4). A provider that names no issuer passes.
fn check_issuer(entry: &GitConnectionEntry, issuer: Option<&str>) -> Result<(), Error> {
    let Some(issuer) = issuer else {
        return Ok(());
    };
    let parse = |address: &str| url::Url::parse(address.trim_end_matches('/'));
    let own = entry.url.to_string();
    if matches!((parse(issuer), parse(&own)), (Ok(issuer), Ok(own)) if issuer == own) {
        return Ok(());
    }
    warn!(
        connection = %entry.id,
        issuer,
        "another provider answered the authorization of the Git connection"
    );
    Err(Error::OauthStateInvalid)
}

/// The provider of a connection at its address.
pub(super) fn site(entry: &GitConnectionEntry) -> Site<'_> {
    Site {
        provider: entry.provider,
        url: &entry.url,
    }
}

/// The sealed tokens of a grant.
struct SealedTokens {
    access: Vec<u8>,
    refresh: Option<Vec<u8>>,
    expires_at: Option<u64>,
}

impl SealedTokens {
    fn stored(&self) -> StoredTokens<'_> {
        StoredTokens {
            access_token: &self.access,
            refresh_token: self.refresh.as_deref(),
            expires_at: self.expires_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{TempDir, platform};
    use super::*;
    use mockito::{Matcher, Mock, ServerGuard};
    use r3v3rs3_api::git_connection::{GitConnectionRequest, GitProvider};
    use std::sync::Arc;

    const CALLBACK: &str = "https://r3v3rs3.example.com/oauth/git/callback";

    struct Setup {
        platform: Arc<Platform>,
        server: ServerGuard,
        id: ShortId,
        _dir: TempDir,
    }

    /// A platform with a Gitea connection on a mock server.
    async fn setup() -> anyhow::Result<Setup> {
        let (platform, dir) = platform().await?;
        let server = mockito::Server::new_async().await;
        let request = GitConnectionRequest {
            name: "team".parse()?,
            provider: GitProvider::Gitea,
            url: Some(server.url().parse()?),
            client_id: "client-id".into(),
            client_secret: Some("client-secret".into()),
        };
        let id = platform.add_git_connection(request, 1).await?.id;
        Ok(Setup {
            platform,
            server,
            id,
            _dir: dir,
        })
    }

    fn token_body(access: &str, refresh: Option<&str>, expires_in: u64) -> String {
        serde_json::json!({
            "access_token": access,
            "refresh_token": refresh,
            "token_type": "bearer",
            "expires_in": expires_in,
        })
        .to_string()
    }

    async fn token_mock(server: &mut ServerGuard, form: Vec<Matcher>, body: String) -> Mock {
        server
            .mock("POST", "/login/oauth/access_token")
            .match_body(Matcher::AllOf(form))
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await
    }

    fn field(name: &str, value: &str) -> Matcher {
        Matcher::UrlEncoded(name.into(), value.into())
    }

    /// Authorizes the connection with the code `code` and an access token that expires in
    /// `expires_in` seconds.
    async fn connect(setup: &mut Setup, expires_in: u64) -> anyhow::Result<Authorized> {
        let redirect: RedirectUri = CALLBACK.parse()?;
        let started = setup
            .platform
            .authorize_git_connection(setup.id, &redirect, "admin", None)
            .await?;
        let url = url::Url::parse(&started.url)?;
        let query = url.query_pairs().collect::<HashMap<_, _>>();
        assert_eq!(query["client_id"], "client-id");
        assert_eq!(query["redirect_uri"], CALLBACK);
        assert_eq!(query["code_challenge_method"], "S256");
        let state = query["state"].to_string();
        let form = vec![
            field("grant_type", "authorization_code"),
            field("code", "the-code"),
            field("client_secret", "client-secret"),
            field("redirect_uri", CALLBACK),
            Matcher::Regex("code_verifier=[A-Za-z0-9_-]{43}".into()),
        ];
        let body = token_body("access-1", Some("refresh-1"), expires_in);
        let token = token_mock(&mut setup.server, form, body).await;
        let user = setup
            .server
            .mock("GET", "/api/v1/user")
            .match_header("authorization", "Bearer access-1")
            .with_body(r#"{"login":"alice"}"#)
            .create_async()
            .await;
        let issuer = setup.server.url();
        let authorized = setup
            .platform
            .finish_git_authorization(&state, "the-code", Some(&issuer))
            .await?;
        token.assert_async().await;
        user.assert_async().await;
        let again = setup
            .platform
            .finish_git_authorization(&state, "the-code", None)
            .await;
        assert!(matches!(
            again.unwrap_err().downcast::<Error>()?,
            Error::OauthStateInvalid
        ));
        Ok(authorized)
    }

    #[tokio::test]
    async fn an_authorization_stores_the_tokens_once() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let authorized = connect(&mut setup, 3600).await?;
        assert_eq!(authorized.username, "admin");
        assert_eq!(authorized.entry.status, ConnectionStatus::Connected);
        assert_eq!(authorized.entry.account.as_deref(), Some("alice"));
        let (_, token) = setup.platform.git_access_token(setup.id).await?;
        assert_eq!(token, "access-1");
        let stored = setup.platform.connection_secrets(setup.id).await?;
        let sealed = stored.access_token.context("token")?;
        assert!(!sealed.windows(8).any(|w| w == b"access-1"));
        Ok(())
    }

    /// RFC 9207 section 2.4 and RFC 9700 section 4.4: the client compares the issuer of the answer
    /// with the provider that it asked, and does not send the code of another one. The attack: a
    /// hostile Git server sends the browser of the admin to the page of an honest one, so that the
    /// code of the honest one arrives here for the hostile connection.
    #[tokio::test]
    async fn the_code_of_another_provider_is_not_sent() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let token = setup
            .server
            .mock("POST", "/login/oauth/access_token")
            .expect(0)
            .create_async()
            .await;
        let redirect: RedirectUri = CALLBACK.parse()?;
        for issuer in ["https://git.example.com", "", "not a url"] {
            let started = setup
                .platform
                .authorize_git_connection(setup.id, &redirect, "admin", None)
                .await?;
            let url = url::Url::parse(&started.url)?;
            let query = url.query_pairs().collect::<HashMap<_, _>>();
            let err = setup
                .platform
                .finish_git_authorization(&query["state"], "the-code", Some(issuer))
                .await
                .unwrap_err();
            assert!(matches!(err.downcast::<Error>()?, Error::OauthStateInvalid));
        }
        token.assert_async().await;
        let entry = setup.platform.git_connection(setup.id).await?;
        assert_ne!(entry.status, ConnectionStatus::Connected);
        Ok(())
    }

    #[tokio::test]
    async fn an_unknown_state_is_refused() -> anyhow::Result<()> {
        let setup = setup().await?;
        let err = setup
            .platform
            .finish_git_authorization("forged", "code", None)
            .await
            .unwrap_err();
        assert!(matches!(err.downcast::<Error>()?, Error::OauthStateInvalid));
        Ok(())
    }

    #[tokio::test]
    async fn a_token_that_expires_soon_is_renewed_once() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        connect(&mut setup, 30).await?;
        let form = vec![
            field("grant_type", "refresh_token"),
            field("refresh_token", "refresh-1"),
            field("redirect_uri", CALLBACK),
        ];
        let renewal = token_mock(&mut setup.server, form, token_body("access-2", None, 3600))
            .await
            .expect(1);
        let (first, second) = tokio::join!(
            setup.platform.git_access_token(setup.id),
            setup.platform.git_access_token(setup.id)
        );
        assert_eq!(first?.1, "access-2");
        assert_eq!(second?.1, "access-2");
        renewal.assert_async().await;
        // A renewal without a new refresh token keeps the old one.
        let stored = setup.platform.connection_secrets(setup.id).await?;
        let refresh = stored.refresh_token.context("refresh token")?;
        let opened = setup
            .platform
            .open_connection_value(setup.id, "refresh_token", &refresh)?;
        assert_eq!(opened, "refresh-1");
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_renewal_expires_the_connection() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        connect(&mut setup, 30).await?;
        setup
            .server
            .mock("POST", "/login/oauth/access_token")
            .with_status(400)
            .with_body(r#"{"error":"invalid_grant"}"#)
            .create_async()
            .await;
        let err = setup.platform.git_access_token(setup.id).await.unwrap_err();
        assert!(matches!(
            err.downcast::<Error>()?,
            Error::GitConnectionNotConnected { .. }
        ));
        let entry = setup.platform.git_connection(setup.id).await?;
        assert_eq!(entry.status, ConnectionStatus::Expired);
        let stored = setup.platform.connection_secrets(setup.id).await?;
        assert!(stored.access_token.is_none() && stored.refresh_token.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_rate_limited_renewal_keeps_the_connection() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        connect(&mut setup, 30).await?;
        setup
            .server
            .mock("POST", "/login/oauth/access_token")
            .with_status(429)
            .with_body("rate limited")
            .create_async()
            .await;
        let err = setup.platform.git_access_token(setup.id).await.unwrap_err();
        assert!(err.to_string().contains("429"));
        let entry = setup.platform.git_connection(setup.id).await?;
        assert_eq!(entry.status, ConnectionStatus::Connected);
        let stored = setup.platform.connection_secrets(setup.id).await?;
        assert!(stored.access_token.is_some() && stored.refresh_token.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_stale_renewal_does_not_expire_new_tokens() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        connect(&mut setup, 3600).await?;
        let entry = setup.platform.git_connection(setup.id).await?;
        let stale_refresh = b"stale-refresh-token";
        let token = setup
            .platform
            .expire(&entry, Some(stale_refresh), "stale renewal")
            .await?;
        assert_eq!(token, "access-1");
        let entry_after = setup.platform.git_connection(setup.id).await?;
        assert_eq!(entry_after.status, ConnectionStatus::Connected);
        Ok(())
    }

    #[tokio::test]
    async fn cancel_git_authorizations_for_user_drops_only_matching_user() -> anyhow::Result<()> {
        let setup = setup().await?;
        let redirect: RedirectUri = CALLBACK.parse()?;
        let auth_admin = setup
            .platform
            .authorize_git_connection(setup.id, &redirect, "admin", None)
            .await?;
        let auth_other = setup
            .platform
            .authorize_git_connection(setup.id, &redirect, "other", None)
            .await?;
        let state_admin = url::Url::parse(&auth_admin.url)?
            .query_pairs()
            .find(|(k, _)| k == "state")
            .context("admin state")?
            .1
            .to_string();
        let state_other = url::Url::parse(&auth_other.url)?
            .query_pairs()
            .find(|(k, _)| k == "state")
            .context("other state")?
            .1
            .to_string();

        assert_eq!(
            setup
                .platform
                .pending_git_authorization_username(&state_admin),
            Some("admin".to_string())
        );
        assert_eq!(
            setup
                .platform
                .pending_git_authorization_username(&state_other),
            Some("other".to_string())
        );

        setup.platform.cancel_git_authorizations_for_user("admin");

        assert_eq!(
            setup
                .platform
                .pending_git_authorization_username(&state_admin),
            None
        );
        assert_eq!(
            setup
                .platform
                .pending_git_authorization_username(&state_other),
            Some("other".to_string())
        );
        Ok(())
    }

    #[test]
    fn the_challenge_is_the_sha256_of_the_verifier() {
        // The example of RFC 7636, appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            challenge_of(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(random_word().len(), 43);
        assert!(needs_renewal(Some(1_000), 950));
        assert!(!needs_renewal(Some(100_000), 1_000));
        assert!(!needs_renewal(None, u64::MAX));
    }
}
