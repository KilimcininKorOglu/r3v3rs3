//! The panel accounts. Only an admin reads or changes them.

use super::RpcMethod;
use crate::accounts::{Caller, Permission};
use crate::audit::AuditRecord;
use crate::clock::unix_ms;
use crate::config::account::new_account;
use crate::server::state::ServerState;
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::auth::{
    Account, AccountCreated, AccountInfo, AccountUpdate, ApiToken, ApiTokenCreated, ApiTokenInfo,
    LoginMethod, LoginRequest, LoginResponse, MIN_PASSWORD_LENGTH, NewAccount, PasskeyCredential,
    PasskeyInfo, Reauthentication, Role, TokenScope,
};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use rand::distr::{Alphanumeric, SampleString};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};

pub use r3v3rs3_api::auth::{MAX_USERNAME_LENGTH, validate_username};

pub struct GetAccountList;

impl RpcMethod for GetAccountList {
    type Output = Vec<AccountInfo>;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let accounts = state.storage.load_accounts().await?;
        let mut list = accounts
            .into_iter()
            .map(|(username, account)| AccountInfo {
                username,
                role: account.role,
                proxies: account.proxies,
                totp: account.totp.is_some(),
                passkeys: account
                    .passkeys
                    .into_iter()
                    .map(|pk| PasskeyInfo {
                        id: pk.id,
                        name: pk.name,
                        created_at: pk.created_at,
                    })
                    .collect(),
                tokens: account
                    .tokens
                    .into_iter()
                    .map(|tok| ApiTokenInfo {
                        id: tok.id,
                        name: tok.name,
                        scope: tok.scope,
                        created_at: tok.created_at,
                    })
                    .collect(),
            })
            .collect::<Vec<_>>();
        list.sort_by(|a, b| a.username.cmp(&b.username));
        Ok(list)
    }
}

pub struct AddAccount {
    pub account: NewAccount,
}

impl RpcMethod for AddAccount {
    type Output = AccountCreated;
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Admin;

    /// The account starts with the current time as its last change, so a session of a removed
    /// account with the same username stays invalid.
    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let NewAccount {
            username,
            password,
            role,
            proxies,
            totp,
        } = self.account;
        validate_username(&username)?;
        validate_scope(state, role, proxies.as_ref())?;
        let mut account = hash_account(password, totp).await?;
        account.role = role;
        account.proxies = proxies;
        account.credentials_changed_at = unix_ms();
        let totp_secret = account.totp.clone();
        state
            .edit_accounts(move |accounts| {
                if accounts.contains_key(&username) {
                    return Err(Error::AccountExists { username });
                }
                accounts.insert(username, account);
                Ok(true)
            })
            .await?;
        Ok(AccountCreated { totp_secret })
    }

    fn audit(&self) -> Option<AuditRecord> {
        let account = &self.account;
        let summary = scope_summary(account.role, account.proxies.as_ref());
        Some(account_record(
            AuditAction::CreateAccount,
            &account.username,
            summary,
        ))
    }
}

async fn hash_optional_password(password: Option<String>) -> Result<Option<String>, Error> {
    match password {
        Some(password) => Ok(Some(hash_account(password, false).await?.password)),
        None => Ok(None),
    }
}

/// The proof that the caller knows the password, and the TOTP code when TOTP is on, of its own
/// account. Only `Reauthenticate` creates it, so a method that takes it cannot run without the
/// check.
pub struct Reauthenticated {
    username: String,
}

pub enum ReauthenticateOutcome {
    Confirmed(Reauthenticated),
    WrongPassword,
    WrongTotpCode,
}

/// Checks the password and the TOTP code of the account that sends the request. The caller of
/// this method counts the failures.
pub struct Reauthenticate {
    pub confirmation: Reauthentication,
}

impl RpcMethod for Reauthenticate {
    type Output = ReauthenticateOutcome;
    const PERMISSION: Permission = Permission::Read;

    async fn call_with_caller(
        self,
        state: &mut ServerState,
        caller: &Caller,
    ) -> Result<Self::Output, Error> {
        let Reauthentication {
            current_password,
            totp_code,
        } = self.confirmation;
        let username = caller.username.clone();
        let password = LoginMethod::Password {
            password: current_password.unwrap_or_default(),
        };
        match verify_method(state, &username, password).await? {
            Some(LoginResponse::Success) => {
                return Ok(ReauthenticateOutcome::Confirmed(Reauthenticated {
                    username,
                }));
            }
            Some(LoginResponse::TotpRequired) => {}
            None => return Ok(ReauthenticateOutcome::WrongPassword),
        }
        let totp = LoginMethod::Totp {
            token: totp_code.unwrap_or_default(),
        };
        match verify_method(state, &username, totp).await? {
            Some(LoginResponse::Success) => Ok(ReauthenticateOutcome::Confirmed(Reauthenticated {
                username,
            })),
            _ => Ok(ReauthenticateOutcome::WrongTotpCode),
        }
    }
}

