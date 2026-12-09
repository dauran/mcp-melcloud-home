//! Where the account's secrets live between two runs.
//!
//! Two things are kept:
//!
//! - the **credentials** (e-mail and password), written once by `--login`. They are only
//!   used for a full sign-in, when there is no usable refresh token;
//! - the **refresh token**, rewritten every time it is used: MELCloud Home's refresh tokens
//!   are single-use, each refresh returns the next one.
//!
//! On macOS both are items of the login keychain (service `mcp-melcloud-home`, accounts
//! `login` and `refresh-token`), reached through `/usr/bin/security`. Several processes can
//! share them (an MCP client's server plus a `--check` in a terminal), which is why the
//! client reads the refresh token again before each use instead of caching it.
//!
//! With `MELCLOUD_ACCOUNT` + `MELCLOUD_PASSWORD` set, nothing is stored: the credentials
//! come from the environment and the refresh token stays in memory.
//!
//! A host that embeds the library (an app) has no `/usr/bin/security`: it gives its own
//! [`SecretStore`], and the same two items are kept there in the same form.

use std::fmt;
use std::sync::{Arc, Mutex};

use crate::config::Config;
use crate::util::{b64url, b64url_decode, now_unix};

/// Keychain accounts of the two items (the service is `Config::keychain_service`).
const ACCOUNT_LOGIN: &str = "login";
const ACCOUNT_REFRESH: &str = "refresh-token";

/// Prefix of the stored values: a version tag, and a guarantee that a value never starts
/// with `-` (base64url can), which `security` would read as an option.
const TAG: &str = "v1";

#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub email: String,
    pub password: String,
}

// Never print the e-mail or the password.
impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials").finish_non_exhaustive()
    }
}

impl Credentials {
    /// The keychain representation: only `[A-Za-z0-9._-]`, whatever the password holds.
    fn encode(&self) -> String {
        format!(
            "{TAG}.{}.{}",
            b64url(self.email.as_bytes()),
            b64url(self.password.as_bytes())
        )
    }

    fn decode(text: &str) -> Option<Self> {
        let mut parts = text.trim().split('.');
        let (Some(TAG), Some(email), Some(password), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let email = String::from_utf8(b64url_decode(email)?).ok()?;
        let password = String::from_utf8(b64url_decode(password)?).ok()?;
        (!email.is_empty() && !password.is_empty()).then_some(Credentials { email, password })
    }
}

/// `v1.<base64url(token)>.<saved_at>`.
fn encode_refresh(token: &str, saved_at: i64) -> String {
    format!("{TAG}.{}.{saved_at}", b64url(token.as_bytes()))
}

fn decode_refresh(text: &str) -> Option<String> {
    let mut parts = text.trim().split('.');
    let (Some(TAG), Some(token)) = (parts.next(), parts.next()) else {
        return None;
    };
    String::from_utf8(b64url_decode(token)?)
        .ok()
        .filter(|t| !t.is_empty())
}

/// A secret store brought by the host that embeds the library, e.g. an app's own keychain
/// items. It keeps two small named values (`login` and `refresh-token`) between two runs.
///
/// The values are opaque ASCII (`[A-Za-z0-9._-]`). Both are secrets: the first holds the
/// e-mail and the password, the second the refresh token. Keep them where a password would
/// be kept, and out of logs and error messages.
///
/// The refresh token is single-use and read again before every refresh: `read` must return
/// what the last `write` stored, with no cache in between, and the `refresh-token` item
/// must not be copied to another device (each device signs in for itself).
pub trait SecretStore: Send + Sync {
    /// The value of `item`, `Ok(None)` when there is none.
    fn read(&self, item: &str) -> Result<Option<String>, String>;
    /// Create or replace `item`.
    fn write(&self, item: &str, value: &str) -> Result<(), String>;
    /// Remove `item`. Returns whether there was one.
    fn delete(&self, item: &str) -> Result<bool, String>;
}

/// What a `Store::Memory` holds. Shared (`Arc`) so that tests can stand for two processes
/// reading and writing the same keychain.
#[derive(Default)]
pub struct Mem {
    pub credentials: Option<Credentials>,
    pub refresh: Option<String>,
}

#[derive(Clone)]
pub enum Store {
    /// The macOS login keychain: survives restarts, shared between processes.
    Keychain { service: String },
    /// Credentials from the environment, refresh token for the life of the process.
    Memory(Arc<Mutex<Mem>>),
    /// The embedding host's own secret store: survives restarts.
    Host(Arc<dyn SecretStore>),
}

impl Store {
    pub fn from_config(cfg: &Config) -> Result<Self, String> {
        match (&cfg.account, &cfg.password) {
            (Some(email), Some(password)) => Ok(Store::memory(Some(Credentials {
                email: email.clone(),
                password: password.clone(),
            }))),
            (None, Some(_)) => Err("MELCLOUD_PASSWORD needs MELCLOUD_ACCOUNT".into()),
            _ => {
                let service = &cfg.keychain_service;
                if service.is_empty()
                    || !service
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
                    || service.starts_with('-')
                {
                    return Err(format!(
                        "keychain service '{service}': only letters, digits, '.', '_' and '-'"
                    ));
                }
                Ok(Store::Keychain {
                    service: service.clone(),
                })
            }
        }
    }

