//! Admin accounts: an Argon2 password hash, an optional TOTP secret, and WebAuthn passkeys.

use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD},
};
use r3v3rs3_api::auth::{Account, LoginMethod, LoginRequest, LoginResponse, PasskeyCredential};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::git_connection::PublicUrl;
use std::collections::HashMap;
use std::sync::LazyLock;
use totp_rs::{Builder, Secret, Totp};
use tracing::error;

/// Hash that the password of an unknown user is verified against, so the response time does not
/// reveal which usernames exist.
static UNKNOWN_USER_HASH: LazyLock<Option<String>> =
    LazyLock::new(|| match Argon2::default().hash_password(b"") {
        Ok(hash) => Some(hash.to_string()),
        Err(err) => {
            error!(%err, "failed to hash the unknown user password");
            None
        }
    });

fn dummy_verify_password(password: &str) {
    if let Some(hash) = UNKNOWN_USER_HASH.as_ref() {
        let _ = Argon2::default().verify_password(password.as_bytes(), hash.as_str());
    }
}

pub fn new_account(password: &str, totp: bool) -> anyhow::Result<Account> {
    let password = Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|_| anyhow::anyhow!("failed to hash password"))?
        .to_string();
    Ok(Account {
        password,
        totp: totp.then(|| Totp::default().secret().to_base32()),
        credentials_changed_at: crate::clock::unix_ms(),
        ..Default::default()
    })
}

/// Checks a login request against stored accounts and updates passkey counter if needed. The
/// public address of the panel decides where a passkey signs in; without it the stored origin of
/// the passkey does.
pub fn verify_and_update(
    accounts: &mut HashMap<String, Account>,
    request: LoginRequest,
    public_url: Option<&PublicUrl>,
) -> Result<(LoginResponse, bool), Error> {
    match request.method {
        LoginMethod::Password { password } => {
            let Some(account) = accounts.get(&request.username) else {
                dummy_verify_password(&password);
                return Err(Error::InvalidLoginCredentials);
            };
            let response = verify_password(account, &password)?;
            Ok((response, false))
        }
        LoginMethod::Totp { token } => {
            let account = accounts
                .get_mut(&request.username)
                .ok_or(Error::InvalidLoginCredentials)?;
            let response = verify_totp(&request.username, account, &token)?;
            Ok((response, true))
        }
        LoginMethod::Passkey {
            credential_id,
            authenticator_data,
            client_data_json,
            signature,
        } => {
            let account = find_account_for_passkey(accounts, &request.username, &credential_id)?;
            verify_passkey_credential(
                account,
                &credential_id,
                &authenticator_data,
                &client_data_json,
                &signature,
                public_url,
            )
        }
    }
}

fn find_account_for_passkey<'a>(
    accounts: &'a mut HashMap<String, Account>,
    username: &str,
    credential_id: &str,
) -> Result<&'a mut Account, Error> {
    if !username.is_empty() {
        return accounts
            .get_mut(username)
            .ok_or(Error::InvalidLoginCredentials);
    }
    accounts
        .values_mut()
        .find(|acc| acc.passkeys.iter().any(|pk| pk.id == credential_id))
        .ok_or(Error::InvalidLoginCredentials)
}

fn verify_password(account: &Account, password: &str) -> Result<LoginResponse, Error> {
    if let Err(err) =
        Argon2::default().verify_password(password.as_bytes(), account.password.as_str())
    {
        error!(%err, "failed to verify password: {err}");
        return Err(Error::InvalidLoginCredentials);
    }
    if account.totp.is_some() {
        return Ok(LoginResponse::TotpRequired);
    }
    Ok(LoginResponse::Success)
}

