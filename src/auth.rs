//! Signing in the way the MELCloud Home mobile app does.
//!
//! The app is a public OAuth 2 client (`homemobile`, no secret) of an IdentityServer at
//! `auth.melcloudhome.com`, which itself delegates the password check to an AWS Cognito
//! hosted login page. The flow is the authorization-code grant with PKCE and a pushed
//! authorization request:
//!
//! 1. `POST /connect/par` with the PKCE challenge → a `request_uri`;
//! 2. `GET /connect/authorize?client_id=…&request_uri=…` → redirects to the Cognito login
//!    form;
//! 3. `POST` the form (`_csrf`, `username`, `password`) → redirects back through the
//!    identity server, down to `melcloudhome://?code=…`;
//! 4. `POST /connect/token` with the code and the PKCE verifier → access token (a bearer
//!    for the API) and refresh token;
//! 5. later, `POST /connect/token` with `grant_type=refresh_token`. The refresh token is
//!    **single-use**: every answer carries the next one.
//!
//! A browser would do steps 2–3; here the redirects are followed by hand, with a minimal
//! cookie jar, and the one HTML form is read with string searches. See
//! `docs/melcloud-home-api.md`.

use std::fmt;

use reqwest::{StatusCode, Url, header};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::{CLIENT_ID, Config, REDIRECT_URI, SCOPES};
use crate::session::Credentials;
use crate::util::{b64url, form, html_unescape, query_param, random_token};

/// Redirects and intermediate pages between `/connect/authorize` and the code. The real
/// flow takes about eight.
const MAX_HOPS: usize = 20;
/// Lifetime assumed when the token endpoint does not say.
const DEFAULT_EXPIRES_IN: u64 = 3600;
/// The identity provider behind the identity server: its hosted login page is the only
/// other place the credentials may go.
const COGNITO_SUFFIX: &str = ".amazoncognito.com";

#[derive(Debug)]
pub enum AuthError {
    /// The identity provider refused the credentials, the code or the refresh token.
    Rejected(String),
    /// Network trouble, HTTP 429 or 5xx: nothing says the credentials are wrong.
    Unavailable(String),
    /// The flow did not go the way it is known to (a page changed, an extra step…).
    Unexpected(String),
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthError::Rejected(m) | AuthError::Unavailable(m) | AuthError::Unexpected(m) => {
                f.write_str(m)
            }
        }
    }
}

pub type Result<T> = std::result::Result<T, AuthError>;

fn unexpected(m: impl Into<String>) -> AuthError {
    AuthError::Unexpected(m.into())
}

fn network(what: &str, e: reqwest::Error) -> AuthError {
    AuthError::Unavailable(format!("{what}: {}", e.without_url()))
}

/// What the token endpoint returns.
#[derive(Clone)]
pub struct Tokens {
    pub access: String,
    /// The next refresh token. Absent only if the server stops rotating them.
    pub refresh: Option<String>,
    pub expires_in: u64,
}

// Never print the tokens.
impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tokens")
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

/// PKCE (RFC 7636): a random verifier and its S256 challenge.
fn pkce() -> Result<(String, String)> {
    let verifier = random_token(32).map_err(unexpected)?;
    let challenge = pkce_challenge(&verifier);
    Ok((verifier, challenge))
}

pub fn pkce_challenge(verifier: &str) -> String {
    b64url(Sha256::digest(verifier.as_bytes()).as_slice())
}