    pub fn memory(credentials: Option<Credentials>) -> Self {
        Store::Memory(Arc::new(Mutex::new(Mem {
            credentials,
            refresh: None,
        })))
    }

    /// A store kept by the host that embeds the library.
    pub fn host(store: Arc<dyn SecretStore>) -> Self {
        Store::Host(store)
    }

    /// Whether what is saved here outlives the process.
    pub fn persistent(&self) -> bool {
        matches!(self, Store::Keychain { .. } | Store::Host(_))
    }

    pub fn credentials(&self) -> Result<Credentials, String> {
        match self {
            Store::Keychain { service } => {
                let raw = keychain_read(service, ACCOUNT_LOGIN)?.ok_or_else(|| {
                    format!(
                        "no MELCloud Home account in the keychain (service '{service}'): run \
                         `mcp-melcloud-home --login`"
                    )
                })?;
                Credentials::decode(&raw).ok_or_else(|| {
                    format!(
                        "keychain item '{service}' is not readable: run `mcp-melcloud-home --login`"
                    )
                })
            }
            Store::Memory(mem) => lock(mem)
                .credentials
                .clone()
                .ok_or_else(|| "no credentials".to_owned()),
            Store::Host(host) => {
                let raw = host
                    .read(ACCOUNT_LOGIN)?
                    .ok_or("no MELCloud Home account is stored: sign in first")?;
                Credentials::decode(&raw).ok_or_else(|| {
                    "the stored MELCloud Home account is not readable: sign in again".to_owned()
                })
            }
        }
    }

    /// Store the credentials (replacing the previous ones) and read them back.
    pub fn save_credentials(&self, credentials: &Credentials) -> Result<(), String> {
        match self {
            Store::Keychain { service } => {
                keychain_write(service, ACCOUNT_LOGIN, &credentials.encode())?;
                if self.credentials().as_ref() == Ok(credentials) {
                    Ok(())
                } else {
                    Err("the keychain does not hold the credentials that were just written".into())
                }
            }
            Store::Memory(mem) => {
                lock(mem).credentials = Some(credentials.clone());
                Ok(())
            }
            Store::Host(host) => {
                host.write(ACCOUNT_LOGIN, &credentials.encode())?;
                if self.credentials().as_ref() == Ok(credentials) {
                    Ok(())
                } else {
                    Err("the store does not hold the credentials that were just written".into())
                }
            }
        }
    }

    /// The refresh token to use next, if there is one. Always read from the source: another
    /// process may have used (and so replaced) the one this process saw last.
    pub fn refresh_token(&self) -> Result<Option<String>, String> {
        match self {
            Store::Keychain { service } => {
                Ok(keychain_read(service, ACCOUNT_REFRESH)?.and_then(|raw| decode_refresh(&raw)))
            }
            Store::Memory(mem) => Ok(lock(mem).refresh.clone()),
            Store::Host(host) => Ok(host
                .read(ACCOUNT_REFRESH)?
                .and_then(|raw| decode_refresh(&raw))),
        }
    }

    pub fn save_refresh_token(&self, token: &str) -> Result<(), String> {
        match self {
            Store::Keychain { service } => {
                keychain_write(service, ACCOUNT_REFRESH, &encode_refresh(token, now_unix()))
            }
            Store::Memory(mem) => {
                lock(mem).refresh = Some(token.to_owned());
                Ok(())
            }
            Store::Host(host) => host.write(ACCOUNT_REFRESH, &encode_refresh(token, now_unix())),
        }
    }

