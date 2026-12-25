use crate::{error::Error, subject_name::SubjectName};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, schemars::JsonSchema)]
#[schemars(with = "String")]
pub enum VirtualHost {
    SubjectName(SubjectName),
    Regex(Regex),
}

impl VirtualHost {
    pub fn test(&self, name: &str) -> bool {
        match self {
            VirtualHost::SubjectName(n) => n.test(name),
            VirtualHost::Regex(r) => r.is_match(name),
        }
    }

    /// An anchored regex that matches exactly the hosts [`VirtualHost::test`] accepts. A subject
    /// name becomes a case-insensitive pattern, because `test` compares it case-insensitively; a
    /// wildcard keeps the one-label-before-the-domain rule of [`SubjectName::test`]. Used to
    /// decide whether two virtual hosts can share a host.
    pub fn pattern(&self) -> String {
        match self {
            VirtualHost::Regex(r) => r.as_str().to_string(),
            VirtualHost::SubjectName(SubjectName::DnsName(n)) => {
                format!("(?i)^{}$", regex::escape(n))
            }
            VirtualHost::SubjectName(SubjectName::IPAddress(ip)) if ip.is_ipv6() => {
                let ip = regex::escape(&ip.to_string());
                format!(r"(?i)^(?:{ip}|\[{ip}\])$")
            }
            VirtualHost::SubjectName(SubjectName::IPAddress(ip)) => {
                format!("^{}$", regex::escape(&ip.to_string()))
            }
            VirtualHost::SubjectName(SubjectName::WildcardDnsName(n)) => {
                format!(r"(?i)^[^.]*(?:\.+|$){}$", regex::escape(n))
            }
        }
    }
}

impl PartialEq for VirtualHost {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (VirtualHost::SubjectName(a), VirtualHost::SubjectName(b)) => a == b,
            (VirtualHost::Regex(a), VirtualHost::Regex(b)) => a.as_str() == b.as_str(),
            _ => false,
        }
    }
}

impl Eq for VirtualHost {}

impl fmt::Display for VirtualHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VirtualHost::SubjectName(name) => write!(f, "{}", name),
            VirtualHost::Regex(r) => write!(f, "{}", r),
        }
    }
}

impl FromStr for VirtualHost {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Ok(n) = SubjectName::from_str(s) {
            Ok(VirtualHost::SubjectName(n))
        } else if let Ok(r) = Regex::new(s) {
            Ok(VirtualHost::Regex(r))
        } else {
            Err(Error::InvalidVirtualHost { host: s.into() })
        }
    }
}

impl Serialize for VirtualHost {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for VirtualHost {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::from_str(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod test {
    #[test]
    fn test_virtual_host() {
        use super::VirtualHost;
        use std::str::FromStr;

        let host = VirtualHost::from_str("localhost").unwrap();
        assert_eq!(host.to_string(), "localhost");
        assert!(host.test("localhost"));
        assert!(!host.test("example.com"));

        let host = VirtualHost::from_str("^.*\\.example\\.com$").unwrap();
        assert_eq!(host.to_string(), "^.*\\.example\\.com$");
        assert!(!host.test("localhost"));
        assert!(host.test("www.example.com"));

        let host = VirtualHost::from_str("^([a-z]+\\.)+my\\.vow$").unwrap();
        assert_eq!(host.to_string(), "^([a-z]+\\.)+my\\.vow$");
        assert!(!host.test("localhost"));
        assert!(host.test("sphinx.of.black.quartz.judge.my.vow"));
    }

    /// The pattern of a virtual host accepts exactly the hosts that `test` accepts, so a regex
    /// built from the pattern can stand in for `test` when two hosts are compared for overlap.
    #[test]
    fn pattern_matches_the_same_hosts_as_test() {
        use super::VirtualHost;
        use regex::Regex;
        use std::str::FromStr;

        let hosts = [
            "app.example.com",
            "App.Example.Com",
            "example.com",
            "a.example.com",
            "a.b.example.com",
            "a..example.com",
            ".example.com",
            "localhost",
            "10.0.0.1",
            "[10.0.0.1]",
            "2001:db8::1",
            "[2001:DB8::1]",
            "[2001:db8::1",
            "[2001:db8::2]",
            "[2001:0db8::1]",
            "2001:db8:0:0:0:0:0:1",
            "[::ffff:192.0.2.1]",
            "::ffff:192x0y2z1",
        ];
        for vhost in [
            "app.example.com",
            "*.example.com",
            "10.0.0.1",
            "2001:db8::1",
            "::ffff:192.0.2.1",
            r"^\w+\.example\.com$",
        ] {
            let host = VirtualHost::from_str(vhost).unwrap();
            let pattern = Regex::new(&host.pattern()).unwrap();
            for name in hosts {
                assert_eq!(
                    pattern.is_match(name),
                    host.test(name),
                    "{vhost} pattern and test disagree on {name}"
                );
            }
        }
    }
}
