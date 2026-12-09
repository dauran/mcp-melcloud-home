# mcp-melcloud-home

Local stdio MCP server (Rust, rmcp) for the undocumented MELCloud Home API (Mitsubishi Electric heat pumps), as the mobile app uses it.

- Docs, comments and commit messages in English. Conventional Commits (`feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `ci:`, `chore:`).
- Keep it light: single-threaded Tokio runtime, no background tasks, no polling, no WebSocket, no new heavy dependencies (no cookie store, no regex, no HTML parser: the login flow hand-rolls what it needs in `auth.rs`).
- API knowledge lives in `docs/melcloud-home-api.md`: update it whenever an endpoint or a behaviour is verified (🔍 → ✅, with the date). Examples there and test fixtures use made-up values, never real ids, names or readings.
- Tool outputs: compact JSON, readable keys, numbers not numeric strings, no internal ids, e-mail or credentials. Units are designated by the name the user gave them, never by id.
- A tool is only built on an endpoint once its real answer has been seen with `--call`: other clients' notes describe shapes that drift (key casing, synthetic chart points).
- This is production heating equipment. Write tools stay behind `MELCLOUD_ALLOW_WRITE`, default to `dry_run`, only send fields and values the official app sends, validate them against the unit's capabilities and read `/context` back after writing. `--call` stays `GET`-only. Every change goes through a `control::Plan` and `server::apply`: no tool builds a request body itself.
- Stay close to what the app does: same parameters, same range sizes (one local day per report request), at least 0.5 s between API requests.
- The refresh token is single-use: the keychain is the only source of truth, read again before every refresh and after a rejected one (another process may have rotated it). Never cache it across requests.
- Credentials are only ever posted to the identity provider's own login form (see `auth::may_receive_credentials`).
- Never log or return the password, the tokens, the authorization code or the e-mail; reqwest errors go through `without_url()`.
- Dates and times are the unit's local ones, sent to the report endpoints without a zone marker. "Today" and "now" come from the machine's clock and zone (no tz database), assumed to be the unit's.
- A new tool goes in `server.rs` (router and `run`), in `mcpb/manifest.json` and in the README table.
- The crate is a library (`lib.rs`) and a binary: `main.rs` only holds the CLI and the stdio transport. The library never reads the environment on its own (`Config::from_env` is the binary's) and takes a host's `session::SecretStore` in place of the keychain.
- Before committing: `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
