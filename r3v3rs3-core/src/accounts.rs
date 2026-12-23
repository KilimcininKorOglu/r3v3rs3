//! The accounts without their secrets. The admin API and the proxy authentication check them on
//! each request, so a change of a role or a proxy list applies to the sessions that already
//! started.

use crate::sessions::SessionRecord;
use r3v3rs3_api::auth::{Account, Role, TokenScope};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::event::ServerEvent;
use r3v3rs3_api::id::ShortId;
use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;

/// What an RPC method needs from the account that calls it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Read,
    /// Changes the proxies. An editor with a proxy list changes only the proxies of its list.
    EditProxies,
    /// Changes the ports, the certificates and the ACME entries.
    Edit,
    /// Reads or changes the settings, and runs the internal methods of the admin API.
    Admin,
}

/// The account of an admin API request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub username: String,
    pub role: Role,
    /// The proxies that the account sees. `None` means every proxy.
    pub proxies: Option<BTreeSet<ShortId>>,
    /// The IP address of the client of the request, for the audit log.
    pub client: Option<IpAddr>,
}

impl Caller {
    /// The admin API itself, for example before the sign-in of an account.
    pub fn system() -> Self {
        Self {
            username: String::new(),
            role: Role::Admin,
            proxies: None,
            client: None,
        }
    }