/// Full sign-in with the e-mail and the password.
pub async fn login(http: &reqwest::Client, cfg: &Config, creds: &Credentials) -> Result<Tokens> {
    let auth_url = Url::parse(&cfg.auth_url)
        .map_err(|_| unexpected("MELCLOUD_AUTH_URL is not a valid URL"))?;
    let (verifier, challenge) = pkce()?;
    let state = random_token(16).map_err(unexpected)?;

    // 1. Pushed authorization request.
    let resp = http
        .post(format!("{}/connect/par", cfg.auth_url))
        .header(header::USER_AGENT, &cfg.user_agent)
        .header(header::ACCEPT, "application/json")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form(&[
            ("response_type", "code"),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("client_id", CLIENT_ID),
            ("scope", SCOPES),
            ("redirect_uri", REDIRECT_URI),
        ]))
        .send()
        .await
        .map_err(|e| network("authorization request", e))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| network("authorization request", e))?;
    if unavailable(status) {
        return Err(AuthError::Unavailable(format!(
            "the MELCloud Home sign-in service is temporarily unavailable (HTTP {})",
            status.as_u16()
        )));
    }
    let request_uri = serde_json::from_str::<Value>(&text)
        .ok()
        .filter(|_| status.is_success())
        .and_then(|v| v.get("request_uri")?.as_str().map(str::to_owned))
        .ok_or_else(|| {
            unexpected(format!(
                "the authorization request was refused (HTTP {})",
                status.as_u16()
            ))
        })?;

    // 2–3. Follow the redirects, fill in the login form once, until the app redirect.
    let authorize = format!(
        "{}/connect/authorize?{}",
        cfg.auth_url,
        form(&[("client_id", CLIENT_ID), ("request_uri", &request_uri)])
    );
    let mut next = Step::Get(Url::parse(&authorize).map_err(|_| unexpected("bad authorize URL"))?);
    let mut jar = Jar::default();
    let mut submitted = false;
    let mut code = None;
    for _ in 0..MAX_HOPS {
        let url = next.url().clone();
        if url.scheme() != auth_url.scheme() {
            return Err(unexpected(format!(
                "the sign-in flow left {} for {}",
                auth_url.scheme(),
                url.scheme()
            )));
        }
        let mut req = match &next {
            Step::Get(_) => http.get(url.clone()),
            Step::Post(_, body) => http
                .post(url.clone())
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::ORIGIN, origin(&url))
                .header(header::REFERER, url.as_str())
                .body(body.clone()),
        };
        req = req
            .header(header::USER_AGENT, &cfg.user_agent)
            .header(header::ACCEPT, "text/html,application/xhtml+xml,*/*;q=0.8");
        if let Some(cookies) = jar.header(&url) {
            req = req.header(header::COOKIE, cookies);
        }
        let resp = req.send().await.map_err(|e| network("sign-in", e))?;
        let status = resp.status();
        jar.store(&url, resp.headers());

        if status.is_redirection() {
            let location = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| unexpected(format!("redirect without a target at {}", place(&url))))?
                .to_owned();
            if location.starts_with(REDIRECT_URI) {
                code = Some(code_from_redirect(&location, &state)?);
                break;
            }
            next = Step::Get(join(&url, &location)?);
            continue;
        }
        if unavailable(status) {
            return Err(AuthError::Unavailable(format!(
                "the MELCloud Home sign-in service is temporarily unavailable (HTTP {} at {})",
                status.as_u16(),
                place(&url)
            )));
        }
        let body = resp.text().await.map_err(|e| network("sign-in", e))?;
        if !status.is_success() {
            return Err(unexpected(format!(
                "HTTP {} at {} during the sign-in",
                status.as_u16(),
                place(&url)
            )));
        }

        if is_login_form(&body) {
            if submitted {
                // The form again after the credentials were sent: they were refused.
                let reason =
                    login_error(&body).unwrap_or_else(|| "incorrect e-mail or password".to_owned());
                return Err(AuthError::Rejected(format!(
                    "MELCloud Home refused the sign-in: {reason}"
                )));
            }
            if !may_receive_credentials(&url, &auth_url) {
                return Err(unexpected(format!(
                    "a login form was served by {}: not sending the password there",
                    place(&url)
                )));
            }
            let csrf =
                csrf_token(&body).ok_or_else(|| unexpected("the login form has no _csrf field"))?;
            next = Step::Post(
                url,
                form(&[
                    ("_csrf", &csrf),
                    ("username", &creds.email),
                    ("password", &creds.password),
                    ("cognitoAsfData", ""),
                ]),
            );
            submitted = true;
            continue;
        }

        // An intermediate page that would redirect with a script or a meta refresh.
        match next_hop(&url, &body) {
            Some(target) if target.starts_with(REDIRECT_URI) => {
                code = Some(code_from_redirect(&target, &state)?);
                break;
            }
            Some(target) => next = Step::Get(join(&url, &target)?),
            None => {
                return Err(unexpected(format!(
                    "unexpected page at {} during the sign-in (a new step in the login, such \
                     as a verification code?)",
                    place(&url)
                )));
            }
        }
    }
    let code = code.ok_or_else(|| unexpected("the sign-in did not finish (too many redirects)"))?;

    // 4. Code → tokens.
    token_request(
        http,
        cfg,
        &form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &verifier),
            ("client_id", CLIENT_ID),
        ]),
    )
    .await
}

