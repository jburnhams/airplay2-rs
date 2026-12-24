//! HTTP Digest authentication as RAOP uses it for password-protected devices.

use md5::{Digest, Md5};

/// How a device wants the digest written. A gen 1 `AirPort` Express expects the
/// user `iTunes` and uppercase hex; later devices expect neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DigestStyle {
    ITunes,
    Plain,
}

/// The `realm` and `nonce` of a `WWW-Authenticate: Digest ...` value.
pub(crate) fn parse_challenge(value: &str) -> Option<(String, String)> {
    let fields = value.strip_prefix("Digest ")?;
    Some((
        quoted(fields, "realm")?.to_string(),
        quoted(fields, "nonce")?.to_string(),
    ))
}

fn quoted<'a>(fields: &'a str, name: &str) -> Option<&'a str> {
    fields.split(',').find_map(|field| {
        field
            .trim()
            .strip_prefix(name)?
            .strip_prefix("=\"")?
            .strip_suffix('"')
    })
}

fn hash(parts: &[&str], upper: bool) -> String {
    let digest = Md5::digest(parts.join(":").as_bytes());
    if upper {
        hex::encode_upper(digest)
    } else {
        hex::encode(digest)
    }
}

/// The `Authorization` header value for one request.
pub(crate) fn authorization(
    style: DigestStyle,
    password: &str,
    (realm, nonce): &(String, String),
    method: &str,
    uri: &str,
) -> String {
    let (username, upper) = match style {
        DigestStyle::ITunes => ("iTunes", true),
        DigestStyle::Plain => ("", false),
    };
    let user = hash(&[username, realm, password], upper);
    let request = hash(&[method, uri], upper);
    let response = hash(&[&user, nonce, &request], upper);
    format!(
        "Digest username=\"{username}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", \
         response=\"{response}\""
    )
}

/// Whether an `Authorization` value proves knowledge of `password`, in either
/// hex case and with whatever username the sender chose.
pub(crate) fn verify(
    value: &str,
    password: &str,
    realm: &str,
    nonce: &str,
    method: &str,
    uri: &str,
) -> bool {
    let Some(fields) = value.strip_prefix("Digest ") else {
        return false;
    };
    let (Some(username), Some(signed_uri), Some(response)) = (
        quoted(fields, "username"),
        quoted(fields, "uri"),
        quoted(fields, "response"),
    ) else {
        return false;
    };
    signed_uri == uri
        && [false, true].iter().any(|&upper| {
            let user = hash(&[username, realm, password], upper);
            let request = hash(&[method, uri], upper);
            let expected = hash(&[&user, nonce, &request], upper);
            response == expected
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_verifies() {
        let challenge = parse_challenge("Digest realm=\"raop\", nonce=\"abc\"").unwrap();
        for style in [DigestStyle::ITunes, DigestStyle::Plain] {
            let value = authorization(style, "secret", &challenge, "OPTIONS", "*");
            assert!(verify(&value, "secret", "raop", "abc", "OPTIONS", "*"));
            assert!(!verify(&value, "wrong", "raop", "abc", "OPTIONS", "*"));
            assert!(!verify(&value, "secret", "raop", "abc", "RECORD", "*"));
            assert!(!verify(&value, "secret", "raop", "old", "OPTIONS", "*"));
        }
    }

    #[test]
    fn gen1_style_is_uppercase_itunes() {
        let challenge = ("raop".to_string(), "n".to_string());
        let value = authorization(DigestStyle::ITunes, "p", &challenge, "OPTIONS", "*");
        let response = quoted(value.strip_prefix("Digest ").unwrap(), "response").unwrap();
        assert!(value.contains("username=\"iTunes\""));
        assert_eq!(response.len(), 32);
        assert!(!response.chars().any(|c| c.is_ascii_lowercase()));
    }
}