fn verify_totp(name: &str, account: &mut Account, token: &str) -> Result<LoginResponse, Error> {
    let Some(encoded) = &account.totp else {
        error!(%name, "totp not found: {name}");
        return Err(Error::InvalidLoginCredentials);
    };
    let secret = Secret::try_from_base32(encoded).map_err(|_| Error::InvalidLoginCredentials)?;
    let totp = Builder::new().with_secret(secret).build_noncompliant();
    let Some(step) = totp.check_current(token) else {
        return Err(Error::InvalidLoginCredentials);
    };
    if step <= account.totp_step {
        error!(%name, step, last_step = account.totp_step, "totp code replay rejected");
        return Err(Error::InvalidLoginCredentials);
    }
    account.totp_step = step;
    Ok(LoginResponse::Success)
}

/// The TOTP code that the account accepts now, for the sign-in tests. `None` when the account has
/// no TOTP secret.
#[cfg(any(test, feature = "test-util"))]
pub fn current_totp_code(account: &Account) -> Option<String> {
    Some(test_totp(account)?.generate_current().to_string())
}

/// The TOTP code of the next time step. The account accepts it early, so a test that used the
/// current code does not wait for another one.
#[cfg(any(test, feature = "test-util"))]
pub fn next_totp_code(account: &Account) -> Option<String> {
    let totp = test_totp(account)?;
    Some(totp.generate(totp.next_step_current()).to_string())
}

#[cfg(any(test, feature = "test-util"))]
fn test_totp(account: &Account) -> Option<Totp> {
    let secret = Secret::try_from_base32(account.totp.as_ref()?).ok()?;
    Some(Builder::new().with_secret(secret).build_noncompliant())
}

pub fn decode_base64_or_hex(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim().trim_end_matches('=');
    if let Ok(bytes) = hex::decode(trimmed) {
        return Some(bytes);
    }
    if let Ok(bytes) = URL_SAFE_NO_PAD.decode(trimmed) {
        return Some(bytes);
    }
    STANDARD_NO_PAD.decode(trimmed).ok()
}

pub fn decode_p256_public_key(input: &str) -> Option<Vec<u8>> {
    let bytes = decode_base64_or_hex(input)?;
    if bytes.len() == 65 && bytes[0] == 0x04 {
        Some(bytes)
    } else if bytes.len() == 91 && bytes[26] == 0x04 {
        Some(bytes[26..].to_vec())
    } else {
        None
    }
}

fn check_auth_data(
    auth_data: &[u8],
    stored_counter: u32,
    expected_rp_id: &str,
) -> Result<u32, Error> {
    let Some((rp_id_hash, &[flags, c0, c1, c2, c3])) =
        auth_data.get(..37).and_then(|data| data.split_last_chunk())
    else {
        error!("authenticator data too short: {}", auth_data.len());
        return Err(Error::InvalidLoginCredentials);
    };
    let expected_hash =
        aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, expected_rp_id.as_bytes());
    if rp_id_hash != expected_hash.as_ref() {
        error!("rpIdHash mismatch in authenticator data");
        return Err(Error::InvalidLoginCredentials);
    }
    if (flags & 0x01) == 0 {
        error!("user present (UP) flag not set");
        return Err(Error::InvalidLoginCredentials);
    }
    let counter = u32::from_be_bytes([c0, c1, c2, c3]);
    if stored_counter > 0 && counter > 0 && counter <= stored_counter {
        error!(
            stored_counter,
            counter, "replay or cloned authenticator detected"
        );
        return Err(Error::InvalidLoginCredentials);
    }
    Ok(counter)
}

fn verify_p256_signature(
    public_key_text: &str,
    auth_data: &[u8],
    client_data: &[u8],
    sig_bytes: &[u8],
) -> Result<(), Error> {
    let pk_bytes = decode_p256_public_key(public_key_text).ok_or_else(|| {
        error!("invalid stored passkey public key");
        Error::InvalidLoginCredentials
    })?;

    let client_hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, client_data);
    let mut signed_message = Vec::with_capacity(auth_data.len() + 32);
    signed_message.extend_from_slice(auth_data);
    signed_message.extend_from_slice(client_hash.as_ref());

    let verifier = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &pk_bytes);
    verifier.verify(&signed_message, sig_bytes).map_err(|err| {
        error!(%err, "passkey signature verification failed");
        Error::InvalidLoginCredentials
    })
}