/// Trade a refresh token for an access token and the next refresh token.
pub async fn refresh(http: &reqwest::Client, cfg: &Config, refresh_token: &str) -> Result<Tokens> {
    token_request(
        http,
        cfg,
        &form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", CLIENT_ID),
        ]),
    )
    .await
}

async fn token_request(http: &reqwest::Client, cfg: &Config, body: &str) -> Result<Tokens> {
    let resp = http
        .post(format!("{}/connect/token", cfg.auth_url))
        .header(header::USER_AGENT, &cfg.user_agent)
        .header(header::ACCEPT, "application/json")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body.to_owned())
        .send()
        .await
        .map_err(|e| network("token request", e))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| network("token request", e))?;
    interpret_token(status, &text)
}

fn interpret_token(status: StatusCode, text: &str) -> Result<Tokens> {
    let body: Option<Value> = serde_json::from_str(text).ok();
    let field = |name: &str| body.as_ref()?.get(name)?.as_str().map(str::to_owned);
    if status.is_success()
        && let Some(access) = field("access_token").filter(|t| !t.is_empty())
    {
        return Ok(Tokens {
            access,
            refresh: field("refresh_token").filter(|t| !t.is_empty()),
            expires_in: body
                .as_ref()
                .and_then(|b| b.get("expires_in"))
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_EXPIRES_IN),
        });
    }
    if unavailable(status) {
        return Err(AuthError::Unavailable(format!(
            "the MELCloud Home sign-in service is temporarily unavailable (HTTP {})",
            status.as_u16()
        )));
    }
    // A clean OAuth error (`invalid_grant`…): the code or the refresh token is no good.
    if status.is_client_error()
        && let Some(error) = field("error")
    {
        return Err(AuthError::Rejected(match field("error_description") {
            Some(desc) => format!("{error} ({desc})"),
            None => error,
        }));
    }
    Err(unexpected(format!(
        "unexpected answer from the token endpoint (HTTP {})",
        status.as_u16()
    )))
}

fn unavailable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

enum Step {
    Get(Url),
    Post(Url, String),
}

impl Step {
    fn url(&self) -> &Url {
        match self {
            Step::Get(url) | Step::Post(url, _) => url,
        }
    }
}

/// `host/path` of a URL, for error messages: the query can carry codes and state.
fn place(url: &Url) -> String {
    format!("{}{}", url.host_str().unwrap_or("?"), url.path())
}

fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

fn join(base: &Url, target: &str) -> Result<Url> {
    base.join(target)
        .map_err(|_| unexpected(format!("unreadable redirect at {}", place(base))))
}

/// The password only goes to the identity server itself or to its Cognito login page.
pub fn may_receive_credentials(url: &Url, auth_url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if url.scheme() != auth_url.scheme() {
        return false;
    }
    let same_origin = Some(host) == auth_url.host_str()
        && url.port_or_known_default() == auth_url.port_or_known_default();
    same_origin || (url.scheme() == "https" && host.ends_with(COGNITO_SUFFIX))
}

/// The Cognito hosted login page: a form with a CSRF field and a password field.
fn is_login_form(html: &str) -> bool {
    html.contains("name=\"_csrf\"") && html.contains("name=\"password\"")
}

/// Value of the `_csrf` hidden input, whatever the order of its attributes.
fn csrf_token(html: &str) -> Option<String> {
    let at = html.find("name=\"_csrf\"")?;
    let start = html[..at].rfind('<')?;
    let end = at + html[at..].find('>')?;
    attribute(&html[start..end], "value").filter(|v| !v.is_empty())
}

/// `name="value"` inside one tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let mut from = 0;
    while let Some(i) = tag[from..].find(&needle) {
        let at = from + i;
        // Not the tail of another attribute name (`data-value="…"`).
        let boundary = tag[..at]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_ascii_whitespace());
        let rest = &tag[at + needle.len()..];
        if boundary {
            return Some(html_unescape(&rest[..rest.find('"')?]));
        }
        from = at + needle.len();
    }
    None
}

