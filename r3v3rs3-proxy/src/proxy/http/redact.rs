//! Hides the secrets of a request before it is recorded. Every account with Read permission reads
//! the traffic log, the proxy log, the connection list and the proxy status, so a credential must
//! not reach them.

use serde_json::Value;

/// Stands in the place of a hidden value.
pub(super) const REDACTED: &str = "[REDACTED]";

/// A field is secret when its name holds one of these anywhere: `resetPasswordHash`.
const SENSITIVE_PARTS: [&str; 6] = [
    "password",
    "secret",
    "token",
    "apikey",
    "api_key",
    "credential",
];

/// A field is secret when its name holds one of these as a whole word: `auth_code` is secret and
/// `author` is not.
const SENSITIVE_WORDS: [&str; 7] = ["session", "auth", "otp", "code", "passwd", "pwd", "jwt"];

/// A field is secret when one of these words stands before the word `key`: `accessKeyId`.
const SENSITIVE_KEYS: [&str; 3] = ["access", "private", "api"];

/// The standard headers that carry credentials.
const SENSITIVE_HEADERS: [&str; 4] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
];

/// The headers that carry credentials, by name or because the name is that of a secret field, such
/// as `X-Upstream-Token` or `X-Session-Id`.
pub(super) fn is_sensitive_header(name: &str) -> bool {
    is_one_of(name, &SENSITIVE_HEADERS) || is_sensitive_name(name)
}

fn is_sensitive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if SENSITIVE_PARTS.iter().any(|part| lower.contains(part)) {
        return true;
    }
    let words = words(name);
    words.iter().any(|word| is_one_of(word, &SENSITIVE_WORDS))
        || words
            .windows(2)
            .any(|pair| is_one_of(pair[0], &SENSITIVE_KEYS) && is_one_of(pair[1], &["key"]))
}

fn is_one_of(word: &str, names: &[&str]) -> bool {
    names.iter().any(|name| word.eq_ignore_ascii_case(name))
}

/// The words of a field name. Every character that is no letter ends a word, and so does a change
/// of case: `sessionId`, `SESSION_ID` and `user-otp2` hold two words each, `OTPCode` too.
fn words(name: &str) -> Vec<&str> {
    let mut words = Vec::new();
    for run in name.split(|c: char| !c.is_alphabetic()) {
        let chars: Vec<(usize, char)> = run.char_indices().collect();
        let mut start = 0;
        for at in 1..chars.len() {
            let (index, current) = chars[at];
            let next_is_lower = chars.get(at + 1).is_some_and(|(_, c)| c.is_lowercase());
            if current.is_uppercase() && (chars[at - 1].1.is_lowercase() || next_is_lower) {
                words.push(&run[start..index]);
                start = index;
            }
        }
        words.push(&run[start..]);
    }
    words
}

/// The URI, or a text that holds one, with its userinfo and the value of each secret field of its
/// query string and its fragment replaced. An OAuth redirect carries its tokens in either of them.
pub(crate) fn redact_uri(uri: &str) -> String {
    let uri = redact_userinfo(uri);
    match uri.find(['?', '#']) {
        Some(at) => {
            let (path, fields) = uri.split_at(at + 1);
            format!("{path}{}", redact_fields(fields))
        }
        None => uri,
    }
}

/// Hides the `user:password` that stands before the last `@` of an authority. An authority starts
/// after `://` and ends before the path, the query string or the fragment (RFC 3986 section 3.2),
/// and in a text also before a space.
fn redact_userinfo(text: &str) -> String {
    let mut parts = text.split("://");
    let mut shown = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let end = part.find(['/', '?', '#', ' ']).unwrap_or(part.len());
        shown.push_str("://");
        match part[..end].rfind('@') {
            Some(at) => {
                shown.push_str(REDACTED);
                shown.push_str(&part[at..]);
            }
            None => shown.push_str(part),
        }
    }
    shown
}

fn redact_fields(fields: &str) -> String {
    let pairs: Vec<String> = fields.split('&').map(redact_pair).collect();
    pairs.join("&")
}

