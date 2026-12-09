# mcp-melcloud-home

A small, local [MCP](https://modelcontextprotocol.io) server for **MELCloud Home**, the cloud service behind recent Mitsubishi Electric heat pumps and air conditioners, built on the API of the MELCloud Home mobile app.

The focus is **air-to-water heat pumps** (Ecodan): state and set points, hot-water tank, energy consumed and produced, water temperatures, and control.

> 🚧 **Work in progress.** The server signs in the way the app does, reads the state and the history of an air-to-water unit, and can change its heating zones when control is enabled. Changing a room target is confirmed on a real unit; changing a zone's mode and switching the unit on or off are not yet.

> ⚠️ The MELCloud Home API is **undocumented**. What is known about it comes from other open-source clients and is recorded in [`docs/melcloud-home-api.md`](docs/melcloud-home-api.md), where each item is marked as verified by this server or not. It may break when Mitsubishi changes its backend.

## Tools

| Tool | What it returns |
|---|---|
| `get_status` | Current state of each unit: running or idle, power, outdoor temperature, per zone the room temperature, target and driving mode, hot-water tank when there is one, faults, allowed set-point ranges |
| `get_temperatures` | Water temperatures (flow and return, overall and per zone, tank when there is one) and outdoor temperature over one day, in rows of 1 to 120 minutes, with what the unit was doing (heating, hot water…) |
| `get_energy` | Electricity consumed and heat produced in kWh, per hour or per day, with the COP; says whether the unit measures or estimates them |
| `get_error_log` | Faults recorded by the unit: time, manufacturer code, reason, when it cleared |

Control tools, **off by default** (see [Control](#control)):

| Tool | What it does |
|---|---|
| `set_zone` | Change a heating zone: its room target and/or the way it is driven (room thermostat, fixed flow temperature, weather curve) |
| `set_power` | Switch the whole unit on or off |

Outputs are compact JSON without internal ids. Example:

```json
{"units":[{"name":"Heat pump","building":"Home","type":"air_to_water","connected":true,"in_error":false,
  "power":true,"standby":false,"activity":"heating","outdoor_c":-2.0,
  "zones":[{"zone":1,"mode":"room","room_c":20.5,"target_c":21.0},{"zone":2,"mode":"curve","room_c":18.5,"target_c":18.0}],
  "schedule_enabled":true,"limits":{"zone_target_c":[10.0,30.0],"step_c":0.5},"energy_reports":"estimated"}]}
```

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
# {"units":[{"name":"Heat pump","building":"Home","type":"air_to_water","connected":true,…}]}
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
# {"units":[{"name":"Heat pump","building":"Home","type":"air_to_water","connected":true,…}]}
```

The first line says how the token was obtained: with the refresh token, or by a full sign-in and why. The second is what `get_status` returns.

### Try a tool

`--tool` runs a tool from the terminal and prints what an MCP client would get, with the arguments as a JSON object:

```sh
mcp-melcloud-home --tool get_status
mcp-melcloud-home --tool get_temperatures '{"date": "yesterday", "step_minutes": 60}'
mcp-melcloud-home --tool get_temperatures '{"from_time": "09:00", "to_time": "11:00", "step_minutes": 2}'
mcp-melcloud-home --tool get_energy '{"from": "2026-12-01", "to": "today"}'
mcp-melcloud-home --tool get_error_log
```

## Use it from an MCP client

Run `--login` once first (above): whatever the client, the server finds the account in the keychain and needs no environment.

### Claude Desktop: one-click extension (recommended)

```sh
./scripts/pack-mcpb.sh        # needs cargo + npx; builds target/mcp-melcloud-home.mcpb
open target/mcp-melcloud-home.mcpb
```

Claude Desktop shows an install dialog. There is nothing to fill in; "Enable control tools" is off unless you turn it on. Update the extension by re-running the script and opening the new bundle.

### Claude Desktop: manual config

Quit Claude Desktop first (⌘Q): it rewrites this file itself. Then edit `~/Library/Application Support/Claude/claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "melcloud-home": { "command": "/Users/you/.cargo/bin/mcp-melcloud-home" }
  }
}
```

Use an absolute path (no `~`).

### Claude Code

```sh
claude mcp add melcloud-home -- ~/.cargo/bin/mcp-melcloud-home
```

## Control

The control tools change what a real heating system does. They are not registered unless `MELCLOUD_ALLOW_WRITE=1` is set (in the extension: the "Enable control tools" setting).

- **Dry run by default.** A call returns what would change and the current state without sending anything; it has to be repeated with `dry_run: false` to act.
- **Checked against the unit.** Only fields the official app sends, only values inside the unit's own range and step (`limits` in `get_status`), nothing for a zone or a mode the unit does not have, nothing when the unit is offline.
- **No needless write.** A value that is already set is not sent.
- **Read back.** After a write the state is read again (twice at most, a few seconds apart) and the answer says whether the unit shows the change.
- **Notes.** The answer flags what can surprise: an active schedule that may override the change, a room target on a zone that is not driven by the room temperature.

```sh
MELCLOUD_ALLOW_WRITE=1 mcp-melcloud-home --tool set_zone '{"zone": 1, "target_c": 19.5}'
# {"dry_run":true,"unit":"Heat pump","would_change":{"zone":1,"target_c":{"from":21.0,"to":19.5}},"current":{…},"notes":[…]}
MELCLOUD_ALLOW_WRITE=1 mcp-melcloud-home --tool set_zone '{"zone": 1, "target_c": 19.5, "dry_run": false}'
# {"dry_run":false,"unit":"Heat pump","changed":{…},"applied":true,"before":{…},"after":{…},"notes":[…]}
```

`--call` stays read-only whatever the setting.

## Reverse-engineering helper

`--call` sends one raw `GET` to the API and prints the JSON, to explore an endpoint before a tool is built on it:

```sh
mcp-melcloud-home --call /context
mcp-melcloud-home --call '/monitor/atwunit/{unit}/errorlog'
mcp-melcloud-home --call /report/v1/combined-energy 'unitId={unit:Heat pump}' period=Daily \
  from=2026-12-06T23:00:00.0000000Z to=2026-12-07T23:00:00.0000000Z
```

`{unit}` stands for the id of the account's only unit and `{unit:Name}` for the id of the unit with that name, so ids never need copying around.

The output is the API's own, with your ids, names and e-mail: keep it out of bug reports and commits. `--call` never writes.

## Use it as a library

The crate is also a library (`mcp_melcloud_home`): the same client and tools, without the stdio transport. A host such as an app brings its own secret store (the `SecretStore` trait: read, write and delete a named value) in place of the macOS login keychain, and runs the tools by name:

```rust
use mcp_melcloud_home::{client::Client, config::Config, server};
use mcp_melcloud_home::session::{Credentials, Store};

let client = Client::with_store(Config::default(), Store::host(my_keychain))?;
// Once, from the host's sign-in form: checks the account and stores it.
client.sign_in(&Credentials { email, password }).await?;
// Then, in any later process:
let json = server::run(&client, "get_status", "{}").await?;
```

The store receives the same two items as the keychain (the credentials and the refresh token), in the same form. The refresh token is single-use: the store must return exactly what was last written, and that item must not be synchronised to another device (each device signs in for itself). Nothing is read from the environment and `/usr/bin/security` is never run on that path. The control tools answer only with `allow_write: true` in the `Config`, and keep their `dry_run` default.

## Environment

All optional.

| Variable | Default | Purpose |
|---|---|---|
| `MELCLOUD_ACCOUNT` | – | Account e-mail: with `MELCLOUD_PASSWORD`, or to prefill `--login` |
| `MELCLOUD_PASSWORD` | – | Password. Bypasses the keychain: nothing is stored |
| `MELCLOUD_ALLOW_WRITE` | off | `1` to expose the control tools |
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

- [x] Verify the sign-in and `/context` on a real air-to-water unit, and record it in the API notes.
- [x] The MCP server with `get_status`.
- [x] More read tools: energy, water temperatures, error log.
- [x] Claude Desktop extension (`.mcpb`).
- [x] Zone and power control (`set_zone`, `set_power`) behind `MELCLOUD_ALLOW_WRITE`, with `dry_run` by default and a read-back.
- [x] Confirm a room target change on a real unit.
- [ ] Confirm a zone mode change and `set_power` on a real unit; hot-water control (target, boost) on a unit that has a tank.
- [ ] CI and release workflows.

## Credits

The API knowledge comes from the reverse-engineering work of [andrew-blake/melcloudhome](https://github.com/andrew-blake/melcloudhome), [erwindouna/aiomelcloudhome](https://github.com/erwindouna/aiomelcloudhome) and [OlivierZal/melcloud-api](https://github.com/OlivierZal/melcloud-api). No code was taken from them.

Not affiliated with Mitsubishi Electric.

## License

MIT