/// The message Cognito shows on a refused login (`<p id="loginErrorMessage" …>…</p>`).
fn login_error(html: &str) -> Option<String> {
    let at = html.find("id=\"loginErrorMessage\"")?;
    let open = at + html[at..].find('>')? + 1;
    let close = open + html[open..].find('<')?;
    let text = html_unescape(html[open..close].trim().trim_end_matches('.'));
    (!text.is_empty()).then_some(text)
}

/// Where a page that is not a redirect wants the browser to go next:
///
/// - IdentityServer's `/Redirect?RedirectUri=…` page (a meta refresh, because the target
///   can be a custom scheme);
/// - a page linking to `/connect/authorize/callback?…`;
/// - a page carrying the final `melcloudhome://…code=…` link.
fn next_hop(url: &Url, body: &str) -> Option<String> {
    if let Some(target) = url.query().and_then(|q| query_param(q, "RedirectUri")) {
        return Some(target);
    }
    for marker in ["/connect/authorize/callback?", REDIRECT_URI] {
        if let Some(at) = body.find(marker) {
            let rest = &body[at..];
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || "\"'<>".contains(c))
                .unwrap_or(rest.len());
            let target = html_unescape(&rest[..end]);
            if marker != REDIRECT_URI || target.contains("code=") {
                return Some(target);
            }
        }
    }
    None
}

/// The authorization code out of `melcloudhome://?code=…&state=…`.
fn code_from_redirect(location: &str, state: &str) -> Result<String> {
    let query = location.split_once('?').map_or("", |(_, q)| q);
    let query = query.split_once('#').map_or(query, |(q, _)| q);
    if let Some(error) = query_param(query, "error") {
        let detail = query_param(query, "error_description").unwrap_or_default();
        return Err(unexpected(format!(
            "the identity server ended the sign-in with '{error}' {detail}"
        )));
    }
    if query_param(query, "state").is_some_and(|s| s != state) {
        return Err(unexpected(
            "the sign-in answer does not belong to this request (state mismatch)",
        ));
    }
    query_param(query, "code")
        .filter(|c| !c.is_empty())
        .ok_or_else(|| unexpected("the sign-in ended without an authorization code"))
}

/// Just enough of a cookie jar for one login: name, value and the host or domain it
/// belongs to. Paths, expiry dates and flags are ignored (one flow, HTTPS, a few seconds):
/// a cookie is sent to every path of its host, which is a superset of what a browser sends.
#[derive(Default)]
struct Jar {
    cookies: Vec<Cookie>,
}

struct Cookie {
    /// Lowercase host, or the `Domain` attribute without its leading dot.
    domain: String,
    /// No `Domain` attribute: only for that exact host.
    host_only: bool,
    name: String,
    value: String,
}