    pub fn authorize(&self, permission: Permission) -> Result<(), Error> {
        if self.allows(permission) {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }

    /// The deployment platform has no app lists yet, so an account with a proxy list gets no
    /// access to it.
    pub fn authorize_platform(&self, permission: Permission) -> Result<(), Error> {
        if self.proxies.is_some() {
            return Err(Error::Forbidden);
        }
        self.authorize(permission)
    }

    pub fn can_see(&self, proxy: ShortId) -> bool {
        self.proxies
            .as_ref()
            .is_none_or(|proxies| proxies.contains(&proxy))
    }

    /// A proxy that the account does not see does not exist for the account.
    pub fn ensure_visible(&self, proxy: ShortId) -> Result<(), Error> {
        if self.can_see(proxy) {
            Ok(())
        } else {
            Err(Error::IdNotFound {
                id: proxy.to_string(),
            })
        }
    }

    /// The part of a server event that the account sees. Only an admin gets the settings.
    pub fn visible_event(&self, event: ServerEvent) -> Option<ServerEvent> {
        match event {
            ServerEvent::AppConfigUpdated { .. } if !self.role.is_admin() => None,
            ServerEvent::ProxiesUpdated { mut entries } => {
                entries.retain(|entry| self.can_see(entry.id));
                Some(ServerEvent::ProxiesUpdated { entries })
            }
            ServerEvent::ProxyStatusUpdated { id, .. } if !self.can_see(id) => None,
            event => Some(event),
        }
    }

    fn allows(&self, permission: Permission) -> bool {
        match permission {
            Permission::Read => true,
            Permission::EditProxies => self.role != Role::Viewer,
            Permission::Edit => {
                self.role.is_admin() || (self.role == Role::Editor && self.proxies.is_none())
            }
            Permission::Admin => self.role.is_admin(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountTokenEntry {
    pub id: String,
    pub name: String,
    pub token_hash: String,
    pub scope: TokenScope,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountEntry {
    pub role: Role,
    /// The proxies that the account sees. `None` means every proxy.
    pub proxies: Option<BTreeSet<ShortId>>,
    pub credentials_changed_at: u64,
    pub passkey_ids: Vec<String>,
    pub tokens: Vec<AccountTokenEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountDirectory {
    accounts: HashMap<String, AccountEntry>,
}

fn to_millis(timestamp: u64) -> u64 {
    if timestamp > 0 && timestamp < 10_000_000_000 {
        timestamp * 1000
    } else {
        timestamp
    }
}

impl AccountDirectory {
    pub fn new(accounts: &HashMap<String, Account>) -> Self {
        let accounts = accounts
            .iter()
            .map(|(name, account)| {
                let entry = AccountEntry {
                    role: account.role,
                    proxies: account.proxies.clone(),
                    credentials_changed_at: account.credentials_changed_at,
                    passkey_ids: account.passkeys.iter().map(|pk| pk.id.clone()).collect(),
                    tokens: account
                        .tokens
                        .iter()
                        .map(|tok| AccountTokenEntry {
                            id: tok.id.clone(),
                            name: tok.name.clone(),
                            token_hash: tok.token_hash.clone(),
                            scope: tok.scope,
                            created_at: tok.created_at,
                        })
                        .collect(),
                };
                (name.clone(), entry)
            })
            .collect();
        Self { accounts }
    }

    pub fn get(&self, username: &str) -> Option<&AccountEntry> {
        self.accounts.get(username)
    }

    pub fn find_by_passkey(&self, credential_id: &str) -> Option<String> {
        self.accounts.iter().find_map(|(name, entry)| {
            if entry.passkey_ids.iter().any(|id| id == credential_id) {
                Some(name.clone())
            } else {
                None
            }
        })
    }

    /// Resolves an API token to its caller. A read token gets viewer permissions; an edit token
    /// gets the account's permissions. Tokens created before the last credentials change have none.
    pub fn token_caller(&self, token_hash: &str) -> Option<Caller> {
        self.accounts.iter().find_map(|(name, entry)| {
            let token = entry.tokens.iter().find(|t| t.token_hash == token_hash)?;
            if to_millis(token.created_at) < to_millis(entry.credentials_changed_at) {
                return None;
            }
            let role = match token.scope {
                TokenScope::Read => Role::Viewer,
                TokenScope::Edit => entry.role,
            };
            Some(Caller {
                username: name.clone(),
                role,
                proxies: entry.proxies.clone(),
                client: None,
            })
        })
    }

    /// The caller of an admin session. A session of a removed account, or a session that started
    /// before the last change of the account, has none.
    pub fn caller(&self, session: &SessionRecord) -> Option<Caller> {
        self.account_caller(&session.subject, session.started_at)
    }

    /// True when the account sees the proxy and did not change after `started_at`.
    pub fn can_open(&self, username: &str, started_at: u64, proxy: ShortId) -> bool {
        self.account_caller(username, started_at)
            .is_some_and(|caller| caller.can_see(proxy))
    }

    fn account_caller(&self, username: &str, started_at: u64) -> Option<Caller> {
        let entry = self.get(username)?;
        (to_millis(started_at) >= to_millis(entry.credentials_changed_at)).then(|| Caller {
            username: username.to_string(),
            role: entry.role,
            proxies: entry.proxies.clone(),
            client: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_directory_keeps_the_role_and_the_proxies_of_each_account() {
        let proxies = Some(BTreeSet::from(["web".parse::<ShortId>().unwrap()]));
        let accounts = HashMap::from([(
            "editor".to_string(),
            Account {
                password: "$argon2id$hash".into(),
                role: Role::Editor,
                proxies: proxies.clone(),
                credentials_changed_at: 7,
                ..Default::default()
            },
        )]);
        let directory = AccountDirectory::new(&accounts);
        let expected = AccountEntry {
            role: Role::Editor,
            proxies,
            credentials_changed_at: 7,
            passkey_ids: Vec::new(),
            tokens: Vec::new(),
        };
        assert_eq!(directory.get("editor"), Some(&expected));
        assert_eq!(directory.get("admin"), None);
    }

    #[test]
    fn a_session_before_the_last_account_change_has_no_caller() {
        let accounts = HashMap::from([(
            "viewer".to_string(),
            Account {
                role: Role::Viewer,
                credentials_changed_at: 100,
                ..Default::default()
            },
        )]);
        let directory = AccountDirectory::new(&accounts);
        let session = |subject: &str, started_at| SessionRecord {
            subject: subject.to_string(),
            started_at,
            account: None,
            binding: None,
        };
        let expected = Caller {
            username: "viewer".to_string(),
            role: Role::Viewer,
            proxies: None,
            client: None,
        };
        assert_eq!(directory.caller(&session("viewer", 100)), Some(expected));
        assert_eq!(directory.caller(&session("viewer", 99)), None);
        assert_eq!(directory.caller(&session("removed", 100)), None);
    }

    #[test]
    fn a_session_in_same_second_before_account_change_is_rejected() {
        let accounts = HashMap::from([(
            "viewer".to_string(),
            Account {
                role: Role::Viewer,
                credentials_changed_at: 1_700_000_000_500,
                ..Default::default()
            },
        )]);
        let directory = AccountDirectory::new(&accounts);
        let session = |started_at| SessionRecord {
            subject: "viewer".to_string(),
            started_at,
            account: None,
            binding: None,
        };
        assert_eq!(directory.caller(&session(1_700_000_000_100)), None);
        assert!(directory.caller(&session(1_700_000_000_800)).is_some());
    }

    #[test]
    fn an_account_with_a_proxy_list_gets_only_the_events_of_its_proxies() {
        let web = "web".parse::<ShortId>().unwrap();
        let other = "other".parse::<ShortId>().unwrap();
        let entry = |id| r3v3rs3_api::proxy::ProxyEntry {
            id,
            proxy: Default::default(),
            source: None,
            status: None,
        };
        let viewer = Caller {
            username: "viewer".to_string(),
            role: Role::Viewer,
            proxies: Some(BTreeSet::from([web])),
            client: None,
        };
        let config = ServerEvent::AppConfigUpdated {
            config: Default::default(),
        };
        assert!(viewer.visible_event(config.clone()).is_none());
        assert!(Caller::system().visible_event(config).is_some());

        let proxies = ServerEvent::ProxiesUpdated {
            entries: vec![entry(web), entry(other)],
        };
        let Some(ServerEvent::ProxiesUpdated { entries }) = viewer.visible_event(proxies) else {
            panic!("the proxy list event is missing");
        };
        assert_eq!(entries, vec![entry(web)]);
        assert!(viewer.ensure_visible(web).is_ok());
        assert!(matches!(
            viewer.ensure_visible(other),
            Err(Error::IdNotFound { .. })
        ));
    }

    #[test]
    fn each_role_gets_its_permissions() {
        let caller = |role, proxies: Option<BTreeSet<ShortId>>| Caller {
            username: "user".to_string(),
            role,
            proxies,
            client: None,
        };
        let restricted = Some(BTreeSet::from(["web".parse::<ShortId>().unwrap()]));
        let cases = [
            (caller(Role::Admin, None), [true, true, true, true]),
            (caller(Role::Editor, None), [true, true, true, false]),
            (
                caller(Role::Editor, restricted.clone()),
                [true, true, false, false],
            ),
            (
                caller(Role::Viewer, restricted),
                [true, false, false, false],
            ),
        ];
        let permissions = [
            Permission::Read,
            Permission::EditProxies,
            Permission::Edit,
            Permission::Admin,
        ];
        for (caller, allowed) in cases {
            for (permission, allowed) in permissions.into_iter().zip(allowed) {
                let result = caller.authorize(permission);
                let expected = if allowed {
                    result.is_ok()
                } else {
                    matches!(result, Err(Error::Forbidden))
                };
                assert!(expected, "{caller:?} {permission:?}");
            }
        }
    }

    #[test]
    fn an_account_with_a_proxy_list_gets_no_platform_access() {
        let restricted = Caller {
            username: "user".to_string(),
            role: Role::Editor,
            proxies: Some(BTreeSet::from(["web".parse::<ShortId>().unwrap()])),
            client: None,
        };
        assert!(matches!(
            restricted.authorize_platform(Permission::Read),
            Err(Error::Forbidden)
        ));
        let viewer = Caller {
            role: Role::Viewer,
            proxies: None,
            ..restricted
        };
        assert!(viewer.authorize_platform(Permission::Read).is_ok());
        assert!(matches!(
            viewer.authorize_platform(Permission::Edit),
            Err(Error::Forbidden)
        ));
    }

    #[test]
    fn api_token_caller_matches_scope_and_role() {
        use r3v3rs3_api::auth::ApiToken;

        let accounts = HashMap::from([
            (
                "admin_user".to_string(),
                Account {
                    role: Role::Admin,
                    tokens: vec![
                        ApiToken {
                            id: "t1".into(),
                            name: "Read".into(),
                            token_hash: "hash_read".into(),
                            scope: TokenScope::Read,
                            created_at: 100,
                        },
                        ApiToken {
                            id: "t2".into(),
                            name: "Edit".into(),
                            token_hash: "hash_edit".into(),
                            scope: TokenScope::Edit,
                            created_at: 100,
                        },
                    ],
                    ..Default::default()
                },
            ),
            (
                "editor_user".to_string(),
                Account {
                    role: Role::Editor,
                    tokens: vec![ApiToken {
                        id: "t3".into(),
                        name: "Edit".into(),
                        token_hash: "hash_ed2".into(),
                        scope: TokenScope::Edit,
                        created_at: 100,
                    }],
                    ..Default::default()
                },
            ),
        ]);
        let dir = AccountDirectory::new(&accounts);

        // Read token always yields Role::Viewer
        let read_caller = dir.token_caller("hash_read").unwrap();
        assert_eq!(read_caller.username, "admin_user");
        assert_eq!(read_caller.role, Role::Viewer);

        // Edit token for admin yields Role::Admin
        let edit_admin_caller = dir.token_caller("hash_edit").unwrap();
        assert_eq!(edit_admin_caller.username, "admin_user");
        assert_eq!(edit_admin_caller.role, Role::Admin);

        // Edit token for editor yields Role::Editor
        let edit_editor_caller = dir.token_caller("hash_ed2").unwrap();
        assert_eq!(edit_editor_caller.username, "editor_user");
        assert_eq!(edit_editor_caller.role, Role::Editor);

        // Unknown token yields None
        assert!(dir.token_caller("unknown_hash").is_none());

        // Token created before credentials change is invalidated
        let stale_accounts = HashMap::from([(
            "admin_user".to_string(),
            Account {
                role: Role::Admin,
                credentials_changed_at: 200,
                tokens: vec![ApiToken {
                    id: "t1".into(),
                    name: "Read".into(),
                    token_hash: "hash_stale".into(),
                    scope: TokenScope::Read,
                    created_at: 100,
                }],
                ..Default::default()
            },
        )]);
        let stale_dir = AccountDirectory::new(&stale_accounts);
        assert!(stale_dir.token_caller("hash_stale").is_none());
    }
}
