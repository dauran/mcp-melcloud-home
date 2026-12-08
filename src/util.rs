//! Small helpers: time, base64url, random tokens, form encoding, HTML unescaping.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Unpadded base64url (RFC 4648 §5): only `[A-Za-z0-9_-]`.
pub fn b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

/// `bytes` random bytes from the operating system, as base64url.
pub fn random_token(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| format!("no random source: {e}"))?;
    Ok(b64url(&buf))
}

/// `application/x-www-form-urlencoded` body (also valid as a query string).
pub fn form(pairs: &[(&str, &str)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

/// First value of `key` in a query string (percent-decoded). Keys compare ASCII
/// case-insensitively: IdentityServer writes `RedirectUri`, OAuth writes `code`.
pub fn query_param(query: &str, key: &str) -> Option<String> {
    form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.into_owned())
}

/// The handful of entities an attribute value or a link in a login page can carry.
pub fn html_unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let known = [
            ("&amp;", '&'),
            ("&quot;", '"'),
            ("&#34;", '"'),
            ("&#x22;", '"'),
            ("&#39;", '\''),
            ("&#x27;", '\''),
            ("&#x2F;", '/'),
            ("&#x2f;", '/'),
            ("&#47;", '/'),
            ("&#x3D;", '='),
            ("&#x3d;", '='),
            ("&#x3F;", '?'),
            ("&#x3f;", '?'),
            ("&#x3A;", ':'),
            ("&#x3a;", ':'),
            ("&#x2B;", '+'),
            ("&#x2b;", '+'),
            ("&#x26;", '&'),
            ("&#38;", '&'),
            ("&lt;", '<'),
            ("&gt;", '>'),
        ];
        match known.iter().find(|(entity, _)| rest.starts_with(entity)) {
            Some((entity, ch)) => {
                out.push(*ch);
                rest = &rest[entity.len()..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// At most `max` characters of `text`, on one line: for error messages.
pub fn snippet(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let cut: String = flat.chars().take(max).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_roundtrips_without_padding() {
        let raw = [0xfbu8, 0xff, 0x00, 0x10, 0x7f];
        let enc = b64url(&raw);
        assert!(
            enc.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_eq!(b64url_decode(&enc).unwrap(), raw);
        assert!(b64url_decode("not base64!").is_none());
    }

    #[test]
    fn random_tokens_differ() {
        let a = random_token(32).unwrap();
        let b = random_token(32).unwrap();
        assert_eq!(a.len(), 43);
        assert_ne!(a, b);
    }

    #[test]
    fn form_encodes_reserved_characters() {
        let body = form(&[("username", "a+b@example.com"), ("password", "p&ss w=rd/é")]);
        assert_eq!(
            body,
            "username=a%2Bb%40example.com&password=p%26ss+w%3Drd%2F%C3%A9"
        );
        assert_eq!(
            query_param(&body, "password").as_deref(),
            Some("p&ss w=rd/é")
        );
    }

    #[test]
    fn query_params_ignore_key_case() {
        let q = "RedirectUri=%2Fconnect%2Fauthorize%2Fcallback%3Fa%3D1%26b%3D2&x=1";
        assert_eq!(
            query_param(q, "redirecturi").as_deref(),
            Some("/connect/authorize/callback?a=1&b=2")
        );
        assert_eq!(query_param(q, "missing"), None);
    }

    #[test]
    fn unescapes_html_entities() {
        assert_eq!(html_unescape("a=1&amp;b=2"), "a=1&b=2");
        assert_eq!(html_unescape("&#x2F;x&#x3F;y&#x3D;1"), "/x?y=1");
        assert_eq!(html_unescape("AT&T &unknown; &"), "AT&T &unknown; &");
        assert_eq!(html_unescape("plain"), "plain");
    }

    #[test]
    fn snippets_are_flat_and_bounded() {
        assert_eq!(snippet("a\n  b\tc", 10), "a b c");
        assert_eq!(snippet("abcdefgh", 3), "abc…");
    }
}