    /// Forget everything (`--logout`). Returns whether something was stored.
    pub fn clear(&self) -> Result<bool, String> {
        match self {
            Store::Keychain { service } => {
                let a = keychain_delete(service, ACCOUNT_LOGIN)?;
                let b = keychain_delete(service, ACCOUNT_REFRESH)?;
                Ok(a || b)
            }
            Store::Memory(mem) => {
                let mut mem = lock(mem);
                let had = mem.credentials.is_some() || mem.refresh.is_some();
                *mem = Mem::default();
                Ok(had)
            }
            Store::Host(host) => {
                let a = host.delete(ACCOUNT_LOGIN)?;
                let b = host.delete(ACCOUNT_REFRESH)?;
                Ok(a || b)
            }
        }
    }
}

fn lock(mem: &Mutex<Mem>) -> std::sync::MutexGuard<'_, Mem> {
    mem.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(target_os = "macos")]
const SECURITY: &str = "/usr/bin/security";
/// Exit status of `security` when the item does not exist (`errSecItemNotFound`).
#[cfg(target_os = "macos")]
const NOT_FOUND: i32 = 44;

/// `Ok(None)` when the item does not exist.
#[cfg(target_os = "macos")]
fn keychain_read(service: &str, account: &str) -> Result<Option<String>, String> {
    let out = std::process::Command::new(SECURITY)
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()
        .map_err(|e| format!("cannot run {SECURITY}: {e}"))?;
    if out.status.code() == Some(NOT_FOUND) {
        return Ok(None);
    }
    if !out.status.success() {
        return Err(format!(
            "cannot read the keychain item '{service}' / '{account}' ({})",
            out.status
        ));
    }
    let value = String::from_utf8(out.stdout).map_err(|_| "keychain item is not UTF-8")?;
    Ok(Some(value.trim_end_matches(['\n', '\r']).to_owned()))
}

/// `security -i` reads its command from stdin, which keeps the value out of the process
/// list. The value needs no quoting (see `Credentials::encode` and `encode_refresh`).
#[cfg(target_os = "macos")]
fn keychain_write(service: &str, account: &str, value: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let interactive = Command::new(SECURITY)
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = interactive {
        if let Some(mut stdin) = child.stdin.take() {
            let command = format!("add-generic-password -U -s {service} -a {account} -w {value}\n");
            // A failure here shows up in the read-back below.
            let _ = stdin.write_all(command.as_bytes());
        }
        let _ = child.wait();
    }
    // The interactive mode reports nothing useful: read the item back.
    if keychain_read(service, account).ok().flatten().as_deref() == Some(value) {
        return Ok(());
    }
    // Fallback: the plain command line. The (encoded) value is visible in the process list
    // for a few milliseconds, on the user's own machine.
    let status = Command::new(SECURITY)
        .args([
            "add-generic-password",
            "-U",
            "-s",
            service,
            "-a",
            account,
            "-w",
            value,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("cannot run {SECURITY}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{SECURITY} add-generic-password failed ({status})"))
    }
}

/// Returns whether an item was deleted.
#[cfg(target_os = "macos")]
fn keychain_delete(service: &str, account: &str) -> Result<bool, String> {
    let status = std::process::Command::new(SECURITY)
        .args(["delete-generic-password", "-s", service, "-a", account])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("cannot run {SECURITY}: {e}"))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(NOT_FOUND) => Ok(false),
        _ => Err(format!(
            "{SECURITY} delete-generic-password failed ({status})"
        )),
    }
}

#[cfg(not(target_os = "macos"))]
const NO_KEYCHAIN: &str = "the keychain is only available on macOS: set MELCLOUD_ACCOUNT and \
                           MELCLOUD_PASSWORD instead";

#[cfg(not(target_os = "macos"))]
fn keychain_read(_service: &str, _account: &str) -> Result<Option<String>, String> {
    Err(NO_KEYCHAIN.to_owned())
}

#[cfg(not(target_os = "macos"))]
fn keychain_write(_service: &str, _account: &str, _value: &str) -> Result<(), String> {
    Err(NO_KEYCHAIN.to_owned())
}