/// Hides everything after the first secret name of the pair. `;` separates fields for some
/// servers, `?` starts the query string of a nested URI and `#` the fragment, so a secret name can
/// follow each of them.
fn redact_pair(pair: &str) -> String {
    let mut shown = String::with_capacity(pair.len());
    for field in pair.split_inclusive([';', '?', '#']) {
        if let Some((name, _)) = field.split_once('=')
            && is_sensitive_name(&decoded(name))
        {
            shown.push_str(name);
            shown.push('=');
            shown.push_str(REDACTED);
            break;
        }
        shown.push_str(field);
    }
    shown
}

/// The percent-decoded name, so `pass%77ord` counts as `password`.
fn decoded(name: &str) -> String {
    url::form_urlencoded::parse(name.as_bytes())
        .next()
        .map_or_else(|| name.to_string(), |(name, _)| name.into_owned())
}

/// The body as the traffic log shows it, with the value of each secret field replaced. The content
/// type alone picks the format. A body of another format, or one that does not match its content
/// type, gives nothing, because its secrets cannot be found.
pub(super) fn body_preview(content_type: Option<&str>, body: &[u8]) -> Option<String> {
    let essence = content_type?.split(';').next()?.trim().to_ascii_lowercase();
    if essence == "application/json" || essence.ends_with("+json") {
        let mut json = serde_json::from_slice(body).ok()?;
        redact_json(&mut json);
        return Some(json.to_string());
    }
    if essence != "application/x-www-form-urlencoded" {
        return None;
    }
    let form = std::str::from_utf8(body).ok()?;
    is_form(form).then(|| redact_fields(form))
}

/// True when every pair has a name and the body holds only the characters of a URI query (RFC 3986
/// section 3.4). A JSON or XML body that is sent as a form fails, and so does a bare secret.
fn is_form(body: &str) -> bool {
    body.split('&')
        .all(|pair| pair.is_empty() || pair.contains('='))
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?%".contains(&byte))
}