impl Jar {
    fn store(&mut self, url: &Url, headers: &header::HeaderMap) {
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
            return;
        };
        for raw in headers.get_all(header::SET_COOKIE) {
            let Ok(raw) = raw.to_str() else { continue };
            let mut parts = raw.split(';');
            let Some((name, value)) = parts.next().and_then(|nv| nv.split_once('=')) else {
                continue;
            };
            let (name, value) = (name.trim(), value.trim());
            if name.is_empty() {
                continue;
            }
            let mut domain = host.clone();
            let mut host_only = true;
            let mut expired = value.is_empty();
            for attr in parts {
                let (key, val) = attr.split_once('=').unwrap_or((attr, ""));
                let (key, val) = (key.trim().to_ascii_lowercase(), val.trim());
                match key.as_str() {
                    "domain" => {
                        let d = val.trim_start_matches('.').to_ascii_lowercase();
                        // A server can only set cookies for its own domain.
                        if !d.is_empty() && (host == d || host.ends_with(&format!(".{d}"))) {
                            domain = d;
                            host_only = false;
                        }
                    }
                    "max-age" => expired |= val.parse::<i64>().is_ok_and(|n| n <= 0),
                    _ => {}
                }
            }
            self.cookies
                .retain(|c| !(c.name == name && c.domain == domain));
            if !expired {
                self.cookies.push(Cookie {
                    domain,
                    host_only,
                    name: name.to_owned(),
                    value: value.to_owned(),
                });
            }
        }
    }

    fn header(&self, url: &Url) -> Option<String> {
        let host = url.host_str()?.to_ascii_lowercase();
        let pairs: Vec<String> = self
            .cookies
            .iter()
            .filter(|c| {
                host == c.domain || (!c.host_only && host.ends_with(&format!(".{}", c.domain)))
            })
            .map(|c| format!("{}={}", c.name, c.value))
            .collect();
        (!pairs.is_empty()).then(|| pairs.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn pkce_matches_the_rfc_7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let (verifier, challenge) = pkce().unwrap();
        assert_eq!(verifier.len(), 43);
        assert_eq!(pkce_challenge(&verifier), challenge);
    }

    const LOGIN_PAGE: &str = r#"<html><body><form action="/login?client_id=abc" method="POST">
        <input type="hidden" name="_csrf" value="0a1b-2c3d&#x2F;x"/>
        <input name="username" type="text"/><input name="password" type="password"/>
        </form></body></html>"#;

    #[test]
    fn reads_the_login_form() {
        assert!(is_login_form(LOGIN_PAGE));
        assert_eq!(csrf_token(LOGIN_PAGE).as_deref(), Some("0a1b-2c3d/x"));
        // Attributes in the other order, and a decoy `data-value`.
        let other = r#"<input data-value="no" value="tok" type="hidden" name="_csrf">
                       <input name="password">"#;
        assert_eq!(csrf_token(other).as_deref(), Some("tok"));
        assert!(!is_login_form("<html>maintenance</html>"));
        assert_eq!(csrf_token(r#"<input name="_csrf">"#), None);
    }

    #[test]
    fn reads_the_login_error() {
        let page = r#"<p id="loginErrorMessage" class="errorMessage-customizable">
            Incorrect username or password.</p>"#;
        assert_eq!(
            login_error(page).as_deref(),
            Some("Incorrect username or password")
        );
        assert_eq!(login_error(LOGIN_PAGE), None);
    }

    #[test]
    fn finds_the_next_hop_of_an_interstitial_page() {
        // IdentityServer's Redirect page: the target is in the query.
        let page = url(
            "https://auth.example/Redirect?RedirectUri=%2Fconnect%2Fauthorize%2Fcallback%3Fclient_id%3Dhomemobile%26request_uri%3Durn%253Aabc",
        );
        assert_eq!(
            next_hop(&page, "<html></html>").as_deref(),
            Some("/connect/authorize/callback?client_id=homemobile&request_uri=urn%3Aabc")
        );
        // A page linking to the callback, HTML-escaped.
        let plain = url("https://auth.example/ExternalLogin/Callback");
        let body = r#"<meta http-equiv="refresh" content="0;url=/connect/authorize/callback?client_id=homemobile&amp;request_uri=urn%3Aabc">"#;
        assert_eq!(
            next_hop(&plain, body).as_deref(),
            Some("/connect/authorize/callback?client_id=homemobile&request_uri=urn%3Aabc")
        );
        // A page carrying the final app link.
        let body = r#"<a href="melcloudhome://?code=C0DE&amp;state=s">open the app</a>"#;
        assert_eq!(
            next_hop(&plain, body).as_deref(),
            Some("melcloudhome://?code=C0DE&state=s")
        );
        // The scheme alone, without a code, is not a target.
        assert_eq!(next_hop(&plain, "see melcloudhome:// in the app"), None);
        assert_eq!(next_hop(&plain, "<html>hello</html>"), None);
    }

    #[test]
    fn extracts_the_code_and_checks_the_state() {
        let loc = "melcloudhome://?code=AB%2FCD&scope=openid&state=st4te&session_state=x&iss=y";
        assert_eq!(code_from_redirect(loc, "st4te").unwrap(), "AB/CD");
        assert!(matches!(
            code_from_redirect(loc, "other"),
            Err(AuthError::Unexpected(m)) if m.contains("state")
        ));
        assert!(matches!(
            code_from_redirect("melcloudhome://?error=access_denied&state=st4te", "st4te"),
            Err(AuthError::Unexpected(m)) if m.contains("access_denied")
        ));
        assert!(code_from_redirect("melcloudhome://", "st4te").is_err());
    }

    #[test]
    fn the_password_only_goes_to_the_identity_provider() {
        let auth = url("https://auth.melcloudhome.com");
        for ok in [
            "https://live-melcloudhome.auth.eu-west-1.amazoncognito.com/login?client_id=x",
            "https://auth.melcloudhome.com/Account/Login",
        ] {
            assert!(may_receive_credentials(&url(ok), &auth), "{ok}");
        }
        for no in [
            "https://amazoncognito.com.evil.example/login",
            "https://evil.example/login?next=.amazoncognito.com",
            "http://live-melcloudhome.auth.eu-west-1.amazoncognito.com/login",
            "http://auth.melcloudhome.com/Account/Login",
            "https://auth.melcloudhome.com:8443/Account/Login",
            "https://melcloudhome.com/login",
        ] {
            assert!(!may_receive_credentials(&url(no), &auth), "{no}");
        }
        // A local mock: same origin only.
        let mock = url("http://127.0.0.1:4010");
        assert!(may_receive_credentials(
            &url("http://127.0.0.1:4010/login"),
            &mock
        ));
        assert!(!may_receive_credentials(
            &url("http://127.0.0.1:4011/login"),
            &mock
        ));
    }

    #[test]
    fn interprets_token_answers() {
        let t = interpret_token(
            StatusCode::OK,
            r#"{"id_token":"i","access_token":"a","expires_in":3600,"token_type":"Bearer","refresh_token":"r","scope":"openid"}"#,
        )
        .unwrap();
        assert_eq!(
            (t.access.as_str(), t.refresh.as_deref(), t.expires_in),
            ("a", Some("r"), 3600)
        );

        let t = interpret_token(StatusCode::OK, r#"{"access_token":"a"}"#).unwrap();
        assert_eq!((t.refresh, t.expires_in), (None, DEFAULT_EXPIRES_IN));

        assert!(matches!(
            interpret_token(StatusCode::BAD_REQUEST, r#"{"error":"invalid_grant"}"#),
            Err(AuthError::Rejected(m)) if m == "invalid_grant"
        ));
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(matches!(
                interpret_token(status, "<html></html>"),
                Err(AuthError::Unavailable(_))
            ));
        }
        assert!(matches!(
            interpret_token(StatusCode::OK, r#"{"foo":"bar"}"#),
            Err(AuthError::Unexpected(_))
        ));
        assert!(matches!(
            interpret_token(StatusCode::BAD_REQUEST, "<html>bad request</html>"),
            Err(AuthError::Unexpected(_))
        ));
    }

    #[test]
    fn tokens_debug_is_silent() {
        let t = Tokens {
            access: "SECRET-ACCESS".into(),
            refresh: Some("SECRET-REFRESH".into()),
            expires_in: 3600,
        };
        assert!(!format!("{t:?}").contains("SECRET"));
    }

    fn set_cookies(values: &[&str]) -> header::HeaderMap {
        let mut h = header::HeaderMap::new();
        for v in values {
            h.append(header::SET_COOKIE, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn the_jar_scopes_cookies_to_their_host_or_domain() {
        let mut jar = Jar::default();
        let cognito = url("https://live.auth.eu-west-1.amazoncognito.com/login");
        jar.store(
            &cognito,
            &set_cookies(&[
                "XSRF-TOKEN=abc; Path=/; Secure; HttpOnly; SameSite=Lax",
                "csrf-state=\"\"; Max-Age=0; Path=/",
                "wide=1; Domain=.amazoncognito.com; Path=/",
                "foreign=1; Domain=melcloudhome.com",
            ]),
        );
        let auth = url("https://auth.melcloudhome.com/signin-oidc");
        jar.store(&auth, &set_cookies(&["idsrv.session=s1; path=/", "broken"]));

        // `foreign` asked for a domain that is not Cognito's: kept host-only.
        assert_eq!(
            jar.header(&cognito).as_deref(),
            Some("XSRF-TOKEN=abc; wide=1; foreign=1")
        );
        assert_eq!(
            jar.header(&url("https://other.amazoncognito.com/x"))
                .as_deref(),
            Some("wide=1")
        );
        assert_eq!(jar.header(&auth).as_deref(), Some("idsrv.session=s1"));
        assert_eq!(jar.header(&url("https://melcloudhome.com/")), None);

        // Replaced, then deleted.
        jar.store(&auth, &set_cookies(&["idsrv.session=s2; path=/"]));
        assert_eq!(jar.header(&auth).as_deref(), Some("idsrv.session=s2"));
        jar.store(&auth, &set_cookies(&["idsrv.session=; path=/"]));
        assert_eq!(jar.header(&auth), None);
    }
}
