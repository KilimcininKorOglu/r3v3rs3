//! Hides the secrets of a server URL in the answers of the admin API, and puts them back when a
//! client saves the URL that it got.

use crate::proxy::ServerUrl;
use url::Url;

/// Stands in the place of a hidden value.
pub const REDACTED: &str = "[REDACTED]";

/// [`REDACTED`] as the user name of a parsed URL, which encodes the brackets.
const REDACTED_ENCODED: &str = "%5BREDACTED%5D";

impl ServerUrl {
    /// The URL with the user name, the password, the fragment and every value of the query
    /// replaced. The path stays readable.
    pub fn masked(&self) -> Self {
        let mut url = self.0.clone();
        if !url.username().is_empty() || url.password().is_some() {
            let hidden = url
                .set_username(REDACTED)
                .and_then(|()| url.set_password(None));
            debug_assert!(hidden.is_ok(), "a URL with userinfo has a host");
        }
        if let Some(query) = self.0.query() {
            let pairs: Vec<String> = query.split('&').map(masked_pair).collect();
            url.set_query(Some(&pairs.join("&")));
        }
        if self.0.fragment().is_some_and(|text| !text.is_empty()) {
            url.set_fragment(Some(REDACTED));
        }
        Self(url)
    }

    /// Whether a part that [`ServerUrl::masked`] hides holds the mark.
    pub fn is_masked(&self) -> bool {
        [
            Some(self.0.username()),
            self.0.password(),
            self.0.query(),
            self.0.fragment(),
        ]
        .into_iter()
        .flatten()
        .any(|part| part.contains(REDACTED) || part.contains(REDACTED_ENCODED))
    }
}

/// A pair without a name can be a token, so the mark replaces all of it.
fn masked_pair(pair: &str) -> String {
    match pair.split_once('=') {
        Some((_, "")) => pair.to_string(),
        Some((name, _)) => format!("{name}={REDACTED}"),
        None if pair.is_empty() => String::new(),
        None => REDACTED.to_string(),
    }
}

/// The text of a URL for people and for the API: the mark stands readable before the host. The
/// parsed text gives the same URL.
pub(crate) fn shown(url: &str) -> String {
    url.replacen(
        &format!("://{REDACTED_ENCODED}@"),
        &format!("://{REDACTED}@"),
        1,
    )
}

/// The text of a server address for a log line, an error or a status: a URL as
/// [`ServerUrl::masked`] shows it, any other address unchanged.
pub fn masked_address(address: &str) -> String {
    match Url::parse(address) {
        Ok(url) => ServerUrl(url).masked().to_string(),
        Err(_) => refused(address),
    }
}

/// The text of a refused URL without its userinfo and its query, because other accounts can read
/// the error, for example as an issue of the service discovery.
pub(crate) fn refused(text: &str) -> String {
    let text = text.split(['?', '#']).next().unwrap_or_default();
    match text.split_once("://") {
        Some((scheme, rest)) => match rest.rsplit_once('@') {
            Some((_, host)) => format!("{scheme}://{REDACTED}@{host}"),
            None => text.to_string(),
        },
        None => text.to_string(),
    }
}

/// Gives each masked URL of an update the stored URL that it was made from. A URL whose scheme,
/// host, port or path changed stays masked, so stored secrets never go to another address.
///
/// Stored URLs that differ only in their secrets have the same masked form. They match in their
/// order while the update holds the same number of them. Otherwise the URL stays masked, unless all
/// of them are equal, because the secret that belongs to it is not known.
pub fn restore_urls(urls: Vec<&mut ServerUrl>, stored: &[ServerUrl]) {
    let sent: Vec<ServerUrl> = urls.iter().map(|url| (**url).clone()).collect();
    for (index, url) in urls.into_iter().enumerate() {
        if url.is_masked()
            && let Some(found) = stored_url(&sent, index, stored)
        {
            *url = found;
        }
    }
}

