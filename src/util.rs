//! Small helpers: time and calendar dates, base64url, random tokens, form encoding, HTML
//! unescaping, lenient JSON access.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// A calendar date (proleptic Gregorian), without a time zone: the reports speak in the
/// unit's local dates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Date {
    pub year: i64,
    pub month: u32,
    pub day: u32,
}

impl Date {
    pub fn new(year: i64, month: u32, day: u32) -> Option<Self> {
        let d = Date { year, month, day };
        ((1..=12).contains(&month) && day >= 1 && Date::from_days(d.days()) == d).then_some(d)
    }

    /// `YYYY-MM-DD`; `None` when malformed or not a real day.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().splitn(3, '-');
        let year = parts.next()?.parse().ok()?;
        let month = parts.next()?.parse().ok()?;
        let day = parts.next()?.parse().ok()?;
        Date::new(year, month, day)
    }

    /// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
    pub fn days(&self) -> i64 {
        let y = if self.month <= 2 {
            self.year - 1
        } else {
            self.year
        };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let m = i64::from(self.month);
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    pub fn from_days(days: i64) -> Self {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        Date {
            year: yoe + era * 400 + i64::from(month <= 2),
            month,
            day,
        }
    }

    pub fn add_days(&self, n: i64) -> Self {
        Date::from_days(self.days() + n)
    }
}

impl std::fmt::Display for Date {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// The date and the minute of the day on this machine's clock, in its own time zone.
///
/// The reports are in the unit's local time, and there is no tz database here: "today"
/// and "now" assume the machine sits in the same zone as the heat pump.
pub fn local_now() -> (Date, u32) {
    let t = now_unix() as libc::time_t;
    // SAFETY: `localtime_r` fills the zero-initialised struct it is given and touches
    // nothing else; a null return leaves it zeroed, which the fallback below catches.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    let date = Date::new(
        i64::from(tm.tm_year) + 1900,
        (tm.tm_mon + 1) as u32,
        tm.tm_mday as u32,
    )
    .unwrap_or_else(|| Date::from_days(now_unix().div_euclid(86_400)));
    (date, (tm.tm_hour * 60 + tm.tm_min) as u32)
}

/// Round to `digits` decimals, so the model does not get `41.300000000000004`.
pub fn round(x: f64, digits: i32) -> f64 {
    let p = 10f64.powi(digits);
    (x * p).round() / p
}

/// `value[key]`, whatever the case of the key: the report endpoints have been seen
/// switching between `datasets` and `Datasets`.
pub fn get_ci<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    let map = value.as_object()?;
    map.get(key).or_else(|| {
        map.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    })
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

/// `text` with every UUID replaced by `…`: unit and building ids are in the paths of some
/// endpoints, and must not reach an error message the model reads.
pub fn redact_ids(text: &str) -> String {
    const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
    let bytes = text.as_bytes();
    let is_uuid_at = |start: usize| -> bool {
        let mut at = start;
        for (i, len) in GROUPS.iter().enumerate() {
            if i > 0 {
                if bytes.get(at) != Some(&b'-') {
                    return false;
                }
                at += 1;
            }
            let Some(group) = bytes.get(at..at + len) else {
                return false;
            };
            if !group.iter().all(u8::is_ascii_hexdigit) {
                return false;
            }
            at += len;
        }
        true
    };
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        if text.is_char_boundary(at) && is_uuid_at(at) {
            out.push('…');
            at += 36;
        } else {
            let ch = text[at..].chars().next().unwrap_or(' ');
            out.push(ch);
            at += ch.len_utf8();
        }
    }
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
    fn dates_are_validated_and_shifted() {
        assert_eq!(Date::parse("2026-12-08"), Date::new(2026, 12, 8));
        assert_eq!(
            Date::parse(" 2028-02-29 ").unwrap().to_string(),
            "2028-02-29"
        );
        for bad in [
            "2026-02-29",
            "2026-13-01",
            "2026-12-00",
            "2026-12",
            "today",
            "",
        ] {
            assert_eq!(Date::parse(bad), None, "{bad}");
        }
        let d = Date::new(2026, 12, 31).unwrap();
        assert_eq!(d.add_days(1).to_string(), "2027-01-01");
        assert_eq!(d.add_days(-365).to_string(), "2025-12-31");
        assert_eq!(Date::new(1970, 1, 1).unwrap().days(), 0);
        assert_eq!(Date::from_days(d.days()), d);
        assert!(Date::new(2026, 12, 7).unwrap() < Date::new(2026, 12, 8).unwrap());
    }

    #[test]
    fn the_local_clock_is_plausible() {
        let (date, minute) = local_now();
        assert!(date.year >= 2026 && minute < 1440);
        // Within a day of the UTC date, whatever the zone.
        assert!((date.days() - now_unix().div_euclid(86_400)).abs() <= 1);
    }

    #[test]
    fn rounds_and_reads_keys_in_any_case() {
        assert_eq!(round(41.300000000000004, 1), 41.3);
        assert_eq!(round(0.4249, 2), 0.42);
        let v = serde_json::json!({"Datasets": [1], "to": "x"});
        assert_eq!(get_ci(&v, "datasets"), Some(&serde_json::json!([1])));
        assert_eq!(get_ci(&v, "To"), Some(&serde_json::json!("x")));
        assert_eq!(get_ci(&v, "from"), None);
        assert_eq!(get_ci(&serde_json::json!([1]), "x"), None);
    }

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
    fn redacts_uuids() {
        assert_eq!(
            redact_ids("/monitor/atwunit/99999999-8888-7777-6666-555555555555/errorlog"),
            "/monitor/atwunit/…/errorlog"
        );
        assert_eq!(
            redact_ids(
                "unit AAAAAAAA-bbbb-CCCC-dddd-eeeeeeeeeeee and é 11111111-2222-3333-4444-555555555555."
            ),
            "unit … and é …."
        );
        for same in [
            "/context",
            "",
            "12345678-1234-1234-1234-12345678901",
            "été-là",
            "zzzzzzzz-8888-7777-6666-555555555555",
        ] {
            assert_eq!(redact_ids(same), same);
        }
    }

    #[test]
    fn snippets_are_flat_and_bounded() {
        assert_eq!(snippet("a\n  b\tc", 10), "a b c");
        assert_eq!(snippet("abcdefgh", 3), "abc…");
    }
}