#[cfg(not(target_os = "macos"))]
fn keychain_delete(_service: &str, _account: &str) -> Result<bool, String> {
    Err(NO_KEYCHAIN.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(email: &str, password: &str) -> Credentials {
        Credentials {
            email: email.to_owned(),
            password: password.to_owned(),
        }
    }

    fn safe(value: &str) -> bool {
        !value.starts_with('-')
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    }

    #[test]
    fn credentials_roundtrip_whatever_the_password_holds() {
        for password in ["hunter2", "p w\"'$`\\;|&é\n-x", "-leading-dash", "a.b.c"] {
            let c = creds("jane.doe+home@example.com", password);
            let encoded = c.encode();
            assert!(safe(&encoded), "{encoded}");
            assert_eq!(Credentials::decode(&encoded), Some(c));
        }
    }

    #[test]
    fn rejects_what_is_not_stored_credentials() {
        assert_eq!(Credentials::decode(""), None);
        assert_eq!(Credentials::decode("v1.only-one-part"), None);
        assert_eq!(Credentials::decode("v2.YQ.Yg"), None);
        assert_eq!(Credentials::decode("v1.YQ.Yg.extra"), None);
        assert_eq!(Credentials::decode("v1.!!.Yg"), None);
        assert_eq!(Credentials::decode("v1..Yg"), None);
    }

    #[test]
    fn refresh_token_roundtrips() {
        // IdentityServer reference tokens are hex with a suffix; anything must survive.
        for token in ["0A1B2C3D4E5F60718293A4B5C6D7E8F9-1", "-x y/z+=="] {
            let encoded = encode_refresh(token, 1_796_688_000);
            assert!(safe(&encoded), "{encoded}");
            assert_eq!(decode_refresh(&encoded).as_deref(), Some(token));
        }
        assert_eq!(decode_refresh("garbage"), None);
        assert_eq!(decode_refresh("v1."), None);
    }

    #[test]
    fn debug_is_silent() {
        let dbg = format!("{:?}", creds("jane@example.com", "hunter2"));
        assert!(!dbg.contains("jane") && !dbg.contains("hunter2"));
    }

    /// A host store as an app would give: named values in a map.
    #[derive(Default)]
    struct MapStore(Mutex<std::collections::BTreeMap<String, String>>);

    impl SecretStore for MapStore {
        fn read(&self, item: &str) -> Result<Option<String>, String> {
            Ok(self.0.lock().unwrap().get(item).cloned())
        }
        fn write(&self, item: &str, value: &str) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .insert(item.to_owned(), value.to_owned());
            Ok(())
        }
        fn delete(&self, item: &str) -> Result<bool, String> {
            Ok(self.0.lock().unwrap().remove(item).is_some())
        }
    }

    #[test]
    fn host_store_keeps_both_items_in_the_keychain_form() {
        let map = Arc::new(MapStore::default());
        let store = Store::host(map.clone());
        assert!(store.persistent());
        assert!(store.credentials().unwrap_err().contains("sign in first"));
        assert_eq!(store.refresh_token(), Ok(None));

        let creds = Credentials {
            email: "you@example.com".into(),
            password: "p w\"'$`;é".into(),
        };
        store.save_credentials(&creds).unwrap();
        store.save_refresh_token("first").unwrap();
        // Another process with the same host store finds both, and sees a rotation at once.
        let other = Store::host(map.clone());
        assert_eq!(other.credentials(), Ok(creds));
        assert_eq!(other.refresh_token().unwrap().as_deref(), Some("first"));
        other.save_refresh_token("second").unwrap();
        assert_eq!(store.refresh_token().unwrap().as_deref(), Some("second"));
        // What the host is given is plain ASCII, whatever the password holds.
        for value in map.0.lock().unwrap().values() {
            assert!(safe(value), "{value}");
        }

        assert_eq!(store.clear(), Ok(true));
        assert_eq!(store.clear(), Ok(false));
    }

    #[test]
    fn memory_store_is_shared_between_clones() {
        let a = Store::memory(Some(creds("jane@example.com", "hunter2")));
        let b = a.clone();
        assert!(!a.persistent());
        assert_eq!(a.refresh_token().unwrap(), None);
        b.save_refresh_token("rt-1").unwrap();
        assert_eq!(a.refresh_token().unwrap().as_deref(), Some("rt-1"));
        assert!(a.clear().unwrap());
        assert!(b.credentials().is_err());
        assert!(!b.clear().unwrap());
    }

    #[test]
    fn config_picks_the_store() {
        let mut cfg = Config::from_env();
        cfg.account = Some("jane@example.com".into());
        cfg.password = Some("hunter2".into());
        assert!(!Store::from_config(&cfg).unwrap().persistent());
        cfg.account = None;
        assert!(Store::from_config(&cfg).is_err());
        cfg.password = None;
        cfg.keychain_service = "mcp-melcloud-home".into();
        assert!(Store::from_config(&cfg).unwrap().persistent());
        cfg.keychain_service = "bad service".into();
        assert!(Store::from_config(&cfg).is_err());
        cfg.keychain_service = "-s".into();
        assert!(Store::from_config(&cfg).is_err());
    }
}
