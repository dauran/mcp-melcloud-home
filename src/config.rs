//! Runtime configuration.
//!
//! The binary reads it once from the environment ([`Config::from_env`]). Nothing is
//! required: the credentials normally live in the macOS keychain, where `--login` puts them
//! (see `session.rs`).
//!
//! A host that embeds the library starts from [`Config::default`] and brings its own
//! secret store: nothing is read from the environment.

use std::env;

/// The mobile app's API ("BFF").
pub const DEFAULT_BASE_URL: &str = "https://mobile.bff.melcloudhome.com";
/// The identity server in front of it (OAuth 2 / OpenID Connect).
pub const DEFAULT_AUTH_URL: &str = "https://auth.melcloudhome.com";
pub const DEFAULT_KEYCHAIN_SERVICE: &str = "mcp-melcloud-home";
/// The mobile app's public OAuth client (no secret, PKCE).
pub const CLIENT_ID: &str = "homemobile";
/// Where the identity server sends the app back with the authorization code.
pub const REDIRECT_URI: &str = "melcloudhome://";
pub const SCOPES: &str = "openid profile email offline_access IdentityServerApi";
pub const DEFAULT_USER_AGENT: &str = concat!("mcp-melcloud-home/", env!("CARGO_PKG_VERSION"));
pub const DEFAULT_TIMEOUT_SECS: u64 = 20;

#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub auth_url: String,
    /// Account e-mail from `MELCLOUD_ACCOUNT`, if set.
    pub account: Option<String>,
    /// Password from `MELCLOUD_PASSWORD`, if set. Otherwise the keychain is used.
    pub password: Option<String>,
    pub keychain_service: String,
    pub user_agent: String,
    pub timeout_secs: u64,
    /// `MELCLOUD_ALLOW_WRITE`, or the embedding host's own setting: expose the tools that change what the unit does.
    pub allow_write: bool,
}

impl Default for Config {
    /// The defaults of the binary with an empty environment: no account, read-only.
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            auth_url: DEFAULT_AUTH_URL.to_owned(),
            account: None,
            password: None,
            keychain_service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            allow_write: false,
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            base_url: url_var("MELCLOUD_BASE_URL", DEFAULT_BASE_URL),
            auth_url: url_var("MELCLOUD_AUTH_URL", DEFAULT_AUTH_URL),
            account: var("MELCLOUD_ACCOUNT"),
            password: var("MELCLOUD_PASSWORD"),
            keychain_service: var("MELCLOUD_KEYCHAIN_SERVICE")
                .unwrap_or_else(|| DEFAULT_KEYCHAIN_SERVICE.to_owned()),
            user_agent: var("MELCLOUD_USER_AGENT").unwrap_or_else(|| DEFAULT_USER_AGENT.to_owned()),
            timeout_secs: var("MELCLOUD_TIMEOUT_SECS")
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_TIMEOUT_SECS),
            allow_write: var("MELCLOUD_ALLOW_WRITE")
                .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes")),
        }
    }
}

fn url_var(name: &str, default: &str) -> String {
    var(name)
        .unwrap_or_else(|| default.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn var(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        // An unset optional field of a Claude Desktop extension may arrive as the raw
        // `${user_config.x}` placeholder: treat it as unset.
        .filter(|v| !v.is_empty() && !v.starts_with("${"))
}
