//! mcp-melcloud-home: a small local MCP server (stdio) for MELCloud Home.

mod auth;
mod client;
mod config;
mod context;
mod control;
mod energy;
#[cfg(test)]
mod mock;
mod reports;
mod server;
mod session;
mod status;
mod temperatures;
mod util;

use std::io::{self, BufRead, IsTerminal, Write};

use rmcp::{ServiceExt, transport::stdio};

use crate::{
    client::{Client, Renewal},
    config::Config,
    server::MelcloudServer,
    session::Credentials,
};

const HELP: &str = concat!(
    "mcp-melcloud-home ",
    env!("CARGO_PKG_VERSION"),
    "\n\n",
    "Local MCP server (stdio) for MELCloud Home (Mitsubishi Electric heat pumps).\n",
    "Without options, speaks the Model Context Protocol on stdin/stdout.\n\n",
    "Options:\n",
    "  --login                ask for the e-mail and password, sign in, store them (keychain)\n",
    "  --logout               remove the stored account\n",
    "  --check                sign in or renew the token, print the units' status\n",
    "  --tool <name> [json]   run a tool as an MCP client would, e.g.\n",
    "                         --tool get_temperatures '{\"date\":\"yesterday\"}'\n",
    "  --call <path> [k=v]…   raw GET on the API, prints the JSON (reverse-engineering aid);\n",
    "                         {unit} or {unit:Name} stands for a unit's id\n",
    "  --version              print version\n\n",
    "Environment (all optional; the account defaults to the macOS keychain):\n",
    "  MELCLOUD_ACCOUNT           account e-mail (with MELCLOUD_PASSWORD, or to prefill --login)\n",
    "  MELCLOUD_PASSWORD          password: nothing is stored, the token stays in memory\n",
    "  MELCLOUD_ALLOW_WRITE       1 to expose the control tools (default: off)\n",
    "  MELCLOUD_KEYCHAIN_SERVICE  keychain service name (default: mcp-melcloud-home)\n",
    "  MELCLOUD_USER_AGENT        User-Agent (default: mcp-melcloud-home/<version>)\n",
    "  MELCLOUD_BASE_URL          API base (default: https://mobile.bff.melcloudhome.com)\n",
    "  MELCLOUD_AUTH_URL          identity server (default: https://auth.melcloudhome.com)\n",
    "  MELCLOUD_TIMEOUT_SECS      HTTP timeout (default: 20)\n",
);

fn main() {
    if let Err(e) = run() {
        eprintln!("mcp-melcloud-home: {e}");
        std::process::exit(1);
    }
}

type CliResult = Result<(), Box<dyn std::error::Error>>;

fn run() -> CliResult {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => {
            print!("{HELP}");
            return Ok(());
        }
        Some("-V" | "--version") => {
            println!("mcp-melcloud-home {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--login" | "--logout" | "--check" | "--tool" | "--call") | None => {}
        Some(a) => return Err(format!("unknown option {a} (see --help)").into()),
    }

    if !args.is_empty() {
        // CLI modes: die quietly on a closed pipe (`… | head`) like any Unix tool, instead
        // of panicking in println! (which aborts with panic = "abort"). Server mode keeps
        // Rust's default (SIGPIPE ignored, write errors handled).
        // SAFETY: called before any thread is spawned; only resets a signal disposition.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }

    // Single-threaded runtime: the server mostly waits on stdin and on MELCloud Home.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let cfg = Config::from_env();
        match args.first().map(String::as_str) {
            Some("--login") => login(cfg).await,
            Some("--logout") => logout(cfg),
            Some("--check") => check(&Client::new(cfg)?).await,
            Some("--tool") => tool(&Client::new(cfg)?, &args[1..]).await,
            Some("--call") => call(&Client::new(cfg)?, &args[1..]).await,
            _ => {
                // Nothing is fetched before the first tool call: a missing or refused
                // account shows up there, as a tool error the model can relay.
                let service = MelcloudServer::new(Client::new(cfg)?)
                    .serve(stdio())
                    .await?;
                service.waiting().await?;
                Ok(())
            }
        }
    })
}

/// `--login`: the only place the password is typed. It is sent to the identity provider's
/// login form and, once accepted, stored in the keychain with the refresh token.
async fn login(mut cfg: Config) -> CliResult {
    if cfg.password.take().is_some() {
        eprintln!("note: MELCLOUD_PASSWORD is ignored by --login (the password is asked for)");
    }
    let account = cfg.account.take();
    let service = cfg.keychain_service.clone();
    let client = Client::new(cfg)?;
    if !cfg!(target_os = "macos") {
        return Err(
            "--login stores the account in the macOS keychain: on this platform, set \
                    MELCLOUD_ACCOUNT and MELCLOUD_PASSWORD instead"
                .into(),
        );
    }

    let email = match account {
        Some(email) => {
            eprintln!("MELCloud Home e-mail: {email}");
            email
        }
        None => prompt("MELCloud Home e-mail: ", false)?.trim().to_owned(),
    };
    let password = prompt("Password: ", true)?;
    if email.is_empty() || password.is_empty() {
        return Err("the e-mail and the password are both needed".into());
    }

    let info = client.sign_in(&Credentials { email, password }).await?;
    eprintln!(
        "ok: MELCloud Home accepted the sign-in (access token valid for {} s)",
        info.expires_in
    );
    eprintln!(
        "ok: stored in the keychain (service '{service}'); the server renews its tokens by itself"
    );
    println!("{}", server::status(&client, None).await?);
    Ok(())
}

