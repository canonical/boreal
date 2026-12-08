use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;

use hyper::http::uri::Authority;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Mode {
    Http,
    Connect,
}

#[derive(Debug, Eq, Hash, PartialEq)]
pub struct Target {
    host: String,
    port: u16,
    mode: Mode,
}

impl Target {
    pub fn from_authority(authority: &Authority, mode: Mode) -> Option<Self> {
        // Parse the spelling, not just Authority::port(): an invalid explicit port
        // must never be treated as a missing (default) port.
        let default = match mode {
            Mode::Http => Some(80),
            Mode::Connect => None,
        };
        Self::parse(authority.as_str(), mode, default)
    }

    fn parse(value: &str, mode: Mode, default: Option<u16>) -> Option<Self> {
        let (host, port) = match value.split_once(':') {
            Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
                (host, port.parse::<u16>().ok()?)
            }
            Some(_) => return None,
            None => (value, default?),
        };
        let host = host.strip_suffix('.').unwrap_or(host);
        if port == 0 || !valid_host(host) {
            return None;
        }
        Some(Self {
            host: host.to_ascii_lowercase(),
            port,
            mode,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

fn valid_host(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host
            .rsplit('.')
            .next()
            .is_some_and(|label| label.bytes().any(|byte| byte.is_ascii_alphabetic()))
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

#[derive(Debug)]
pub struct Rules(HashSet<Target>);

impl Rules {
    fn parse(rules: &[String]) -> Result<Self, usize> {
        rules
            .iter()
            .enumerate()
            .map(|(index, rule)| {
                let (value, mode, port) = match rule.split_once("://") {
                    Some(("http", value)) => (value, Mode::Http, 80),
                    Some(("https", value)) => (value, Mode::Connect, 443),
                    Some(("ssh", value)) => (value, Mode::Connect, 22),
                    None if !rule.contains(':') => (rule.as_str(), Mode::Connect, 443),
                    _ => return Err(index + 1),
                };
                Target::parse(value, mode, Some(port)).ok_or(index + 1)
            })
            .collect::<Result<HashSet<_>, _>>()
            .map(Self)
    }

    pub fn permits(&self, target: &Target) -> bool {
        self.0.contains(target)
    }
}

pub fn parse(contents: &str) -> Result<BTreeMap<String, Rules>, String> {
    let raw: BTreeMap<String, Vec<String>> =
        serde_json::from_str(contents).map_err(|_| "invalid egress policy JSON".to_owned())?;
    raw.into_iter()
        .map(|(key, rules)| {
            if key.len() > 127
                || !key.contains('-')
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                || rules.is_empty()
            {
                return Err("invalid egress namespace key or empty rule list".to_owned());
            }
            let parsed = Rules::parse(&rules)
                .map_err(|index| format!("invalid egress rule {index} for {key}"))?;
            Ok((key, parsed))
        })
        .collect()
}

pub fn public_or_private(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(ip) => {
            let first = ip.octets()[0];
            first != 0 && first < 224 && !ip.is_loopback() && !ip.is_link_local()
        }
        IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            // Global unicast or ULA; no scoped, mapped-special, or multicast addresses.
            first & 0xe000 == 0x2000 || first & 0xfe00 == 0xfc00
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rules_match_exact_host_port_and_mode() {
        let parsed =
            parse(r#"{"alice-build":["Github.com", "http://build.lab", "ssh://git.lab:2222"]}"#)
                .unwrap();
        let rules = &parsed["alice-build"];
        for (authority, mode, expected) in [
            ("GITHUB.COM.:443", Mode::Connect, true),
            ("cdn.github.com:443", Mode::Connect, false),
            ("github.com:80", Mode::Http, false),
            ("github.com:444", Mode::Connect, false),
            ("build.lab", Mode::Http, true),
            ("build.lab:80", Mode::Connect, false),
            ("git.lab:2222", Mode::Connect, true),
            ("git.lab:22", Mode::Connect, false),
        ] {
            let target = Target::from_authority(&authority.parse().unwrap(), mode).unwrap();
            assert_eq!(rules.permits(&target), expected, "{authority}");
        }
    }

    #[test]
    fn test_reject_invalid_rules_and_authorities() {
        for rule in [
            "*.lab.example",
            "https://user@lab.example",
            "http://lab.example/path",
            "http://lab.example?x",
            "lab.example:443",
            "http://lab.example:",
            "http://lab.example:0",
            "ssh://lab.example:65536",
            "smb://lab.example",
            "http://127.0.0.1",
            "http://[::1]",
            "not-qualified",
            "lab..example",
        ] {
            assert!(Rules::parse(&[rule.to_owned()]).is_err(), "{rule}");
        }
        assert!(parse(r#"{"../../alice":["foo.example"]}"#).is_err());
        assert!(Target::from_authority(&"github.com".parse().unwrap(), Mode::Connect).is_none());
    }

    #[test]
    fn test_special_addresses_are_denied() {
        for (address, allowed) in [
            ("192.168.2.10", true),
            ("2001:db8::1", true),
            ("fd00::2", true),
            ("127.0.0.2", false),
            ("0.0.0.0", false),
            ("255.255.255.255", false),
            ("169.254.169.254", false),
            ("::ffff:127.0.0.1", false),
            ("::1", false),
            ("ff02::1", false),
            ("fe80::1", false),
            ("64:ff9b::7f00:1", false),
        ] {
            assert_eq!(
                public_or_private(address.parse().unwrap()),
                allowed,
                "{address}"
            );
        }
    }
}
