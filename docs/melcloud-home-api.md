# MELCloud Home API (mobile app), reverse-engineered

There is no public documentation. These notes describe the HTTP API behind the **MELCloud Home** mobile app (Mitsubishi Electric), which replaces the older MELCloud (`app.melcloud.com`, a different API that is not covered here).

✅ = called and checked against a real account by this server, with the date. 🔍 = read in another project's code or notes, not exercised by this server yet.

**Status on 2026-12-09:** the sign-in, the token refresh, `GET /context`, the answers of `internaltemperatures`, `combined-energy` and the error log, and the write of a room target are ✅, checked with `mcp-melcloud-home --login`, `--check`, `--call` and `--tool` on an account with one air-to-water unit (two zones, no hot-water tank, `ftcModel: "ftC7"`). Everything else is 🔍: put together from three independent open-source clients that agree on the hosts, the OAuth client and the endpoints (see [Sources](#sources)). Each section turns ✅ as it is verified.

All values in the examples are made up; the shapes are the ones reported.

## The pieces

| Host | Role |
|---|---|
| `auth.melcloudhome.com` | Identity server (OAuth 2 / OpenID Connect; the endpoint names and the `IdentityServerApi` scope point to Duende IdentityServer): `/connect/par`, `/connect/authorize`, `/connect/token` |
| `live-melcloudhome.auth.eu-west-1.amazoncognito.com` | AWS Cognito hosted login page: where the e-mail and password are checked |
| `mobile.bff.melcloudhome.com` | The mobile app's API ("BFF"): JSON, bearer token. **The one this server uses** |
| `www.melcloudhome.com` | The web app and its own API under `/api/`, with a cookie session and an `x-csrf: 1` header. Not used (see [Not used](#not-used)) |
| `ws.melcloudhome.com` | WebSocket pushing state changes to the apps. Not used |

## Authentication

The mobile app is a public OAuth client: authorization-code grant with PKCE (S256) and a pushed authorization request (PAR), no client secret.

✅ 2026-12-08: the flow below, run by this server with its own `User-Agent` (`mcp-melcloud-home/0.1.0`) from the PAR to the tokens, was accepted at the first attempt. What that run does not tell: which of the two shapes of step 4 the identity server used (the server follows both and does not log its hops).

| Parameter | Value |
|---|---|
| `client_id` | `homemobile` |
| `redirect_uri` | `melcloudhome://` |
| `scope` | `openid profile email offline_access IdentityServerApi` |

### 1. Pushed authorization request ✅

```http
POST /connect/par HTTP/1.1
Host: auth.melcloudhome.com
Content-Type: application/x-www-form-urlencoded

response_type=code&state=<random>&code_challenge=<S256 of the verifier>&code_challenge_method=S256&client_id=homemobile&scope=openid+profile+email+offline_access+IdentityServerApi&redirect_uri=melcloudhome%3A%2F%2F
```

`201` with `{"request_uri": "urn:ietf:params:oauth:request_uri:…", "expires_in": …}`.

### 2. Authorize → the Cognito login page ✅

```http
GET /connect/authorize?client_id=homemobile&request_uri=urn%3Aietf%3A… HTTP/1.1
Host: auth.melcloudhome.com
```

A chain of `302`s (identity server → Cognito `/oauth2/authorize` → Cognito `/login?client_id=…&redirect_uri=…&state=…`) ending on an HTML login page. Cookies set along the way must be sent back (the identity server's correlation cookies, Cognito's `XSRF-TOKEN`).

If the identity server already holds a session for these cookies it can skip the login page and go straight to step 4. A client that starts every sign-in with an empty cookie jar never sees that.

### 3. The login form ✅

The page carries a hidden `_csrf` input. The form is posted to the page's own URL, query string included:

```http
POST /login?client_id=…&redirect_uri=…&response_type=code&scope=…&state=… HTTP/1.1
Host: live-melcloudhome.auth.eu-west-1.amazoncognito.com
Content-Type: application/x-www-form-urlencoded
Cookie: XSRF-TOKEN=…
Origin: https://live-melcloudhome.auth.eu-west-1.amazoncognito.com
Referer: <the page's URL>

_csrf=<from the page>&username=<e-mail>&password=<password>&cognitoAsfData=
```

- Accepted: `302` back to the identity server.
- Refused 🔍: the login page again (`200`), with the reason in `<p id="loginErrorMessage">`.
- No captcha or bot protection on this form ✅. Whether an account with two-step verification gets an extra page is unknown.

### 4. Back to the app ✅

The identity server finishes with more redirects. Two shapes have been reported between the Cognito callback and the end:

- plain `302`s down to `Location: melcloudhome://?code=<code>&scope=…&state=<state>&session_state=…&iss=…`;
- a `200` page at `/Redirect?RedirectUri=<url-encoded target>` (a meta refresh: the target can be a custom scheme), whose target is `/connect/authorize/callback?client_id=homemobile&request_uri=…`, itself answering `302` to the `melcloudhome://` URL.

`mcp-melcloud-home` handles both: it follows `Location` headers, and on a `200` that is not the login form it takes the `RedirectUri` query parameter, or a `/connect/authorize/callback?…` or `melcloudhome://…code=…` link found in the page.

### 5. Code → tokens ✅

```http
POST /connect/token HTTP/1.1
Host: auth.melcloudhome.com
Content-Type: application/x-www-form-urlencoded

grant_type=authorization_code&code=<code>&redirect_uri=melcloudhome%3A%2F%2F&code_verifier=<verifier>&client_id=homemobile
```

```json
{
  "id_token": "…",
  "access_token": "…",
  "expires_in": 3600,
  "token_type": "Bearer",
  "refresh_token": "…",
  "scope": "openid profile email offline_access IdentityServerApi"
}
```

### 6. Refresh ✅

```http
POST /connect/token HTTP/1.1
Host: auth.melcloudhome.com
Content-Type: application/x-www-form-urlencoded

grant_type=refresh_token&refresh_token=<refresh token>&client_id=homemobile
```

Same answer as step 5, with a **new** refresh token. ✅ 2026-12-08: a separate process started right after the sign-in renewed its access token this way.

- **Refresh tokens are single-use** 🔍. Presenting one that was already used answers `400` (`invalid_grant`). Two processes sharing one refresh token therefore race: the loser must pick up the winner's new token or sign in again.
- **Access token lifetime: `expires_in: 3600`** ✅, from both the code grant and the refresh grant.
- **Refresh token lifetime: unknown.** IdentityServer's defaults would be 15 days sliding, 30 days absolute; nothing confirms Mitsubishi kept them.
- **Sessions are per sign-in**, as far as OAuth goes: signing in on the phone creates another refresh-token chain and should leave this one alone. Not verified (see [Open questions](#open-questions)).

### What this server does

- `--login` runs steps 1–5 once and stores, in the macOS keychain (service `mcp-melcloud-home`): the e-mail and password (account `login`) and the refresh token (account `refresh-token`).
- Before each renewal the refresh token is read from the keychain again, never from memory; the new one is written back at once.
- A refused refresh token is retried once if the keychain holds a different one by then (another process got there first), otherwise the server signs in again with the stored credentials. A `429` or `5xx` from the identity server never triggers a sign-in.
- The password is only ever posted to a login form served over HTTPS by the identity server's own host or a `*.amazoncognito.com` host.

## Calling the API

```http
GET /context HTTP/1.1
Host: mobile.bff.melcloudhome.com
Authorization: Bearer <access token>
Accept: application/json
User-Agent: mcp-melcloud-home/0.1.0
```

- **User-Agent**: the iOS app sends `MonitorAndControl.App.Mobile/52 CFNetwork/… Darwin/…` 🔍. This server sends its own name and is served ✅ (`MELCLOUD_USER_AGENT` overrides it).
- **Rate limits** 🔍: undocumented. An integration polling `/context` every 60 s and the energy reports every 30 min, with 0.5 s between requests, reports never having seen a `429`. Another client plans for one anyway: honour `Retry-After`, or stay away for two hours without it. This server never polls and spaces its requests by 0.5 s.
- `401`: the access token is expired or revoked. Renew once and retry.
- `/context` answering `404` has been reported for an account that has no home set up yet (the token is fine: a bad one gets `401`).
- The report endpoints answer `500` for windows they do not like (see below) rather than `400`.

## `GET /context` ✅

Everything about the account in one call: the user, the buildings, each unit with its current state and capabilities. Shared units come in a separate `guestBuildings` list with the same shape 🔍.

✅ 2026-12-08 for what this server reads: `buildings[].name` / `timezone`, and in `airToWaterUnits[]` the fields `givenDisplayName`, `timeZone`, `ftcModel`, `isConnected`, `isInError`, `scheduleEnabled`, `settings` and `capabilities`. The other keys of the example (`id`s, `macAddress`, `rssi`, `schedule`, `holidayMode`, `frostProtection`, the user's fields) are 🔍: the server has not printed them yet.

```json
{
  "id": "11111111-2222-3333-4444-555555555555",
  "firstname": "Jane",
  "lastname": "Doe",
  "email": "jane.doe@example.com",
  "language": "en",
  "country": "FR",
  "numberOfDevicesAllowed": 10,
  "numberOfBuildingsAllowed": 2,
  "buildings": [
    {
      "id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
      "name": "Home",
      "timezone": "Europe/Paris",
      "airToWaterUnits": [
        {
          "id": "99999999-8888-7777-6666-555555555555",
          "givenDisplayName": "Heat pump",
          "macAddress": "AABBCCDDEEFF",
          "timeZone": "Europe/Paris",
          "ftcModel": "ftC7",
          "rssi": -30,
          "isConnected": true,
          "isInError": false,
          "settings": [
            { "name": "Power", "value": "True" },
            { "name": "OperationMode", "value": "Stop" }
          ],
          "capabilities": { "hasHotWater": true, "hasZone2": false },
          "schedule": [],
          "scheduleEnabled": true,
          "holidayMode": {},
          "frostProtection": {}
        }
      ],
      "airToAirUnits": []
    }
  ],
  "guestBuildings": []
}
```

The unit `id` is what every other endpoint takes as `unitId`.

### `settings` of an air-to-water unit

A list of `{name, value}` pairs where **every value is a string**: `"True"`, `"21.5"`, `""`. Names seen on the real unit are marked ✅.

| Name | Meaning |
|---|---|
| `Power` ✅ | System on/off |
| `InStandbyMode` ✅ | Standby |
| `OperationMode` ✅ | **Status, not a setting**: what the unit is doing now. `Heating` ✅, `Stop` (idle), `HotWater`, `Cooling`, `FreezeStat`, `LegionellaPrevention`, or a zone mode name while it heats a zone 🔍 |
| `OperationModeZone1`, `OperationModeZone2` ✅ | How the zone is driven: `HeatRoomTemperature` ✅ (room thermostat), `HeatFlowTemperature` ✅ (fixed flow temperature), `HeatCurve` (weather compensation), `CoolRoomTemperature`, `CoolFlowTemperature` 🔍 |
| `RoomTemperatureZone1`, `SetTemperatureZone1` (and `…Zone2`) ✅ | Measured and target room temperature, °C. The target is reported whatever the zone mode |
| `TankWaterTemperature`, `SetTankWaterTemperature` ✅ | Measured and target hot-water tank temperature, °C. **Present even without a tank** (see below) |
| `ProhibitHotWater` ✅ | Hot-water production blocked |
| `ForcedHotWaterMode` ✅ | Hot-water boost |
| `OutdoorTemperature` ✅ | °C |
| `HasCoolingMode` ✅ | Cooling available |
| `HasZone2` ✅ | Free text: `"Full"` on a unit with two zones ✅, `"None"` or `"0"` reported elsewhere 🔍. Use `capabilities.hasZone2` |
| `IsInError`, `ErrorCode` ✅ | Fault state; `ErrorCode` is empty when there is none |

A unit **without a hot-water tank** (`capabilities.hasHotWater: false`) still reports a `SetTankWaterTemperature` and a `TankWaterTemperature` of `25` ✅ (a placeholder, as other clients noted for hardware a unit lacks 🔍): only the capability tells whether there is a tank.

The top-level `rssi` of a unit is reported frozen at `-30` since September 2026: the real Wi-Fi signal is the `rssi` telemetry measure.

### `capabilities` of an air-to-water unit

An object. ✅ 2026-12-08, all the keys of the unit checked:

| Key | Notes |
|---|---|
| `hasHotWater` | `false` on a unit without a tank |
| `hasZone2`, `hasHeatZone1`, `hasHeatZone2` | Zones |
| `hasThermostatZone1`, `hasThermostatZone2`, `hasDualRoomTemperature`, `hasWirelessRemote` | Room sensing |
| `minSetTemperature`, `maxSetTemperature` | Room target range, one for both zones: `10`–`30` |
| `minSetTankTemperature`, `maxSetTankTemperature` | Tank target range: `40`–`65`, reported even without a tank |
| `hasHalfDegrees`, `temperatureIncrement` (`0.5`), `temperatureIncrementOverride` (a string, `"2"`) | Set-point step |
| `hasMeasuredEnergyConsumption`, `hasMeasuredEnergyProduction`, `hasEstimatedEnergyConsumption`, `hasEstimatedEnergyProduction` | Which energy figures exist: estimated only on the unit checked |
| `ftcModel` | A number here (`5`) while the unit's own `ftcModel` is a string (`"ftC7"`) |
| `hasDemandSideControl`, `hasBoiler`, `systemMaxFlowTemperature` (`null`), `maxImportPower`, `maxHeatOutput`, `immersionHeaterCapacity` (all `0`), `temperatureUnit` (`""`), `refridgerentAddress` (sic) | Not used |

`hasStandbyMode`, listed by other clients, is absent from this unit 🔍.

- Energy reports only exist when the consumption and production flags say so; some controllers have none 🔍.
- Other clients found the temperature ranges unreliable (`minSetTankTemperature: 0`) and clamp to 10–30 °C for a zone and 40–60 °C for the tank 🔍. On the unit checked they are plausible.

## Reports

Chart data, as the apps' graphs use it. Common parameters: `unitId`, `period` (`Hourly`, `Daily`…), `from`, `to`. Timestamps are .NET-style with seven fractional digits: `2026-12-07T00:00:00.0000000`.

- With a trailing `Z` the server converts from UTC ✅ 2026-12-08: a request from `2026-12-06T23:00:00.0000000Z` to `2026-12-07T23:00:00.0000000Z` for a unit in Europe/Paris came back as `"from": "2026-12-07T00:00:00", "to": "2026-12-07T23:59:59"`.
- Without a zone marker they are read as the **unit's local time** ✅ 2026-12-08 (`get_temperatures` and `get_energy` both ask this way). That is the form the vendor's apps send: a local day needs no time-zone arithmetic.
- Answers are a one-element list holding a chart definition ✅. Its `datasets` have an `id`, a `label` (a translation key, not text), `data` as `{x, y}` points where `x` is a unit-local timestamp without zone, and Chart.js styling (`backgroundColor`, `borderColor`, `yAxisId`, `pointRadius`, `lineTension`, `borderWidth`, `stepped`, `spanGaps`, `isNonInteractive`, `hidden`) that this server ignores.
- Keys were camelCase on 2026-12-08 ✅. Another client saw `trendsummary` switch to PascalCase (`Datasets`, `Data`, `X`, `Y`) on 2026-11-30 🔍: this server reads every key of a report case-insensitively.

### `GET /report/v1/combined-energy` ✅

Energy of an air-to-water unit: what both vendor apps use for their energy screens.

```
GET /report/v1/combined-energy?unitId=<id>&period=Daily&from=2026-12-07T00:00:00.0000000&to=2026-12-07T23:59:59.0000000
```

```json
[
  {
    "reportPeriod": "daily",
    "datasets": [
      { "id": "interval_energy_consumed", "label": "REPORT.COMBINED_ENERGY_REPORT.LABEL.CONSUMED_ENERGY", "data": [{ "x": "2026-12-07T06:00:00", "y": 0.42 }] },
      { "id": "interval_energy_produced", "label": "REPORT.COMBINED_ENERGY_REPORT.LABEL.PRODUCED_ENERGY", "data": [{ "x": "2026-12-07T06:00:00", "y": 1.6 }] },
      { "id": "outside_temperature", "label": "REPORT.TREND_SUMMARY_REPORT.DATASET.LABELS.OUTDOOR_TEMPERATURE", "data": [{ "x": "2026-12-07T00:00:00", "y": 3 }, { "x": "2026-12-08T00:00:00", "y": 3 }] }
    ],
    "totalConsumedEnergyForPeriod": 6.1,
    "totalProducedEnergyForPeriod": 21.4,
    "scop": 3.5,
    "averageOutdoorTemperature": 3,
    "from": "2026-12-07T00:00:00",
    "to": "2026-12-07T23:59:59",
    "timeUnit": "hour",
    "stepSize": 6
  }
]
```

✅ 2026-12-08, two cases:

- A day **before the unit was registered** in MELCloud Home: the three datasets are there, both energy series are empty (`"data": []`), the totals are `0`, `scop` is `null`, and `outside_temperature` only has a point at the day's midnight and one at the next day's.
- The day of the registration, read through `get_energy`: one point per local hour from the hour of the first reading on, consumed and produced, with two decimals.

Seen through the tool only, so the raw points of a busy day are still as other clients describe them 🔍:

- One point per local hour, in kWh ✅. Hours without activity are left out. The hour in progress is there and moves every minute.
- **Ask for one local day at a time.** A longer window gains a fake point at local midnight repeating the previous value. The next-midnight point of `outside_temperature` above is of that kind ✅: this server drops every point outside the requested day.
- About 91 days of history, and nothing from before the unit joined MELCloud Home ✅.
- Air-to-air units get a `500` here (their energy is on the telemetry endpoint).
- With `hasEstimatedEnergy…` capabilities only, the figures are **estimated** by the unit, not metered.

### `GET /report/v1/internaltemperatures` ✅

Every water temperature of an air-to-water unit in one request, with the outdoor temperature and what the unit was doing.

```
GET /report/v1/internaltemperatures?unitId=<id>&period=Hourly&from=2026-12-08T08:00:00.0000000Z&to=2026-12-08T16:00:00.0000000Z
```

```json
[
  {
    "reportPeriod": "hourly",
    "datasets": [
      { "id": "flow_temperature", "label": "REPORT.INTEMP_REPORT.DATASET.LABELS.FLOW_TEMPERATURE", "data": [
        { "x": "2026-12-08T09:58:51", "y": 41.5 },
        { "x": "2026-12-08T10:00:00", "y": 41.5 },
        { "x": "2026-12-08T10:00:52", "y": 42 }
      ] }
    ],
    "annotations": [
      { "type": "box", "xMin": "2026-12-08T06:12:40", "xMax": "2026-12-08T17:00:00", "backgroundColor": "rgba(241,153,93, 0.5)", "borderWidth": 0, "overlayLabel": "REPORT.COMFORT_GRAPH.OVERLAY_KEY.HEATING" }
    ],
    "annotationLegends": [
      { "label": "REPORT.COMFORT_GRAPH.OVERLAY_KEY.HEATING", "backgroundColor": "rgba(241,153,93, 0.5)", "hasData": true }
    ],
    "previousTriggers": [
      { "trigger": "2026-12-07T23:58:51", "value": 38.5, "measure": "flow_temperature" },
      { "trigger": "9999-12-31T23:59:59", "value": null, "measure": "flow_temperature_boiler" }
    ],
    "timeUnit": "minute",
    "stepSize": 15,
    "from": "2026-12-08T00:00:00",
    "to": "2026-12-08T17:00:00"
  }
]
```

✅ 2026-12-08, one unit with two zones, no tank, no boiler:

- **Datasets**: `flow_temperature`, `return_temperature`, `flow_temperature_zone1`, `return_temperature_zone1`, `flow_temperature_zone2`, `return_temperature_zone2`, `flow_temperature_boiler`, `return_temperature_boiler`, `tank_water_temperature`, `set_tank_water_temperature`, `outside_temperature`.
- **Readings are logged on change**, at most about one a minute, in steps of 0.5 °C (whole degrees for `outside_temperature`): a series is a step function, each value holding until the next point.
- **Synthetic points**: one on every full hour (`10:00:00`) repeating the previous value, and a last one at the response's `to`. They do not change the step function.
- **Hardware the unit lacks** still has a series: empty for `flow_temperature_boiler`, a flat `25` for `return_temperature_boiler` and `tank_water_temperature`, the configured target for `set_tank_water_temperature`. Only `capabilities` (`hasHotWater`, `hasBoiler`, `hasZone2`) tell real series from placeholders.
- **`from` is floored to the unit's local midnight**: asked for 09:00 local, the answer starts at `00:00:00`. `to` is honoured.
- **`annotations`** are the coloured bands of the app's chart: one `box` per period of activity, from `xMin` to `xMax`, whose `overlayLabel` ends in `HEATING`, `HOT_WATER`, `COOLING`, `FREEZE_STAT` or `LEGIONELLA` (the five entries of `annotationLegends`; only `HEATING` seen with data).
- **`previousTriggers`** gives, per measure, the last reading at or before the first point (`trigger`, `value`); a measure that never had one has `9999-12-31T23:59:59` and `null`.
- `outside_temperature` jumps by a few degrees for a minute or two while the flow temperature dips, about once an hour around freezing. This looks like defrost cycles warming the sensor of the outdoor unit; not confirmed.

🔍 from other clients: `period=Daily` gives 30-minute bucket labels instead of reading times; two local days are served at some times of day and refused (`500`) at others, three days always refused; the endpoint can answer `500` to a window it serves moments later.

### `GET /report/v1/trendsummary`, `GET /report/v1/comfort-graph` 🔍

Same parameters. `trendsummary` carries, among others, the outdoor temperature (a dataset whose label contains `OUTDOOR_TEMPERATURE`). Not explored: `internaltemperatures` already has it.

## Telemetry 🔍

Raw series. Here the timestamps are `YYYY-MM-DD HH:MM` (a space, no seconds) and the answers are in UTC.

```
GET /telemetry/telemetry/actual/<unitId>?from=2026-12-07 16:00&to=2026-12-07 20:00&measure=flow_temperature
```

```json
{
  "measureData": [
    {
      "deviceId": "99999999-8888-7777-6666-555555555555",
      "type": "FlowTemperature",
      "values": [
        { "time": "2026-12-07 19:45:12.123456", "value": "41.5" }
      ]
    }
  ]
}
```

- Measures: `flow_temperature`, `return_temperature`, `flow_temperature_zone1`, `return_temperature_zone1`, `flow_temperature_boiler`, `return_temperature_boiler`, `room_temperature`, `rssi`.
- Sparse (0–4 points an hour); values are strings. For `rssi` the answer covers about one hour from `from` whatever the window.

```
GET /telemetry/telemetry/energy/<unitId>?from=2026-12-07 00:00&to=2026-12-07 23:59&interval=Hour&measure=interval_energy_consumed
```

Same shape. Measures: `interval_energy_consumed`, `interval_energy_produced`, `cumulative_energy_consumed_since_last_upload`. For air-to-water units it often withholds the hour in progress, which is why the apps moved to `combined-energy`.

## Error log

```
GET /monitor/atwunit/<unitId>/errorlog
```

✅ 2026-12-08: answers `[]` for a unit that never had a fault. The shape of an entry is 🔍, from other clients:

```json
[
  { "timestamp": "2026-11-30T06:02:29Z", "errorCode": "E4", "errorReason": null, "clearedTimestamp": null }
]
```

## Writes

This is production heating equipment: only fields and values the official apps send are to be used, never out-of-range or experimental ones.

✅ 2026-12-09: a room target was changed and put back through `set_zone` on a real unit (zone 1, half a degree up, then back). Everything else in this section is 🔍: zone modes, power, the other endpoints.

### `PUT /monitor/atwunit/<unitId>` ✅ (room target)

JSON body with every field present, `null` meaning "leave as is":

```json
{
  "power": null,
  "setTemperatureZone1": 20.5,
  "setTemperatureZone2": null,
  "operationModeZone1": null,
  "operationModeZone2": null,
  "setTankWaterTemperature": null,
  "forcedHotWaterMode": null,
  "inStandbyMode": null,
  "setHeatFlowTemperatureZone1": null,
  "setCoolFlowTemperatureZone1": null,
  "setHeatFlowTemperatureZone2": null,
  "setCoolFlowTemperatureZone2": null
}
```

- The request is accepted with all twelve fields present and a single non-null `setTemperatureZone1` ✅. Other clients report `200` with an empty body 🔍 (this server only checks for a success status).
- The new value shows in `/context` within this server's read-back window ✅: 2 s after the write, or 6 s at most. `SetTemperatureZone1` then reads back as the number sent.
- `operationModeZone*` takes the zone modes listed above; there is no `CoolCurve`. **The sources disagree on the casing**: two clients send the names as `/context` reports them (`HeatRoomTemperature`), the third states that the endpoint only accepts camelCase (`heatRoomTemperature`) and answers a bare `400` to PascalCase, "live-probed". A refused request changes nothing, so this server sends camelCase and, on a `400`, the PascalCase spelling once; it logs on stderr which one was accepted.
- Zone targets in 0.5 °C steps when `hasHalfDegrees` ✅ (a half-degree value is taken as is), else 1 °C; cooling always 1 °C 🔍.
- The four `set…FlowTemperature…` fields: the iOS app never sends them, and a write in room mode was reported to change nothing. To be left `null`.
- For air-to-air units the server has been seen answering `200` and silently dropping a combination it cannot honour; nothing equivalent is recorded for air-to-water units.

### What this server does

- Builds the body above with every field, `null` everywhere except what changes. `inStandbyMode` and the four `set…FlowTemperature…` fields are never set.
- Before sending: the unit must be connected, the zone and the mode must exist on it (`hasZone2`, `HasCoolingMode`, `hasThermostatZone*`), a room target must be inside `minSetTemperature`–`maxSetTemperature` (10–30 °C when those are implausible) and on the unit's step. A value `/context` already shows is not sent.
- After a `200`: reads `/context` again after 2 s, and once more 4 s later if the change is not there, then reports whether it is.

### Others

- `POST /monitor/protection/frost`: `{"enabled": true, "min": 9, "max": 11, "units": {"ATW": ["<unitId>"]}}`. `POST /monitor/protection/overheat` has the same shape but the official app has only been seen using it for air-to-air units.
- `/monitor/holidaymode` and the schedule endpoints exist; their bodies are not mapped here.

## Not used

- **The web API** (`www.melcloudhome.com/api/…`): same payloads, but behind a cookie session obtained by scripting the web login, lasting about eight hours with no refresh token. It was down for days in April 2026 while the mobile API kept working.
- **The WebSocket** (`wss://ws.melcloudhome.com/?hash=<hash>`, the hash coming from an AWS Lambda URL called with the bearer token): pushes `unitStateChanged` frames. A request/response MCP server has no use for it.

## Open questions

To settle on a real account, then move to the sections above with a ✅ and a date:

1. How long a refresh token lives unused.
2. Does signing in or out on the phone invalidate this server's refresh token?
3. Whether `combined-energy` leaves out the hours without activity, and what its own totals and `scop` are worth against the sum of the points.
4. The casing of `operationModeZone*` in a `PUT` (see [Writes](#writes)), and whether `power` behaves like a room target.
5. The shapes of `schedule`, `holidayMode` and `frostProtection` in `/context`, and of an error-log entry.

Settled on 2026-12-09: a room target written with the `PUT` above is taken by the unit and shows in `/context` within seconds.

Settled on 2026-12-08: the sign-in works as described with this server's own User-Agent; `expires_in` is 3600; the unit's `settings` and `capabilities` are listed above; the report endpoints take bounds without a zone marker; `combined-energy` has hourly figures for a unit with estimated energy only.

## Sources

Read on 2026-12-08:

- [andrew-blake/melcloudhome](https://github.com/andrew-blake/melcloudhome) (Home Assistant integration, MIT): `custom_components/melcloudhome/api/`, `docs/api/`, `docs/decisions/` (017 on the move to the mobile API, 027 on energy reports), `docs/research/`. Most of the measured behaviour quoted here comes from its notes.
- [erwindouna/aiomelcloudhome](https://github.com/erwindouna/aiomelcloudhome) (Python client): `auth.py`, `aiomelcloudhome.py`, `models/`.
- [OlivierZal/melcloud-api](https://github.com/OlivierZal/melcloud-api) (Node.js client): `src/api/token-auth.ts`, `src/api/home.ts`.