/// The origin of an address as a browser writes it, such as `https://panel.example.com` for
/// `https://PANEL.example.com:443/r3`.
pub fn url_origin(address: &str) -> Option<String> {
    let origin = url::Url::parse(address).ok()?.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// Checks that the browser signed on a page of the panel, and gives the RP ID of that page. The
/// address of the panel never comes from the request: a page that asks the owner for the passkey
/// and sends the answer to the panel also writes the headers of that request.
fn check_passkey_origin(
    credential: &PasskeyCredential,
    client_data: &[u8],
    public_url: Option<&PublicUrl>,
) -> Result<String, Error> {
    let expected = match public_url {
        Some(address) => url_origin(address.as_str()),
        None => credential.origin.clone(),
    };
    let Some(expected) = expected else {
        error!("the address of the passkey is unknown: add the passkey again or set public_url");
        return Err(Error::InvalidLoginCredentials);
    };
    let client_data: serde_json::Value =
        serde_json::from_slice(client_data).map_err(|_| Error::InvalidLoginCredentials)?;
    if client_data["origin"].as_str() != Some(expected.as_str()) {
        error!(%expected, "the passkey was used at another address than the panel");
        return Err(Error::InvalidLoginCredentials);
    }
    url::Url::parse(&expected)
        .ok()
        .and_then(|url| url.host_str().map(Into::into))
        .ok_or(Error::InvalidLoginCredentials)
}

fn verify_passkey_credential(
    account: &mut Account,
    credential_id: &str,
    auth_data_b64: &str,
    client_data_b64: &str,
    sig_b64: &str,
    public_url: Option<&PublicUrl>,
) -> Result<(LoginResponse, bool), Error> {
    let credential = account
        .passkeys
        .iter_mut()
        .find(|pk| pk.id == credential_id)
        .ok_or(Error::InvalidLoginCredentials)?;

    let auth_data = decode_base64_or_hex(auth_data_b64).ok_or(Error::InvalidLoginCredentials)?;
    let client_data =
        decode_base64_or_hex(client_data_b64).ok_or(Error::InvalidLoginCredentials)?;
    let sig_bytes = decode_base64_or_hex(sig_b64).ok_or(Error::InvalidLoginCredentials)?;

    let rp_id = check_passkey_origin(credential, &client_data, public_url)?;
    let counter = check_auth_data(&auth_data, credential.counter, &rp_id)?;
    verify_p256_signature(&credential.public_key, &auth_data, &client_data, &sig_bytes)?;

    let updated = if counter > credential.counter {
        credential.counter = counter;
        true
    } else {
        false
    };
    Ok((LoginResponse::Success, updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use serde_json::{Value, json};

    /// The address of the panel in the browser of the owner.
    const ORIGIN: &str = "http://localhost:46492";

    /// An authenticator with one passkey of the account `admin`.
    struct Authenticator {
        key: EcdsaKeyPair,
        accounts: HashMap<String, Account>,
    }

    impl Authenticator {
        /// The panel stored the passkey with this origin.
        fn new(origin: Option<&str>) -> anyhow::Result<Self> {
            let key = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING)?;
            let passkey = PasskeyCredential {
                id: "key".into(),
                name: "key".into(),
                public_key: hex::encode(key.public_key().as_ref()),
                counter: 5,
                created_at: 1000,
                origin: origin.map(Into::into),
            };
            let account = Account {
                passkeys: vec![passkey],
                ..Default::default()
            };
            let accounts = HashMap::from([("admin".to_string(), account)]);
            Ok(Self { key, accounts })
        }

        /// Signs the client data for the relying party and sends the answer to the panel.
        fn sign_in(
            &mut self,
            client_data: &Value,
            rp_id: &str,
            public_url: Option<&PublicUrl>,
        ) -> anyhow::Result<Result<LoginResponse, Error>> {
            let client_data = client_data.to_string();
            let sha256 = &aws_lc_rs::digest::SHA256;
            let mut auth_data = aws_lc_rs::digest::digest(sha256, rp_id.as_bytes())
                .as_ref()
                .to_vec();
            auth_data.push(0x01);
            auth_data.extend_from_slice(&10u32.to_be_bytes());
            let client_hash = aws_lc_rs::digest::digest(sha256, client_data.as_bytes());
            let signed = [auth_data.as_slice(), client_hash.as_ref()].concat();
            let signature = self.key.sign(&SystemRandom::new(), &signed)?;
            let request = LoginRequest {
                username: "admin".into(),
                method: LoginMethod::Passkey {
                    credential_id: "key".into(),
                    authenticator_data: URL_SAFE_NO_PAD.encode(&auth_data),
                    client_data_json: URL_SAFE_NO_PAD.encode(client_data),
                    signature: URL_SAFE_NO_PAD.encode(signature.as_ref()),
                },
                insecure: false,
            };
            let answer = verify_and_update(&mut self.accounts, request, public_url);
            Ok(answer.map(|(response, _)| response))
        }

        /// The panel refuses the sign-in and changes nothing.
        fn check_refused(
            &mut self,
            client_data: &Value,
            rp_id: &str,
            public_url: Option<&PublicUrl>,
        ) -> anyhow::Result<()> {
            let before = self.accounts["admin"].passkeys.clone();
            let answer = self.sign_in(client_data, rp_id, public_url)?;
            let case = format!("{client_data} for {rp_id}");
            assert!(
                matches!(answer, Err(Error::InvalidLoginCredentials)),
                "{case}"
            );
            assert_eq!(self.accounts["admin"].passkeys, before, "{case}");
            Ok(())
        }

        fn check_accepted(
            &mut self,
            origin: &str,
            rp_id: &str,
            public_url: Option<&PublicUrl>,
        ) -> anyhow::Result<()> {
            let answer = self.sign_in(&assertion(origin), rp_id, public_url)?;
            assert!(matches!(answer, Ok(LoginResponse::Success)), "{origin}");
            assert_eq!(self.accounts["admin"].passkeys[0].counter, 10);
            Ok(())
        }
    }

    /// The client data that a browser writes on a page of the origin.
    fn assertion(origin: &str) -> Value {
        json!({ "type": "webauthn.get", "challenge": "abc", "origin": origin })
    }

    /// Source: WebAuthn Level 2 7.2 steps 13 and 15 (the origin and the RP ID hash match the
    /// relying party). The attack: a page on another port or subdomain of the panel host asks
    /// the owner for the passkey and sends the answer to the panel.
    #[test]
    fn a_passkey_signs_in_only_at_its_own_origin() -> anyhow::Result<()> {
        let mut authenticator = Authenticator::new(Some(ORIGIN))?;
        for (origin, rp_id) in [
            ("http://localhost:8443", "localhost"),
            ("http://localhost", "localhost"),
            ("https://localhost:46492", "localhost"),
            ("http://admin.localhost:46492", "localhost"),
            ("http://admin.localhost:46492", "admin.localhost"),
            ("http://127.0.0.1:46492", "127.0.0.1"),
            ("null", "localhost"),
            ("", "localhost"),
        ] {
            authenticator.check_refused(&assertion(origin), rp_id, None)?;
        }
        authenticator.check_accepted(ORIGIN, "localhost", None)
    }

    /// Source: WebAuthn Level 2 7.2 steps 13 and 15. Client data without an origin must not turn
    /// the check of the RP ID off.
    #[test]
    fn a_passkey_answer_without_its_origin_or_rp_id_is_refused() -> anyhow::Result<()> {
        let mut authenticator = Authenticator::new(Some(ORIGIN))?;
        let without_origin = json!({ "type": "webauthn.get", "challenge": "abc" });
        for rp_id in ["localhost", "attacker.example"] {
            authenticator.check_refused(&without_origin, rp_id, None)?;
        }
        authenticator.check_refused(&assertion(ORIGIN), "attacker.example", None)
    }

    /// Source: the approved behavior of the public address: it is the one address of the panel,
    /// so it replaces the stored origin. Its path, its default port and the case of its host are
    /// no part of an origin (RFC 6454 4).
    #[test]
    fn the_public_address_decides_where_a_passkey_signs_in() -> anyhow::Result<()> {
        for address in [
            "https://panel.example.com",
            "https://panel.example.com/r3",
            "https://panel.example.com:443",
            "https://PANEL.example.com",
        ] {
            let address: PublicUrl = address.parse()?;
            for stored in [Some(ORIGIN), None] {
                let mut authenticator = Authenticator::new(stored)?;
                authenticator.check_refused(&assertion(ORIGIN), "localhost", Some(&address))?;
                let other = assertion("https://panel.example.com:8443");
                authenticator.check_refused(&other, "panel.example.com", Some(&address))?;
                let origin = "https://panel.example.com";
                authenticator.check_accepted(origin, "panel.example.com", Some(&address))?;
            }
        }
        Ok(())
    }

    /// Source: the approved behavior for a passkey of an older release. Its origin is unknown,
    /// and the first sign-in can come from the attacker, so it must not teach the origin.
    #[test]
    fn a_passkey_without_a_known_origin_is_refused() -> anyhow::Result<()> {
        let mut authenticator = Authenticator::new(None)?;
        authenticator.check_refused(&assertion(ORIGIN), "localhost", None)
    }

    #[test]
    fn passkey_verification_flow_and_counter_update() -> anyhow::Result<()> {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)?;
        let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref())?;

        let public_key_sec1 = hex::encode(key_pair.public_key().as_ref());
        let credential_id = "test-cred-123";

        let account = Account {
            password: "hashed_password".into(),
            passkeys: vec![PasskeyCredential {
                id: credential_id.into(),
                name: "My Passkey".into(),
                public_key: public_key_sec1,
                counter: 5,
                created_at: 1000,
                origin: Some(ORIGIN.into()),
            }],
            ..Default::default()
        };

        let rp_id = "localhost";
        let rp_hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, rp_id.as_bytes());
        // Simulated authenticatorData: 32 bytes rpIdHash + 1 byte flags (0x01 UP) + 4 bytes counter
        let mut auth_data = rp_hash.as_ref().to_vec();
        auth_data.push(0x01); // UP flag set
        auth_data.extend_from_slice(&10u32.to_be_bytes()); // counter = 10

        let client_data_json =
            br#"{"type":"webauthn.get","challenge":"abc","origin":"http://localhost:46492"}"#;
        let client_hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, client_data_json);

        let mut signed = Vec::new();
        signed.extend_from_slice(&auth_data);
        signed.extend_from_slice(client_hash.as_ref());

        let sig = key_pair.sign(&rng, &signed)?;
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        let auth_b64 = URL_SAFE_NO_PAD.encode(&auth_data);
        let client_b64 = URL_SAFE_NO_PAD.encode(client_data_json);

        let mut accounts = HashMap::new();
        accounts.insert("admin".into(), account.clone());

        // 1. Successful login with username
        let (resp, updated) = verify_and_update(
            &mut accounts,
            LoginRequest {
                username: "admin".into(),
                method: LoginMethod::Passkey {
                    credential_id: credential_id.into(),
                    authenticator_data: auth_b64.clone(),
                    client_data_json: client_b64.clone(),
                    signature: sig_b64.clone(),
                },
                insecure: false,
            },
            None,
        )?;
        assert!(matches!(resp, LoginResponse::Success));
        assert!(updated);
        assert_eq!(accounts["admin"].passkeys[0].counter, 10);

        // 2. Successful usernameless login (resident key) with incremented counter = 11
        let mut auth_data2 = rp_hash.as_ref().to_vec();
        auth_data2.push(0x01);
        auth_data2.extend_from_slice(&11u32.to_be_bytes()); // counter = 11

        let mut signed2 = Vec::new();
        signed2.extend_from_slice(&auth_data2);
        signed2.extend_from_slice(client_hash.as_ref());

        let sig2 = key_pair.sign(&rng, &signed2)?;
        let sig2_b64 = URL_SAFE_NO_PAD.encode(sig2.as_ref());
        let auth2_b64 = URL_SAFE_NO_PAD.encode(&auth_data2);

        let (resp2, _) = verify_and_update(
            &mut accounts,
            LoginRequest {
                username: String::new(),
                method: LoginMethod::Passkey {
                    credential_id: credential_id.into(),
                    authenticator_data: auth2_b64,
                    client_data_json: client_b64.clone(),
                    signature: sig2_b64,
                },
                insecure: false,
            },
            None,
        )?;
        assert!(matches!(resp2, LoginResponse::Success));
        assert_eq!(accounts["admin"].passkeys[0].counter, 11);

        // 3. Counter replay detection: lower or same counter should fail
        let mut stale_auth_data = rp_hash.as_ref().to_vec();
        stale_auth_data.push(0x01);
        stale_auth_data.extend_from_slice(&11u32.to_be_bytes()); // counter still 11, stored is 11
        let stale_auth_b64 = URL_SAFE_NO_PAD.encode(&stale_auth_data);

        let res = verify_and_update(
            &mut accounts,
            LoginRequest {
                username: "admin".into(),
                method: LoginMethod::Passkey {
                    credential_id: credential_id.into(),
                    authenticator_data: stale_auth_b64,
                    client_data_json: client_b64,
                    signature: sig_b64,
                },
                insecure: false,
            },
            None,
        );
        assert!(res.is_err());

        // 4. rpIdHash mismatch rejected
        let mut bad_auth = vec![0x99; 32];
        bad_auth.push(0x01);
        bad_auth.extend_from_slice(&20u32.to_be_bytes());
        assert!(check_auth_data(&bad_auth, 0, "localhost").is_err());

        Ok(())
    }

    #[test]
    fn new_account_sets_credentials_changed_at_to_current_time() {
        let account = new_account("test-password-123", false).unwrap();
        assert!(account.credentials_changed_at > 0);
    }

    #[test]
    fn unknown_account_dummy_password_verification() {
        let request = LoginRequest {
            username: "nonexistent".into(),
            method: LoginMethod::Password {
                password: "bad-password".into(),
            },
            insecure: false,
        };
        let mut accounts = HashMap::new();
        assert!(matches!(
            verify_and_update(&mut accounts, request, None),
            Err(Error::InvalidLoginCredentials)
        ));
    }

    #[test]
    fn totp_replay_is_rejected() -> anyhow::Result<()> {
        let account = new_account("test-password", true)?;
        let totp_encoded = account.totp.as_ref().unwrap();
        let secret = Secret::try_from_base32(totp_encoded).unwrap();
        let totp = Builder::new().with_secret(secret).build_noncompliant();
        let code = totp.generate_current().to_string();

        let mut accounts = HashMap::new();
        accounts.insert("totpuser".into(), account);

        let req1 = LoginRequest {
            username: "totpuser".into(),
            method: LoginMethod::Totp {
                token: code.clone(),
            },
            insecure: false,
        };

        let (resp, updated) = verify_and_update(&mut accounts, req1, None)?;
        assert!(matches!(resp, LoginResponse::Success));
        assert!(updated);
        assert!(accounts["totpuser"].totp_step > 0);

        let req2 = LoginRequest {
            username: "totpuser".into(),
            method: LoginMethod::Totp { token: code },
            insecure: false,
        };
        let res = verify_and_update(&mut accounts, req2, None);
        assert!(matches!(res, Err(Error::InvalidLoginCredentials)));

        Ok(())
    }
}