/// The answer of the storage to one sign-in method, or `None` when the password or the code is
/// wrong.
async fn verify_method(
    state: &ServerState,
    username: &str,
    method: LoginMethod,
) -> Result<Option<LoginResponse>, Error> {
    let request = LoginRequest {
        username: username.to_string(),
        method,
        insecure: false,
    };
    let public_url = state.config().public_url.as_ref();
    match state.storage.verify_account(request, public_url).await {
        Ok(response) => Ok(Some(response)),
        Err(Error::InvalidLoginCredentials) => Ok(None),
        Err(err) => Err(err),
    }
}

pub struct UpdateAccount {
    /// The account that sends the change.
    pub actor: String,
    pub username: String,
    pub update: AccountUpdate,
    /// Needed when the account changes its own password.
    pub reauthenticated: Option<Reauthenticated>,
}

impl UpdateAccount {
    /// An account keeps its own role, and changes its own password only with the proof that it
    /// knows the current one.
    fn check_own_update(&self) -> Result<(), Error> {
        if self.actor != self.username {
            return Ok(());
        }
        if !self.update.role.is_admin() {
            return Err(Error::CannotChangeOwnAccount);
        }
        let proven = self
            .reauthenticated
            .as_ref()
            .is_some_and(|proof| proof.username == self.actor);
        if self.update.password.is_some() && !proven {
            return Err(Error::InvalidLoginCredentials);
        }
        Ok(())
    }
}

impl RpcMethod for UpdateAccount {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        self.check_own_update()?;
        let AccountUpdate {
            role,
            proxies,
            password,
            confirmation: _,
        } = self.update;
        validate_scope(state, role, proxies.as_ref())?;
        let password = hash_optional_password(password).await?;
        let is_admin = role.is_admin();
        let username = self.username;
        let username_clone = username.clone();
        state
            .edit_accounts(move |accounts| {
                let account =
                    accounts
                        .get_mut(&username)
                        .ok_or_else(|| Error::AccountNotFound {
                            username: username.clone(),
                        })?;
                apply_update(account, role, proxies, password);
                ensure_admin_remains(accounts)?;
                Ok(true)
            })
            .await?;
        if !is_admin {
            state
                .platform()
                .cancel_git_authorizations_for_user(&username_clone);
        }
        Ok(())
    }

    fn audit(&self) -> Option<AuditRecord> {
        let update = &self.update;
        let mut summary = scope_summary(update.role, update.proxies.as_ref());
        if update.password.is_some() {
            summary.push_str(" password=changed");
        }
        Some(account_record(
            AuditAction::UpdateAccount,
            &self.username,
            summary,
        ))
    }
}

pub struct DeleteAccount {
    /// The account that sends the change.
    pub actor: String,
    pub username: String,
}

impl RpcMethod for DeleteAccount {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        if self.actor == self.username {
            return Err(Error::CannotChangeOwnAccount);
        }
        let username = self.username;
        let username_clone = username.clone();
        state
            .edit_accounts(move |accounts| {
                if accounts.remove(&username).is_none() {
                    return Err(Error::AccountNotFound { username });
                }
                ensure_admin_remains(accounts)?;
                Ok(true)
            })
            .await?;
        state
            .platform()
            .cancel_git_authorizations_for_user(&username_clone);
        Ok(())
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::DeleteAccount).id(&self.username))
    }
}

/// Adds a passkey to the account of the proof. The sessions and the tokens of the account stay
/// valid, because the proof already keeps a stolen session from adding one.
pub struct RegisterPasskey {
    pub reauthenticated: Reauthenticated,
    pub credential: PasskeyCredential,
}

impl RpcMethod for RegisterPasskey {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Read;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let username = self.reauthenticated.username;
        let credential = self.credential;
        state
            .edit_accounts(move |accounts| {
                let account =
                    accounts
                        .get_mut(&username)
                        .ok_or_else(|| Error::AccountNotFound {
                            username: username.clone(),
                        })?;
                account.passkeys.retain(|p| p.id != credential.id);
                account.passkeys.push(credential);
                Ok(true)
            })
            .await?;
        Ok(())
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(account_record(
            AuditAction::RegisterPasskey,
            &self.reauthenticated.username,
            self.credential.name.clone(),
        ))
    }
}