fn redact_json(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields.iter_mut() {
                if is_sensitive_name(name) {
                    *value = Value::String(REDACTED.to_string());
                } else {
                    redact_json(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_json),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSON: Option<&str> = Some("application/json");
    const FORM: Option<&str> = Some("application/x-www-form-urlencoded");

    /// The required rule: a credential name counts as a whole word in every common spelling, so
    /// `author` stays readable and `postal_code` does not.
    #[test]
    fn a_secret_name_is_found_in_every_spelling() {
        for name in [
            "auth_code",
            "sessionId",
            "SESSION_ID",
            "user-otp",
            "OTPCode",
            "pwd2",
            "passwd",
            "user[jwt]",
            "postal_code",
            "access_key",
            "AWSAccessKeyId",
            "privateKey",
            "x-goog-api-key",
            "resetPasswordHash",
            "accesstoken",
        ] {
            assert!(is_sensitive_name(name), "{name} is readable");
        }
        for name in [
            "author",
            "authority",
            "encoding",
            "decoded",
            "obsession",
            "key",
            "public_key",
            "access",
            "keyboard",
            "",
        ] {
            assert!(!is_sensitive_name(name), "{name} is hidden");
        }
    }

    #[test]
    fn credential_headers_are_sensitive() {
        for name in [
            "Authorization",
            "proxy-authorization",
            "Cookie",
            "set-cookie",
            "X-API-Key",
            "api-key",
            "X-Upstream-Token",
            "x-session-id",
        ] {
            assert!(is_sensitive_header(name), "{name} is readable");
        }
        for name in ["Accept", "User-Agent", "Content-Encoding"] {
            assert!(!is_sensitive_header(name), "{name} is hidden");
        }
    }

    /// The query string and the fragment reach the log, and a field name can be percent-encoded. A
    /// secret value can hold a separator, so nothing of its pair may stay.
    #[test]
    fn a_uri_shows_no_secret_field() {
        for (uri, shown) in [
            (
                "/a?q=1&access_token=t&pass%77ord=p",
                "/a?q=1&access_token=[REDACTED]&pass%77ord=[REDACTED]",
            ),
            ("/a?page=2;passwd=p", "/a?page=2;passwd=[REDACTED]"),
            ("/a?session=x;y?z#w&b=1", "/a?session=[REDACTED]&b=1"),
            (
                "https://example.com/cb#access_token=t&state=s",
                "https://example.com/cb#access_token=[REDACTED]&state=s",
            ),
            (
                "/go?next=/cb?code=c&lang=tr",
                "/go?next=/cb?code=[REDACTED]&lang=tr",
            ),
            ("/plain", "/plain"),
            ("/a?author=x", "/a?author=x"),
        ] {
            assert_eq!(redact_uri(uri), shown);
        }
    }

    /// RFC 3986 section 3.2.1: the userinfo stands before the `@` of the authority. An `@` anywhere
    /// else is no credential.
    #[test]
    fn a_uri_shows_no_userinfo() {
        for (uri, shown) in [
            (
                "http://u:p@127.0.0.1:80/x?token=t&q=1",
                "http://[REDACTED]@127.0.0.1:80/x?token=[REDACTED]&q=1",
            ),
            (
                "https://u:p@w@example.com",
                "https://[REDACTED]@example.com",
            ),
            (
                "https://token@example.com/",
                "https://[REDACTED]@example.com/",
            ),
            (
                "/go?next=https://u:p@example.com/",
                "/go?next=https://[REDACTED]@example.com/",
            ),
        ] {
            assert_eq!(redact_uri(uri), shown);
        }
        for uri in [
            "user@example.com",
            "/users/@me",
            "/a?to=a@example.com",
            "/a//b@c/d",
            "https://example.com/@u?x=1",
            "https://example.com?to=a@example.com",
            "bot (+https://example.com a@example.com)",
        ] {
            assert_eq!(redact_uri(uri), uri);
        }
    }

    #[test]
    fn a_json_body_hides_the_secret_fields() -> anyhow::Result<()> {
        let body = br#"{"username":"admin","password":"p","nested":[{"token":"t","ok":true}],"otp":123456,"session":{"id":"s"}}"#;
        for content_type in [
            "application/json",
            "Application/JSON; charset=utf-8",
            "application/vnd.api+json",
        ] {
            let shown = body_preview(Some(content_type), body)
                .ok_or_else(|| anyhow::anyhow!("no body for {content_type}"))?;
            let shown: Value = serde_json::from_str(&shown)?;
            assert_eq!(
                shown,
                serde_json::json!({
                    "username": "admin",
                    "password": REDACTED,
                    "nested": [{"token": REDACTED, "ok": true}],
                    "otp": REDACTED,
                    "session": REDACTED,
                })
            );
        }
        Ok(())
    }

    #[test]
    fn a_form_body_hides_the_secret_fields() {
        assert_eq!(
            body_preview(
                FORM,
                b"username=admin&password=my_password&action=login&pwd=p"
            )
            .as_deref(),
            Some("username=admin&password=[REDACTED]&action=login&pwd=[REDACTED]")
        );
    }

    /// A body whose secrets cannot be found by name is not recorded at all, also when its content
    /// type names a format that it does not have.
    #[test]
    fn a_body_of_another_format_is_not_recorded() {
        let bodies: [(Option<&str>, &[u8]); 10] = [
            (
                Some("application/xml"),
                b"<login><password>p</password></login>",
            ),
            (
                Some("multipart/form-data; boundary=b"),
                b"--b\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\np\r\n--b--",
            ),
            (Some("text/plain"), b"password=p"),
            (None, b"password=p"),
            (JSON, b"{\"password\":\"p\""),
            (JSON, b"password=p"),
            (FORM, b"{\"x\":\"1=2\",\"otp\":\"123456\"}"),
            (FORM, b"<login type=\"a\"><otp>123456</otp></login>"),
            (FORM, b"hunter2"),
            (FORM, b"name=\xff"),
        ];
        for (content_type, body) in bodies {
            assert_eq!(body_preview(content_type, body), None, "{content_type:?}");
        }
    }
}
