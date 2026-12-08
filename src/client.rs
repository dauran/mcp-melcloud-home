//! Client for the (undocumented) MELCloud Home API, as the mobile app reaches it:
//! `https://mobile.bff.melcloudhome.com`, JSON, `Authorization: Bearer <access token>`.
//!
//! The access token lasts about an hour. It is renewed with the single-use refresh token
//! kept in the store (see `session.rs`), and by a full sign-in when there is none or when
//! it is refused:
//!
//! 1. read the refresh token from the store (never from memory: another process sharing
//!    the keychain may have used it since);
//! 2. if the identity server refuses it, read the store again: if another process replaced
//!    it in the meantime, try that one;
//! 3. otherwise sign in with the e-mail and password, and store the new refresh token.
//!
//! Requests are serialised and spaced by at least half a second, like the app's own.

use std::fmt;
use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode, Url, header};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::auth::{self, AuthError, Tokens};
use crate::config::Config;
use crate::session::{Credentials, Store};
use crate::util::{redact_ids, snippet};

/// Minimum spacing between two API requests.
const MIN_INTERVAL: Duration = Duration::from_millis(500);
/// Renew the access token this long before it expires.
const EARLY_RENEW_SECS: u64 = 60;

#[derive(Debug)]
pub enum ApiError {
    /// The sign-in was refused, or the token was rejected even after a renewal.
    Auth(String),
    /// HTTP 400: the API refused the request as it was written. Nothing was changed.
    BadRequest(String),
    /// Anything else (network, unavailable service, unexpected payload).
    Other(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Auth(m) => write!(f, "authentication error: {m}"),
            ApiError::BadRequest(m) | ApiError::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ApiError {}

pub type Result<T> = std::result::Result<T, ApiError>;

fn other(m: impl Into<String>) -> ApiError {
    ApiError::Other(m.into())
}

impl From<AuthError> for ApiError {
    fn from(e: AuthError) -> Self {
        match e {
            AuthError::Rejected(m) => ApiError::Auth(m),
            AuthError::Unavailable(m) | AuthError::Unexpected(m) => ApiError::Other(m),
        }
    }
}

/// How the current access token was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renewal {
    /// The stored refresh token was accepted.
    Refreshed,
    /// A full sign-in with the e-mail and password, and why it was needed.
    SignedIn(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenInfo {
    pub renewal: Renewal,
    /// Lifetime announced by the token endpoint, in seconds.
    pub expires_in: u64,
}

struct Access {
    token: String,
    stale_at: Instant,
}

#[derive(Default)]
struct State {
    access: Option<Access>,
    info: Option<TokenInfo>,
    last_request: Option<Instant>,
}

pub struct Client {
    cfg: Config,
    http: reqwest::Client,
    store: Store,
    min_interval: Duration,
    /// Held for the whole of a request: serialises the calls and the token renewals.
    state: Mutex<State>,
}

impl Client {
    pub fn new(cfg: Config) -> Result<Self> {
        let store = Store::from_config(&cfg).map_err(ApiError::Other)?;
        Self::with_store(cfg, store)
    }

    pub fn with_store(cfg: Config, store: Store) -> Result<Self> {
        let http = reqwest::Client::builder()
            // The sign-in follows its redirects by hand (cookies, custom scheme), and the
            // API has no business redirecting a bearer token anywhere.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .build()
            .map_err(|e| other(format!("cannot build the HTTP client: {e}")))?;
        Ok(Self {
            cfg,
            http,
            store,
            min_interval: MIN_INTERVAL,
            state: Mutex::new(State::default()),
        })
    }

    /// How the access token in use was obtained (`None` before the first request).
    pub async fn token_info(&self) -> Option<TokenInfo> {
        self.state.lock().await.info
    }

    /// `--login`: sign in with these credentials and, once they are accepted, store them
    /// with the refresh token.
    pub async fn sign_in(&self, creds: &Credentials) -> Result<TokenInfo> {
        let mut state = self.state.lock().await;
        let tokens = auth::login(&self.http, &self.cfg, creds).await?;
        self.store
            .save_credentials(creds)
            .map_err(ApiError::Other)?;
        if let Some(refresh) = &tokens.refresh {
            self.store
                .save_refresh_token(refresh)
                .map_err(ApiError::Other)?;
        }
        Ok(adopt(&mut state, tokens, Renewal::SignedIn("--login")))
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// `GET {base}{path}?{query}`, as JSON (`null` for an empty body).
    pub async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.request(Method::GET, path, query, None).await
    }

    /// `PUT {base}{path}` with a JSON body. Sent once: only a `401`, which means the
    /// request was not processed, is retried (with a fresh token).
    pub async fn put(&self, path: &str, body: &Value) -> Result<Value> {
        self.request(Method::PUT, path, &[], Some(body)).await
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let url = api_url(&self.cfg.base_url, path, query)?;
        let mut state = self.state.lock().await;
        let mut renewed = false;
        loop {
            let token = self.access_token(&mut state).await?;
            self.pace(&mut state).await;
            let mut req = self
                .http
                .request(method.clone(), url.clone())
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::ACCEPT, "application/json")
                .header(header::USER_AGENT, &self.cfg.user_agent);
            if let Some(body) = body {
                req = req
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body.to_string());
            }
            let resp = req
                .send()
                .await
                .map_err(|e| other(format!("MELCloud Home request: {}", e.without_url())))?;
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED && !renewed {
                // The token was revoked or expired early: renew it once.
                state.access = None;
                renewed = true;
                continue;
            }
            let retry_after = resp
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let text = resp
                .text()
                .await
                .map_err(|e| other(format!("MELCloud Home response: {}", e.without_url())))?;
            return interpret(status, retry_after.as_deref(), path, &text);
        }
    }

    /// A valid access token, renewed if needed.
    async fn access_token(&self, state: &mut State) -> Result<String> {
        if let Some(access) = &state.access
            && Instant::now() < access.stale_at
        {
            return Ok(access.token.clone());
        }
        state.access = None;

        // Refresh token first. Two rounds: the second one only runs when the store holds
        // a different token than the one that was just refused.
        let mut refused: Option<String> = None;
        for _ in 0..2 {
            let stored = self.store.refresh_token().map_err(ApiError::Other)?;
            let Some(refresh) = stored.filter(|t| Some(t) != refused.as_ref()) else {
                break;
            };
            match auth::refresh(&self.http, &self.cfg, &refresh).await {
                Ok(tokens) => {
                    self.keep_refresh_token(&tokens);
                    let access = tokens.access.clone();
                    adopt(state, tokens, Renewal::Refreshed);
                    return Ok(access);
                }
                Err(AuthError::Rejected(_)) => refused = Some(refresh),
                // Unavailable or unexpected: signing in again would not help, and would
                // hammer a service that is already struggling.
                Err(e) => return Err(e.into()),
            }
        }

        let why = if refused.is_some() {
            "the stored refresh token was refused"
        } else {
            "no refresh token stored"
        };
        let creds = self.store.credentials().map_err(ApiError::Auth)?;
        let tokens = auth::login(&self.http, &self.cfg, &creds)
            .await
            .map_err(|e| match e {
                // The stored password no longer works.
                AuthError::Rejected(m) => ApiError::Auth(format!(
                    "{m} (stored account): if the password changed, run \
                     `mcp-melcloud-home --login`"
                )),
                e => e.into(),
            })?;
        self.keep_refresh_token(&tokens);
        let access = tokens.access.clone();
        adopt(state, tokens, Renewal::SignedIn(why));
        Ok(access)
    }

    /// Store the next refresh token right away: the one just used is dead. A failure is
    /// not fatal for this request (the access token is in memory), but the next renewal
    /// will need a full sign-in.
    fn keep_refresh_token(&self, tokens: &Tokens) {
        if let Some(refresh) = &tokens.refresh
            && let Err(e) = self.store.save_refresh_token(refresh)
        {
            eprintln!("mcp-melcloud-home: could not store the new refresh token: {e}");
        }
    }

    async fn pace(&self, state: &mut State) {
        if let Some(last) = state.last_request {
            let elapsed = last.elapsed();
            if elapsed < self.min_interval {
                tokio::time::sleep(self.min_interval - elapsed).await;
            }
        }
        state.last_request = Some(Instant::now());
    }

    #[cfg(test)]
    pub fn without_pacing(mut self) -> Self {
        self.min_interval = Duration::ZERO;
        self
    }

    /// Test aid: behave as if signed in, with this access token.
    #[cfg(test)]
    pub async fn assume_signed_in(&self, token: &str) {
        self.state.lock().await.access = Some(Access {
            token: token.to_owned(),
            stale_at: Instant::now() + Duration::from_secs(3600),
        });
    }

    /// Test aid: make the access token look expired.
    #[cfg(test)]
    async fn expire_access_token(&self) {
        self.state.lock().await.access = None;
    }
}

fn adopt(state: &mut State, tokens: Tokens, renewal: Renewal) -> TokenInfo {
    let info = TokenInfo {
        renewal,
        expires_in: tokens.expires_in,
    };
    let usable = tokens.expires_in.saturating_sub(EARLY_RENEW_SECS).max(30);
    state.access = Some(Access {
        token: tokens.access,
        stale_at: Instant::now() + Duration::from_secs(usable),
    });
    state.info = Some(info);
    info
}

/// `base` + `path` + query. The path is appended as text, so it cannot change the host.
fn api_url(base: &str, path: &str, query: &[(&str, &str)]) -> Result<Url> {
    if !path.starts_with('/') || path.contains(['?', '#', '\\']) || path.contains("..") {
        return Err(other(format!(
            "'{path}': expected an API path such as /context (parameters go in key=value pairs)"
        )));
    }
    let base_url = Url::parse(base).map_err(|_| other("MELCLOUD_BASE_URL is not a valid URL"))?;
    let mut url =
        Url::parse(&format!("{base}{path}")).map_err(|_| other(format!("'{path}': bad path")))?;
    if url.host_str() != base_url.host_str() || url.scheme() != base_url.scheme() {
        return Err(other(format!("'{path}': bad path")));
    }
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    Ok(url)
}

fn interpret(
    status: StatusCode,
    retry_after: Option<&str>,
    path: &str,
    text: &str,
) -> Result<Value> {
    // Paths and error bodies can carry unit ids: none goes into a message.
    let path = &redact_ids(path);
    let snippet = |text: &str, max: usize| redact_ids(&snippet(text, max));
    if status.is_success() {
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        return serde_json::from_str(text).map_err(|_| {
            other(format!(
                "{path}: the answer is not JSON ({})",
                snippet(text, 120)
            ))
        });
    }
    Err(match status {
        StatusCode::UNAUTHORIZED => {
            ApiError::Auth("MELCloud Home rejects the access token, even after renewing it".into())
        }
        StatusCode::BAD_REQUEST => ApiError::BadRequest(format!(
            "{path}: MELCloud Home refused the request (HTTP 400{})",
            if text.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", snippet(text, 160))
            }
        )),
        StatusCode::FORBIDDEN => other(format!("{path}: access denied (HTTP 403)")),
        StatusCode::NOT_FOUND => other(format!("{path}: not found (HTTP 404)")),
        StatusCode::TOO_MANY_REQUESTS => other(match retry_after {
            Some(delay) => format!(
                "MELCloud Home is rate-limiting this account (HTTP 429, Retry-After: {delay}): \
                 stop calling it until then"
            ),
            None => "MELCloud Home is rate-limiting this account (HTTP 429): wait a couple of \
                     hours before calling it again"
                .to_owned(),
        }),
        s if s.is_server_error() => other(format!(
            "{path}: MELCloud Home answered HTTP {} ({})",
            s.as_u16(),
            if text.trim().is_empty() {
                "no detail".to_owned()
            } else {
                snippet(text, 160)
            }
        )),
        s => other(format!(
            "{path}: HTTP {} ({})",
            s.as_u16(),
            snippet(text, 160)
        )),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex as StdMutex};

    use super::*;
    use crate::mock::{self, Request, Response};

    const EMAIL: &str = "jane.doe+home@example.com";
    const PASSWORD: &str = "p&ss w=rd/é";

    type OnRefused = Box<dyn FnMut(&str) + Send>;

    /// A stand-in for the identity server, the Cognito login page and the API.
    #[derive(Default)]
    struct Idp {
        challenge: String,
        state: String,
        /// Valid right now (single-use refresh token, latest access token).
        refresh: Option<String>,
        access: Option<String>,
        issued: u32,
        par_requests: u32,
        password_posts: u32,
        refresh_attempts: u32,
        api_calls: u32,
        /// Answer the refresh grant with this status instead.
        refresh_status: Option<u16>,
        /// Run when a refresh token is refused: stands for another process that used the
        /// shared refresh token first and stored the next one.
        on_refused: Option<OnRefused>,
        /// Send `/connect/authorize` there instead of the local login page.
        authorize_to: Option<String>,
        /// End with a `200` page carrying the app link, instead of a `302` to it.
        code_in_page: bool,
        /// Bodies received by `PUT /monitor/atwunit/u1`, and the status to answer.
        puts: Vec<String>,
        put_status: Option<u16>,
    }

    fn login_page(error: bool) -> Response {
        let message = if error {
            r#"<p id="loginErrorMessage" class="errorMessage">Incorrect username or password.</p>"#
        } else {
            ""
        };
        Response::html(format!(
            r#"<html><body>{message}<form method="POST">
               <input type="hidden" name="_csrf" value="csrf-123"/>
               <input name="username"/><input name="password" type="password"/>
               </form></body></html>"#
        ))
        .cookie("XSRF-TOKEN=xsrf-456; Path=/; HttpOnly")
    }

    fn handle(idp: &mut Idp, req: Request) -> Response {
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/connect/par") => {
                idp.par_requests += 1;
                assert_eq!(req.form("client_id").as_deref(), Some("homemobile"));
                assert_eq!(req.form("redirect_uri").as_deref(), Some("melcloudhome://"));
                assert_eq!(req.form("code_challenge_method").as_deref(), Some("S256"));
                idp.challenge = req.form("code_challenge").unwrap();
                idp.state = req.form("state").unwrap();
                Response::json(201, r#"{"request_uri":"urn:ietf:params:oauth:request_uri:R1","expires_in":600}"#)
            }
            ("GET", "/connect/authorize") => {
                assert_eq!(
                    req.param("request_uri").as_deref(),
                    Some("urn:ietf:params:oauth:request_uri:R1")
                );
                let target = idp
                    .authorize_to
                    .clone()
                    .unwrap_or_else(|| "/login?client_id=cognito-client&state=abc".to_owned());
                Response::redirect(&target).cookie("idsrv.external=ext; path=/; secure")
            }
            ("GET", "/login") => login_page(false),
            ("POST", "/login") => {
                idp.password_posts += 1;
                // What a browser would send back.
                let cookies = req.header("cookie").unwrap_or_default();
                assert!(cookies.contains("XSRF-TOKEN=xsrf-456"), "{cookies}");
                assert!(cookies.contains("idsrv.external=ext"), "{cookies}");
                assert_eq!(req.form("_csrf").as_deref(), Some("csrf-123"));
                assert_eq!(req.param("client_id").as_deref(), Some("cognito-client"));
                assert!(req.header("origin").is_some() && req.header("referer").is_some());
                if req.form("username").as_deref() == Some(EMAIL)
                    && req.form("password").as_deref() == Some(PASSWORD)
                {
                    Response::redirect("/signin-oidc?code=cognito-code")
                } else {
                    login_page(true)
                }
            }
            ("GET", "/signin-oidc") => Response::redirect(
                "/Redirect?RedirectUri=%2Fconnect%2Fauthorize%2Fcallback%3Fclient_id%3Dhomemobile%26request_uri%3Durn%253Aietf%253Aparams%253Aoauth%253Arequest_uri%253AR1",
            ),
            ("GET", "/Redirect") => Response::html(
                r#"<html><head><meta http-equiv="refresh" content="0;url=/connect/authorize/callback?client_id=homemobile&amp;request_uri=urn%3Aietf%3Aparams%3Aoauth%3Arequest_uri%3AR1"></head></html>"#.to_owned(),
            ),
            ("GET", "/connect/authorize/callback") => {
                assert_eq!(
                    req.param("request_uri").as_deref(),
                    Some("urn:ietf:params:oauth:request_uri:R1")
                );
                let link = format!(
                    "melcloudhome://?code=CODE%2F1&scope=openid&state={}&iss=x",
                    idp.state
                );
                if idp.code_in_page {
                    Response::html(format!(r#"<a href="{}">Open</a>"#, link.replace('&', "&amp;")))
                } else {
                    Response::redirect(&link)
                }
            }
            ("POST", "/connect/token") => {
                assert_eq!(req.form("client_id").as_deref(), Some("homemobile"));
                match req.form("grant_type").as_deref() {
                    Some("authorization_code") => {
                        assert_eq!(req.form("code").as_deref(), Some("CODE/1"));
                        assert_eq!(req.form("redirect_uri").as_deref(), Some("melcloudhome://"));
                        let verifier = req.form("code_verifier").unwrap();
                        assert_eq!(auth::pkce_challenge(&verifier), idp.challenge);
                        issue(idp)
                    }
                    Some("refresh_token") => {
                        idp.refresh_attempts += 1;
                        if let Some(status) = idp.refresh_status {
                            return Response::html("<html>upstream error</html>".into()).status(status);
                        }
                        let presented = req.form("refresh_token").unwrap();
                        if idp.refresh.as_deref() == Some(&presented) {
                            issue(idp)
                        } else {
                            if let (Some(hook), Some(valid)) = (&mut idp.on_refused, &idp.refresh) {
                                hook(valid);
                            }
                            Response::json(400, r#"{"error":"invalid_grant"}"#)
                        }
                    }
                    other => panic!("unexpected grant {other:?}"),
                }
            }
            ("GET", "/context") => {
                idp.api_calls += 1;
                let bearer = req.header("authorization").unwrap_or_default();
                match &idp.access {
                    Some(token) if bearer == format!("Bearer {token}") => {
                        Response::json(200, r#"{"buildings":[{"name":"Home"}]}"#)
                    }
                    _ => Response::json(401, ""),
                }
            }
            ("PUT", "/monitor/atwunit/u1") => {
                let bearer = req.header("authorization").unwrap_or_default();
                match &idp.access {
                    Some(token) if bearer == format!("Bearer {token}") => {
                        assert_eq!(req.header("content-type"), Some("application/json"));
                        idp.puts.push(req.body.clone());
                        match idp.put_status {
                            Some(status) => Response::json(status, "").status(status),
                            None => Response::json(200, ""),
                        }
                    }
                    _ => Response::json(401, ""),
                }
            }
            (method, path) => panic!("unexpected request {method} {path}"),
        }
    }

    /// Rotate: a new access token and a new refresh token, the old ones die.
    fn issue(idp: &mut Idp) -> Response {
        idp.issued += 1;
        let (access, refresh) = (format!("at-{}", idp.issued), format!("rt-{}", idp.issued));
        let body = format!(
            r#"{{"id_token":"x","access_token":"{access}","expires_in":3600,"token_type":"Bearer","refresh_token":"{refresh}","scope":"openid"}}"#
        );
        idp.access = Some(access);
        idp.refresh = Some(refresh);
        Response::json(200, &body)
    }

    struct Fixture {
        idp: Arc<StdMutex<Idp>>,
        cfg: Config,
        store: Store,
    }

    impl Fixture {
        async fn new(idp: Idp, credentials: Option<Credentials>) -> Self {
            let idp = Arc::new(StdMutex::new(idp));
            let shared = idp.clone();
            let base = mock::serve(move |req| handle(&mut shared.lock().unwrap(), req)).await;
            let mut cfg = Config::from_env();
            cfg.base_url = base.clone();
            cfg.auth_url = base;
            cfg.timeout_secs = 5;
            Fixture {
                idp,
                cfg,
                store: Store::memory(credentials),
            }
        }

        /// A client as a new process would build it: nothing in memory, the shared store.
        fn client(&self) -> Client {
            Client::with_store(self.cfg.clone(), self.store.clone())
                .unwrap()
                .without_pacing()
        }

        fn idp(&self) -> std::sync::MutexGuard<'_, Idp> {
            self.idp.lock().unwrap()
        }
    }

    fn creds() -> Credentials {
        Credentials {
            email: EMAIL.to_owned(),
            password: PASSWORD.to_owned(),
        }
    }

    #[tokio::test]
    async fn signs_in_stores_the_session_and_calls_the_api() {
        let fx = Fixture::new(Idp::default(), None).await;
        let client = fx.client();

        let info = client.sign_in(&creds()).await.unwrap();
        assert_eq!(info.renewal, Renewal::SignedIn("--login"));
        assert_eq!(info.expires_in, 3600);
        assert_eq!(fx.store.credentials().unwrap(), creds());
        assert_eq!(fx.store.refresh_token().unwrap().as_deref(), Some("rt-1"));

        let context = client.get("/context", &[]).await.unwrap();
        assert_eq!(context["buildings"][0]["name"], "Home");
        let idp = fx.idp();
        assert_eq!(
            (
                idp.par_requests,
                idp.password_posts,
                idp.refresh_attempts,
                idp.api_calls
            ),
            (1, 1, 0, 1)
        );
    }

    #[tokio::test]
    async fn the_code_can_come_in_a_page_instead_of_a_redirect() {
        let idp = Idp {
            code_in_page: true,
            ..Idp::default()
        };
        let fx = Fixture::new(idp, None).await;
        fx.client().sign_in(&creds()).await.unwrap();
        assert_eq!(fx.store.refresh_token().unwrap().as_deref(), Some("rt-1"));
    }

    #[tokio::test]
    async fn another_process_renews_with_the_refresh_token_and_stores_the_next_one() {
        let fx = Fixture::new(Idp::default(), None).await;
        fx.client().sign_in(&creds()).await.unwrap();

        let second = fx.client();
        second.get("/context", &[]).await.unwrap();
        assert_eq!(
            second.token_info().await.map(|i| i.renewal),
            Some(Renewal::Refreshed)
        );
        assert_eq!(fx.store.refresh_token().unwrap().as_deref(), Some("rt-2"));
        // A second call reuses the access token.
        second.get("/context", &[]).await.unwrap();
        let idp = fx.idp();
        assert_eq!(
            (idp.password_posts, idp.refresh_attempts, idp.api_calls),
            (1, 1, 2)
        );
    }

    #[tokio::test]
    async fn signs_in_by_itself_when_there_is_no_refresh_token() {
        let fx = Fixture::new(Idp::default(), Some(creds())).await;
        let client = fx.client();
        client.get("/context", &[]).await.unwrap();
        assert_eq!(
            client.token_info().await.map(|i| i.renewal),
            Some(Renewal::SignedIn("no refresh token stored"))
        );
        assert_eq!(fx.store.refresh_token().unwrap().as_deref(), Some("rt-1"));
    }

    #[tokio::test]
    async fn a_refused_refresh_token_falls_back_to_a_full_sign_in() {
        let fx = Fixture::new(Idp::default(), Some(creds())).await;
        fx.store.save_refresh_token("rt-stale").unwrap();
        let client = fx.client();
        client.get("/context", &[]).await.unwrap();
        assert_eq!(
            client.token_info().await.map(|i| i.renewal),
            Some(Renewal::SignedIn("the stored refresh token was refused"))
        );
        assert_eq!(fx.store.refresh_token().unwrap().as_deref(), Some("rt-1"));
        let idp = fx.idp();
        // The same refused token is not tried twice.
        assert_eq!((idp.refresh_attempts, idp.password_posts), (1, 1));
    }

    #[tokio::test]
    async fn a_token_rotated_by_another_process_is_picked_up_without_signing_in() {
        let fx = Fixture::new(Idp::default(), None).await;
        fx.client().sign_in(&creds()).await.unwrap(); // rt-1 is valid
        // This process read rt-1 a moment ago, but "another process" used it since: the
        // identity server now only knows rt-2, which that process wrote to the keychain.
        {
            let mut idp = fx.idp();
            idp.refresh = Some("rt-other".into());
            let store = fx.store.clone();
            idp.on_refused = Some(Box::new(move |valid| {
                store.save_refresh_token(valid).unwrap();
            }));
        }
        let client = fx.client();
        client.get("/context", &[]).await.unwrap();
        assert_eq!(
            client.token_info().await.map(|i| i.renewal),
            Some(Renewal::Refreshed)
        );
        let idp = fx.idp();
        assert_eq!((idp.refresh_attempts, idp.password_posts), (2, 1));
    }

    #[tokio::test]
    async fn a_wrong_password_is_an_auth_error_and_stores_nothing() {
        let fx = Fixture::new(Idp::default(), None).await;
        let wrong = Credentials {
            email: EMAIL.to_owned(),
            password: "nope".to_owned(),
        };
        let err = fx.client().sign_in(&wrong).await.unwrap_err();
        assert!(
            matches!(&err, ApiError::Auth(m) if m.contains("Incorrect username or password")),
            "{err}"
        );
        assert!(!err.to_string().contains("nope") && !err.to_string().contains(EMAIL));
        assert!(fx.store.credentials().is_err());
        assert_eq!(fx.store.refresh_token().unwrap(), None);
        // One attempt only: no retry that could lock the account.
        assert_eq!(fx.idp().password_posts, 1);
    }

    #[tokio::test]
    async fn a_stored_password_that_no_longer_works_points_at_login() {
        let stale = Credentials {
            email: EMAIL.to_owned(),
            password: "old password".to_owned(),
        };
        let fx = Fixture::new(Idp::default(), Some(stale)).await;
        let err = fx.client().get("/context", &[]).await.unwrap_err();
        assert!(
            matches!(&err, ApiError::Auth(m) if m.contains("--login") && m.contains("Incorrect")),
            "{err}"
        );
        assert_eq!(fx.idp().password_posts, 1);
    }

    #[tokio::test]
    async fn an_unavailable_token_endpoint_does_not_trigger_a_sign_in() {
        let idp = Idp {
            refresh_status: Some(503),
            ..Idp::default()
        };
        let fx = Fixture::new(idp, Some(creds())).await;
        fx.store.save_refresh_token("rt-1").unwrap();
        let err = fx.client().get("/context", &[]).await.unwrap_err();
        assert!(
            matches!(&err, ApiError::Other(m) if m.contains("temporarily unavailable") && m.contains("503")),
            "{err}"
        );
        // The refresh token is kept for later, and the password was not sent.
        assert_eq!(fx.store.refresh_token().unwrap().as_deref(), Some("rt-1"));
        let idp = fx.idp();
        assert_eq!((idp.password_posts, idp.par_requests), (0, 0));
    }

    #[tokio::test]
    async fn a_401_renews_the_token_once() {
        let fx = Fixture::new(Idp::default(), None).await;
        let client = fx.client();
        client.sign_in(&creds()).await.unwrap();
        // The server forgets the access token while the client still thinks it is fresh.
        fx.idp().access = Some("revoked-elsewhere".into());
        client.get("/context", &[]).await.unwrap();
        assert_eq!(fx.store.refresh_token().unwrap().as_deref(), Some("rt-2"));
        let idp = fx.idp();
        assert_eq!(
            (idp.api_calls, idp.refresh_attempts, idp.password_posts),
            (2, 1, 1)
        );
    }

    #[tokio::test]
    async fn a_put_sends_its_json_body_once() {
        let fx = Fixture::new(Idp::default(), None).await;
        let client = fx.client();
        client.sign_in(&creds()).await.unwrap();
        let body = serde_json::json!({"power": null, "setTemperatureZone1": 20.5});
        let out = client.put("/monitor/atwunit/u1", &body).await.unwrap();
        assert_eq!(out, Value::Null);
        assert_eq!(fx.idp().puts, [body.to_string()]);
    }

    #[tokio::test]
    async fn a_refused_put_is_a_bad_request_and_is_not_repeated() {
        let idp = Idp {
            put_status: Some(400),
            ..Idp::default()
        };
        let fx = Fixture::new(idp, None).await;
        let client = fx.client();
        client.sign_in(&creds()).await.unwrap();
        let err = client
            .put(
                "/monitor/atwunit/u1",
                &serde_json::json!({"operationModeZone1": "Nope"}),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ApiError::BadRequest(m) if m.contains("HTTP 400")),
            "{err}"
        );
        assert_eq!(fx.idp().puts.len(), 1);
    }

    #[tokio::test]
    async fn a_put_with_a_dead_token_is_sent_again_after_the_renewal() {
        let fx = Fixture::new(Idp::default(), None).await;
        let client = fx.client();
        client.sign_in(&creds()).await.unwrap();
        fx.idp().access = Some("revoked-elsewhere".into());
        client
            .put("/monitor/atwunit/u1", &serde_json::json!({"power": true}))
            .await
            .unwrap();
        // The first attempt was refused before reaching the unit: one write went through.
        let idp = fx.idp();
        assert_eq!((idp.puts.len(), idp.refresh_attempts), (1, 1));
    }

    #[tokio::test]
    async fn an_expired_access_token_is_renewed_before_the_call() {
        let fx = Fixture::new(Idp::default(), None).await;
        let client = fx.client();
        client.sign_in(&creds()).await.unwrap();
        client.expire_access_token().await;
        client.get("/context", &[]).await.unwrap();
        let idp = fx.idp();
        assert_eq!((idp.api_calls, idp.refresh_attempts), (1, 1));
    }

    #[tokio::test]
    async fn the_password_is_not_sent_to_a_login_form_on_another_host() {
        // A second server with a perfectly valid-looking login form.
        let posts = Arc::new(StdMutex::new(0u32));
        let seen = posts.clone();
        let foreign = mock::serve(move |req| {
            if req.method == "POST" {
                *seen.lock().unwrap() += 1;
            }
            login_page(false)
        })
        .await;
        let idp = Idp {
            authorize_to: Some(format!("{foreign}/login?client_id=cognito-client")),
            ..Idp::default()
        };
        let fx = Fixture::new(idp, None).await;
        let err = fx.client().sign_in(&creds()).await.unwrap_err();
        assert!(
            matches!(&err, ApiError::Other(m) if m.contains("not sending the password")),
            "{err}"
        );
        assert_eq!(*posts.lock().unwrap(), 0);
        assert_eq!(fx.idp().password_posts, 0);
    }

    #[test]
    fn api_paths_cannot_leave_the_api() {
        let base = "https://mobile.bff.melcloudhome.com";
        let url = api_url(
            base,
            "/report/v1/trendsummary",
            &[("unitId", "a b"), ("period", "Daily")],
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://mobile.bff.melcloudhome.com/report/v1/trendsummary?unitId=a+b&period=Daily"
        );
        assert_eq!(
            api_url(base, "/context", &[]).unwrap().as_str(),
            format!("{base}/context")
        );
        for bad in [
            "context",
            "https://evil.example/",
            "/context?x=1",
            "/../x",
            "/a#b",
            "@evil.example/x",
            ":8443/x",
            ".evil.example/x",
        ] {
            assert!(api_url(base, bad, &[]).is_err(), "{bad}");
        }
        // A leading double slash stays on the API host.
        assert_eq!(
            api_url(base, "//evil.example/x", &[]).unwrap().host_str(),
            Some("mobile.bff.melcloudhome.com")
        );
    }

    #[test]
    fn interprets_api_answers() {
        assert_eq!(
            interpret(StatusCode::OK, None, "/x", "").unwrap(),
            Value::Null
        );
        assert_eq!(interpret(StatusCode::OK, None, "/x", "[1]").unwrap()[0], 1);
        assert!(matches!(
            interpret(StatusCode::OK, None, "/x", "<html>"),
            Err(ApiError::Other(m)) if m.contains("not JSON")
        ));
        assert!(matches!(
            interpret(StatusCode::UNAUTHORIZED, None, "/x", ""),
            Err(ApiError::Auth(_))
        ));
        assert!(matches!(
            interpret(StatusCode::TOO_MANY_REQUESTS, Some("7200"), "/x", ""),
            Err(ApiError::Other(m)) if m.contains("7200")
        ));
        assert!(matches!(
            interpret(StatusCode::TOO_MANY_REQUESTS, None, "/x", ""),
            Err(ApiError::Other(m)) if m.contains("429")
        ));
        assert!(matches!(
            interpret(StatusCode::INTERNAL_SERVER_ERROR, None, "/report", ""),
            Err(ApiError::Other(m)) if m.contains("500") && m.contains("/report")
        ));
        assert!(matches!(
            interpret(StatusCode::NOT_FOUND, None, "/nope", ""),
            Err(ApiError::Other(m)) if m.contains("/nope")
        ));
        // No unit id in what the model reads, from the path or from the body.
        let id = "99999999-8888-7777-6666-555555555555";
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::BAD_GATEWAY,
            StatusCode::CONFLICT,
        ] {
            let err = interpret(
                status,
                None,
                &format!("/monitor/atwunit/{id}/errorlog"),
                &format!("unit {id} is busy"),
            )
            .unwrap_err()
            .to_string();
            assert!(
                !err.contains("9999") && err.contains("/monitor/atwunit/…/errorlog"),
                "{err}"
            );
        }
    }
}
