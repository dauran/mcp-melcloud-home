# mcp-melcloud-home

A small, local [MCP](https://modelcontextprotocol.io) server for **MELCloud Home**, the cloud service behind recent Mitsubishi Electric heat pumps and air conditioners, built on the API of the MELCloud Home mobile app.

The focus is **air-to-water heat pumps** (Ecodan): state and set points, hot-water tank, energy consumed and produced, water temperatures, and control.

> 🚧 **Work in progress.** This first step signs in the way the app does and lets you explore the API from a terminal (`--login`, `--check`, `--call`). The MCP server and its tools come next, once the endpoints have been checked against a real unit.

> ⚠️ The MELCloud Home API is **undocumented**. What is known about it comes from other open-source clients and is recorded in [`docs/melcloud-home-api.md`](docs/melcloud-home-api.md), where each item is marked as verified by this server or not. It may break when Mitsubishi changes its backend.

## Why it's light

- Single static Rust binary, no runtime to install.
- No cookie store, HTML parser or regex engine: the OAuth sign-in (PAR, PKCE, one login form) is a few hundred lines of hand-written code.
- Single-threaded Tokio runtime, no background task, no polling, no WebSocket: a few HTTPS requests when asked, spaced by half a second.

## Install

Requires a Rust toolchain (`rustup`). From a clone:

```sh
cargo install --path .
# → ~/.cargo/bin/mcp-melcloud-home
```

## Sign in

The server signs in with the e-mail and password of a MELCloud Home account, as the mobile app does: no API key exists. Sign in once from a terminal:

```sh
mcp-melcloud-home --login
# MELCloud Home e-mail: you@example.com
# Password:
# ok: MELCloud Home accepted the sign-in (access token valid for 3600 s)
# ok: stored in the keychain (service 'mcp-melcloud-home'); the server renews its tokens by itself
# {"buildings":[{"name":"Home","timezone":"Europe/Paris","air_to_water":[{"name":"Heat pump","connected":true,…}]}]}
```

What happens to the password:

- It is sent to one place only: the login form of Mitsubishi's identity provider (an AWS Cognito page), over HTTPS. The server refuses to post it anywhere else.
- Once accepted, it is stored in the **macOS login keychain** (service `mcp-melcloud-home`), next to the refresh token. Nothing is written to a file and no secret goes in an MCP client's JSON config.
- Day to day the server only uses the refresh token, which MELCloud Home replaces at every use. The password is used again when that token is refused (it expired, or two processes used it at the same time), so that the server recovers by itself.

`mcp-melcloud-home --logout` removes both items.

Not on macOS? Set `MELCLOUD_ACCOUNT` and `MELCLOUD_PASSWORD`: nothing is stored, and each start of the process signs in again.

### Check it

```sh
mcp-melcloud-home --check
# ok: signed in (token renewed with the stored refresh token; access token valid for 3600 s)
# {"buildings":[{"name":"Home","air_to_water":[{"name":"Heat pump","connected":true,"in_error":false,
#   "settings":{"Power":true,"OperationMode":"Stop","RoomTemperatureZone1":20.5,"TankWaterTemperature":48.0,…},
#   "capabilities":{"hasHotWater":true,"hasZone2":false,…}}]}]}
```

The first line says how the token was obtained: with the refresh token, or by a full sign-in and why.

## Reverse-engineering helper

`--call` sends one raw `GET` to the API and prints the JSON, to explore an endpoint before a tool is built on it:

```sh
mcp-melcloud-home --call /context
mcp-melcloud-home --call /report/v1/combined-energy unitId=<unit id> period=Daily \
  from=2026-12-07T00:00:00.0000000 to=2026-12-07T23:59:59.0000000
```

Its output is the API's own, with your ids, names and e-mail: keep it out of bug reports and commits. `--call` never writes.

## Environment

All optional.

| Variable | Default | Purpose |
|---|---|---|
| `MELCLOUD_ACCOUNT` | – | Account e-mail: with `MELCLOUD_PASSWORD`, or to prefill `--login` |
| `MELCLOUD_PASSWORD` | – | Password. Bypasses the keychain: nothing is stored |
| `MELCLOUD_KEYCHAIN_SERVICE` | `mcp-melcloud-home` | Keychain service name |
| `MELCLOUD_USER_AGENT` | `mcp-melcloud-home/<version>` | `User-Agent` sent to MELCloud Home |
| `MELCLOUD_BASE_URL` | `https://mobile.bff.melcloudhome.com` | API base |
| `MELCLOUD_AUTH_URL` | `https://auth.melcloudhome.com` | Identity server |
| `MELCLOUD_TIMEOUT_SECS` | `20` | HTTP timeout |

## Development

```sh
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

The tests run the whole sign-in, token rotation and recovery logic against an in-process mock of the identity server (`src/mock.rs`): nothing reaches MELCloud Home.

## Roadmap

- [ ] Verify the sign-in and `/context` on a real air-to-water unit, and record it in the API notes.
- [ ] The MCP server with read tools: status, energy, water temperatures, error log.
- [ ] Write tools (power, set points, zone mode, hot-water boost) behind `MELCLOUD_ALLOW_WRITE`, with `dry_run` by default and a read-back.
- [ ] Claude Desktop extension (`.mcpb`), CI and release workflows.

## Credits

The API knowledge comes from the reverse-engineering work of [andrew-blake/melcloudhome](https://github.com/andrew-blake/melcloudhome), [erwindouna/aiomelcloudhome](https://github.com/erwindouna/aiomelcloudhome) and [OlivierZal/melcloud-api](https://github.com/OlivierZal/melcloud-api). No code was taken from them.

Not affiliated with Mitsubishi Electric.

## License

MIT