fn stored_url(sent: &[ServerUrl], index: usize, stored: &[ServerUrl]) -> Option<ServerUrl> {
    let url = &sent[index];
    let matches: Vec<&ServerUrl> = stored.iter().filter(|old| old.masked() == *url).collect();
    let same = |urls: &[ServerUrl]| urls.iter().filter(|other| *other == url).count();
    if same(sent) == matches.len() {
        return matches.get(same(&sent[..index])).copied().cloned();
    }
    let first = *matches.first()?;
    matches
        .iter()
        .all(|other| *other == first)
        .then(|| first.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> ServerUrl {
        text.parse().unwrap()
    }

    fn restored(sent: &[&str], stored: &[&str]) -> Vec<String> {
        let mut sent: Vec<ServerUrl> = sent.iter().map(|text| url(text)).collect();
        let stored: Vec<ServerUrl> = stored.iter().map(|text| url(text)).collect();
        restore_urls(sent.iter_mut().collect(), &stored);
        sent.iter().map(ToString::to_string).collect()
    }

    /// The required behavior: an account that reads a URL sees the scheme, the host, the port, the
    /// path and the names of the query, and no user name, password or value.
    #[test]
    fn a_masked_url_shows_no_secret() {
        for (stored, shown) in [
            (
                "https://alice:pw@auth.example.com:8443/verify?token=abc&mode=1",
                "https://[REDACTED]@auth.example.com:8443/verify?token=[REDACTED]&mode=[REDACTED]",
            ),
            (
                "https://key@auth.example.com/",
                "https://[REDACTED]@auth.example.com/",
            ),
            (
                "https://:pw@auth.example.com/",
                "https://[REDACTED]@auth.example.com/",
            ),
            (
                "https://auth.example.com/verify?abc123#def",
                "https://auth.example.com/verify?[REDACTED]#[REDACTED]",
            ),
            (
                "http+srv://alice:pw@_http._tcp.example.com/",
                "http+srv://[REDACTED]@_http._tcp.example.com/",
            ),
            (
                "https://auth.example.com/verify",
                "https://auth.example.com/verify",
            ),
        ] {
            let masked = url(stored).masked();
            assert_eq!(masked.to_string(), shown);
            assert_eq!(serde_json::to_value(&masked).unwrap(), shown);
            assert_eq!(masked.masked(), masked, "{stored}");
            assert_eq!(url(shown), masked, "the shown text gives the same URL");
            assert_eq!(masked.is_masked(), stored != shown, "{stored}");
        }
    }

    #[test]
    fn an_unchanged_masked_url_gets_its_secrets_back() {
        let stored = "https://alice:pw@auth.example.com/verify?token=abc";
        let shown = url(stored).masked().to_string();
        assert_eq!(restored(&[&shown], &[stored]), [stored]);
    }

    /// The attack: an account that may edit the URL but not read its secrets points it at its own
    /// server and keeps the mark, so that the server sends the secrets there.
    #[test]
    fn a_changed_address_gets_no_stored_secret() {
        let stored = "https://alice:pw@auth.example.com/verify?token=abc";
        for changed in [
            "https://[REDACTED]@evil.example.com/verify?token=[REDACTED]",
            "http://[REDACTED]@auth.example.com/verify?token=[REDACTED]",
            "https://[REDACTED]@auth.example.com:8443/verify?token=[REDACTED]",
            "https://[REDACTED]@auth.example.com/other?token=[REDACTED]",
            "https://auth.example.com/verify?token=[REDACTED]",
        ] {
            assert_eq!(restored(&[changed], &[stored]), [changed]);
        }
    }

    #[test]
    fn a_url_without_the_mark_replaces_the_secrets() {
        let stored = "https://alice:pw@auth.example.com/verify?token=abc";
        for new in [
            "https://auth.example.com/verify",
            "https://bob:new@auth.example.com/verify?token=def",
        ] {
            assert_eq!(restored(&[new], &[stored]), [new]);
        }
    }

    #[test]
    fn urls_with_the_same_masked_form_keep_their_own_secrets() {
        let (first, second) = ("https://a:1@example.com/", "https://b:2@example.com/");
        let shown = "https://[REDACTED]@example.com/";
        assert_eq!(restored(&[shown, shown], &[first, second]), [first, second]);
        // One of the two is gone, and nothing tells which secret belongs to the other.
        assert_eq!(restored(&[shown], &[first, second]), [shown]);
        // A copy of a URL uses the same address, so it gets the same secret.
        assert_eq!(restored(&[shown, shown], &[first]), [first, first]);
    }

    #[test]
    fn a_refused_url_shows_no_secret() {
        for (text, shown) in [
            (
                "http://alice:p@ss@example.com:99999/a?token=abc",
                "http://[REDACTED]@example.com:99999/a",
            ),
            ("not a url", "not a url"),
        ] {
            let error = text.parse::<ServerUrl>().unwrap_err();
            assert!(
                matches!(&error, crate::error::Error::InvalidServerUrl { url } if url == shown),
                "{error:?}"
            );
        }
    }
}