/// Deletes a passkey of the account of the proof. Another person may hold the deleted passkey, so
/// the sessions and the tokens that started before the deletion end.
pub struct DeletePasskey {
    pub reauthenticated: Reauthenticated,
    pub credential_id: String,
}

impl RpcMethod for DeletePasskey {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Read;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let username = self.reauthenticated.username;
        let credential_id = self.credential_id;
        state
            .edit_accounts(move |accounts| {
                let account =
                    accounts
                        .get_mut(&username)
                        .ok_or_else(|| Error::AccountNotFound {
                            username: username.clone(),
                        })?;
                let prev_len = account.passkeys.len();
                account.passkeys.retain(|p| p.id != credential_id);
                if account.passkeys.len() == prev_len {
                    return Err(Error::IdNotFound { id: credential_id });
                }
                account.credentials_changed_at = unix_ms();
                Ok(true)
            })
            .await?;
        Ok(())
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(account_record(
            AuditAction::DeletePasskey,
            &self.reauthenticated.username,
            self.credential_id.clone(),
        ))
    }
}

pub struct CreateApiToken {
    pub username: String,
    pub name: String,
    pub scope: TokenScope,
}

impl RpcMethod for CreateApiToken {
    type Output = ApiTokenCreated;
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Read;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let username = self.username;
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err(Error::InvalidTokenName { name: self.name });
        }
        let scope = self.scope;
        let raw_token = format!("r3v_{}", Alphanumeric.sample_string(&mut rand::rng(), 32));
        let token_hash = hex::encode(Sha256::digest(raw_token.as_bytes()));
        let id = format!("{:08x}", rand::random::<u32>());
        let created_at = unix_ms();

        let token_entry = ApiToken {
            id: id.clone(),
            name: name.clone(),
            token_hash,
            scope,
            created_at,
        };

        let token_id = id.clone();
        state
            .edit_accounts(move |accounts| {
                let account =
                    accounts
                        .get_mut(&username)
                        .ok_or_else(|| Error::AccountNotFound {
                            username: username.clone(),
                        })?;
                if scope == TokenScope::Edit && account.role == Role::Viewer {
                    return Err(Error::Forbidden);
                }
                account.tokens.retain(|t| t.id != token_id);
                account.tokens.push(token_entry);
                Ok(true)
            })
            .await?;

        Ok(ApiTokenCreated {
            id,
            name,
            scope,
            token: raw_token,
            created_at,
        })
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(account_record(
            AuditAction::CreateToken,
            &self.username,
            self.name.clone(),
        ))
    }
}

pub struct DeleteApiToken {
    pub username: String,
    pub token_id: String,
}

impl RpcMethod for DeleteApiToken {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Read;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let username = self.username;
        let token_id = self.token_id;
        state
            .edit_accounts(move |accounts| {
                let account =
                    accounts
                        .get_mut(&username)
                        .ok_or_else(|| Error::AccountNotFound {
                            username: username.clone(),
                        })?;
                let prev_len = account.tokens.len();
                account.tokens.retain(|t| t.id != token_id);
                if account.tokens.len() == prev_len {
                    return Err(Error::IdNotFound { id: token_id });
                }
                Ok(true)
            })
            .await?;
        Ok(())
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(account_record(
            AuditAction::DeleteToken,
            &self.username,
            self.token_id.clone(),
        ))
    }
}

fn account_record(action: AuditAction, username: &str, summary: String) -> AuditRecord {
    AuditRecord::new(action).id(username).summary(summary)
}

/// The role and the proxy list of an account for the audit log.
fn scope_summary(role: Role, proxies: Option<&BTreeSet<ShortId>>) -> String {
    let role = format!("{role:?}").to_lowercase();
    match proxies {
        Some(proxies) => {
            let ids = proxies.iter().map(ToString::to_string).collect::<Vec<_>>();
            format!("role={role} proxies={}", ids.join(","))
        }
        None => format!("role={role}"),
    }
}

/// An admin sees every proxy, so only the other roles take a proxy list.
/// An admin has no proxy list, and every proxy of a list exists, so a mistyped id does not
/// leave the account with a scope that matches nothing.
fn validate_scope(
    state: &ServerState,
    role: Role,
    proxies: Option<&BTreeSet<ShortId>>,
) -> Result<(), Error> {
    check_scope(role, proxies, |id| state.proxies.get(id).is_some())
}