fn logout(cfg: Config) -> CliResult {
    let service = cfg.keychain_service.clone();
    let store = session::Store::from_config(&cfg)?;
    if !store.persistent() {
        return Err("nothing to remove: the account comes from MELCLOUD_PASSWORD".into());
    }
    if store.clear()? {
        eprintln!("ok: account removed from the keychain (service '{service}')");
    } else {
        eprintln!("nothing stored in the keychain (service '{service}')");
    }
    Ok(())
}

/// `--check`: sanity test from a terminal, before wiring the server into a client.
async fn check(client: &Client) -> CliResult {
    let status = server::status(client, None).await?;
    if let Some(info) = client.token_info().await {
        let how = match info.renewal {
            Renewal::Refreshed => "token renewed with the stored refresh token".to_owned(),
            Renewal::SignedIn(why) => format!("full sign-in: {why}"),
        };
        eprintln!(
            "ok: signed in ({how}; access token valid for {} s)",
            info.expires_in
        );
    }
    println!("{status}");
    Ok(())
}

/// `--tool <name> [json]`: what a tool returns, without an MCP client in between.
async fn tool(client: &Client, args: &[String]) -> CliResult {
    let name = args
        .first()
        .ok_or("usage: --tool <name> ['{\"argument\": \"value\"}']")?;
    let arguments = args.get(1).map_or("{}", String::as_str);
    println!("{}", server::run(client, name, arguments).await?);
    Ok(())
}

/// `--call <path> k=v…`: one raw `GET`, pretty-printed. The output is the API's own
/// (ids, names, e-mail): keep it out of bug reports and commits.
///
/// `{unit}` in the path or in a value stands for the id of the account's only unit,
/// `{unit:Name}` for the id of the unit with that name: ids never need copying around.
async fn call(client: &Client, args: &[String]) -> CliResult {
    let usage = "usage: --call <path> [key=value]…";
    let mut args: Vec<String> = args.to_vec();
    if args.iter().any(|a| a.contains("{unit")) {
        let context = client.get("/context", &[]).await?;
        let units = context::units(&context);
        for arg in &mut args {
            *arg = fill_unit(arg, &units)?;
        }
    }
    let path = args.first().ok_or(usage)?;
    let mut query = Vec::new();
    for a in &args[1..] {
        let pair = a
            .split_once('=')
            .ok_or_else(|| format!("expected key=value, got '{a}'"))?;
        query.push(pair);
    }
    let v = client.get(path, &query).await?;
    println!("{}", serde_json::to_string_pretty(&v)?);
    Ok(())
}

/// Replace every `{unit}` / `{unit:Name}` of `text` with the unit's id.
fn fill_unit(text: &str, units: &[context::Unit<'_>]) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{unit") {
        let end = start
            + rest[start..]
                .find('}')
                .ok_or_else(|| format!("'{text}': unclosed {{unit…}}"))?;
        let name = match &rest[start + "{unit".len()..end] {
            "" => None,
            named => Some(
                named
                    .strip_prefix(':')
                    .ok_or_else(|| format!("'{text}': expected {{unit}} or {{unit:Name}}"))?,
            ),
        };
        let unit = context::pick(units, name)?;
        out.push_str(&rest[..start]);
        out.push_str(unit.id().ok_or("this unit has no id in /context")?);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Ask one line on the terminal (prompt on stderr, echo off for a secret). When stdin is
/// not a terminal, the line is read from it as is: `printf '%s\n' "$PW" | … --login`.
fn prompt(label: &str, secret: bool) -> io::Result<String> {
    let stdin = io::stdin();
    let tty = stdin.is_terminal();
    if tty {
        eprint!("{label}");
        io::stderr().flush()?;
    }
    let saved = if tty && secret { echo_off() } else { None };
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if let Some(saved) = saved {
        echo_restore(&saved);
        eprintln!();
    }
    read?;
    Ok(line.trim_end_matches(['\n', '\r']).to_owned())
}

/// Turn the terminal echo off; returns the settings to restore.
fn echo_off() -> Option<libc::termios> {
    // SAFETY: plain termios calls on stdin with a zero-initialised struct that
    // `tcgetattr` fills before it is read.
    unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut term) != 0 {
            return None;
        }
        let saved = term;
        term.c_lflag &= !libc::ECHO;
        if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &term) != 0 {
            return None;
        }
        Some(saved)
    }
}

fn echo_restore(saved: &libc::termios) {
    // SAFETY: restores settings previously read by `tcgetattr` on the same descriptor.
    unsafe {
        libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, saved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_unit_placeholders() {
        let context = context::fixtures::context();
        let units = context::units(&context);
        let annexe = "77777777-8888-7777-6666-555555555555";
        assert_eq!(
            fill_unit("/monitor/atwunit/{unit:Annexe}/errorlog", &units).unwrap(),
            format!("/monitor/atwunit/{annexe}/errorlog")
        );
        assert_eq!(
            fill_unit("unitId={unit:annexe}", &units).unwrap(),
            format!("unitId={annexe}")
        );
        assert_eq!(fill_unit("period=Daily", &units).unwrap(), "period=Daily");
        // Several units: `{unit}` alone is ambiguous.
        assert!(
            fill_unit("unitId={unit}", &units)
                .unwrap_err()
                .contains("several")
        );
        assert_eq!(
            fill_unit("unitId={unit}", &units[..1]).unwrap(),
            "unitId=99999999-8888-7777-6666-555555555555"
        );
        assert!(
            fill_unit("{unit:Garage}", &units)
                .unwrap_err()
                .contains("'Garage'")
        );
        assert!(fill_unit("{unitX}", &units).is_err());
        assert!(fill_unit("{unit", &units).is_err());
    }
}