fn check_scope(
    role: Role,
    proxies: Option<&BTreeSet<ShortId>>,
    exists: impl Fn(ShortId) -> bool,
) -> Result<(), Error> {
    if role.is_admin() && proxies.is_some() {
        return Err(Error::InvalidAccountScope);
    }
    let missing = proxies.into_iter().flatten().find(|id| !exists(**id));
    match missing {
        Some(id) => Err(Error::UnknownScopeProxy { id: id.to_string() }),
        None => Ok(()),
    }
}

/// Checks the password length and hashes the password on a blocking thread, because the hash
/// takes CPU time.
async fn hash_account(password: String, totp: bool) -> Result<Account, Error> {
    if password.chars().count() < MIN_PASSWORD_LENGTH {
        return Err(Error::PasswordTooShort {
            min: MIN_PASSWORD_LENGTH,
        });
    }
    tokio::task::spawn_blocking(move || new_account(&password, totp))
        .await
        .map_err(|_| Error::FailedToHashPassword)?
        .map_err(|_| Error::FailedToHashPassword)
}

/// Applies the change, and records the time of the change when the role, the proxy list or the
/// password changes. A new password also removes the passkeys, because a passkey that another
/// person added would still open the account.
fn apply_update(
    account: &mut Account,
    role: Role,
    proxies: Option<BTreeSet<ShortId>>,
    password: Option<String>,
) {
    let changed = account.role != role || account.proxies != proxies || password.is_some();
    account.role = role;
    account.proxies = proxies;
    if let Some(password) = password {
        account.password = password;
        account.passkeys.clear();
    }
    if changed {
        account.credentials_changed_at = unix_ms();
    }
}

fn ensure_admin_remains(accounts: &HashMap<String, Account>) -> Result<(), Error> {
    if accounts.values().any(|account| account.role.is_admin()) {
        Ok(())
    } else {
        Err(Error::LastAdmin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(role: Role) -> Account {
        Account {
            password: "$argon2id$hash".into(),
            role,
            ..Default::default()
        }
    }

    #[test]
    fn usernames_without_separators_are_valid() {
        assert!(validate_username("editor.1@example").is_ok());
        let long = "a".repeat(MAX_USERNAME_LENGTH + 1);
        for username in [
            "",
            "a:b",
            "a/b",
            "a b",
            "a\tb",
            long.as_str(),
            "version",
            "Version",
            "VERSION",
        ] {
            assert!(
                matches!(
                    validate_username(username),
                    Err(Error::InvalidUsername { .. })
                ),
                "{username}"
            );
        }
    }

    #[test]
    fn only_a_role_without_admin_rights_takes_a_proxy_list() {
        let proxies = BTreeSet::from(["web".parse::<ShortId>().unwrap()]);
        let all = |_| true;
        assert!(check_scope(Role::Editor, Some(&proxies), all).is_ok());
        assert!(check_scope(Role::Admin, None, all).is_ok());
        assert!(matches!(
            check_scope(Role::Admin, Some(&proxies), all),
            Err(Error::InvalidAccountScope)
        ));
        assert!(matches!(
            check_scope(Role::Editor, Some(&proxies), |_| false),
            Err(Error::UnknownScopeProxy { .. })
        ));
    }

    #[test]
    fn at_least_one_admin_remains() {
        let mut accounts = HashMap::from([
            ("admin".to_string(), account(Role::Admin)),
            ("viewer".to_string(), account(Role::Viewer)),
        ]);
        assert!(ensure_admin_remains(&accounts).is_ok());
        accounts.remove("admin");
        assert!(matches!(
            ensure_admin_remains(&accounts),
            Err(Error::LastAdmin)
        ));
    }

    #[test]
    fn an_update_records_its_time_only_when_the_account_changes() {
        let mut viewer = account(Role::Viewer);
        apply_update(&mut viewer, Role::Viewer, None, None);
        assert_eq!(viewer.credentials_changed_at, 0);

        apply_update(
            &mut viewer,
            Role::Viewer,
            None,
            Some("$argon2id$new".into()),
        );
        assert_eq!(viewer.password, "$argon2id$new");
        assert!(viewer.credentials_changed_at > 0);

        let mut editor = account(Role::Editor);
        apply_update(&mut editor, Role::Viewer, None, None);
        assert_eq!(editor.role, Role::Viewer);
        assert!(editor.credentials_changed_at > 0);
    }

    #[tokio::test]
    async fn a_short_password_is_rejected_before_the_hash() {
        let result = hash_account("1234567".into(), false).await;
        assert!(matches!(
            result,
            Err(Error::PasswordTooShort {
                min: MIN_PASSWORD_LENGTH
            })
        ));
        let account = hash_account("12345678".into(), true).await.unwrap();
        assert!(account.password.starts_with("$argon2"));
        assert!(account.totp.is_some());
    }
}
