//! MCP tools. Outputs are compact JSON shaped for an LLM: readable key names, numbers not
//! numeric strings, no internal ids, e-mail or credentials.

use std::sync::Arc;

use rmcp::{
    ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::client::{ApiError, Client};
use crate::context::{self, Unit};
use crate::control::{self, Casing, Plan, ZoneMode};
use crate::energy::{self, Granularity, Range};
use crate::reports;
use crate::status;
use crate::temperatures::{self, Window};
use crate::util::{get_ci, local_now};

type ToolResult = Result<String, String>;

const INSTRUCTIONS: &str = "The user's Mitsubishi Electric heat pump(s) as MELCloud Home shows \
them, mainly air-to-water units (Ecodan): get_status gives the current state of each unit \
(running or idle, room temperatures and targets per zone, outdoor temperature, hot-water \
tank when there is one, faults); get_temperatures gives the history of the water temperatures \
(flow and return, per zone) and of the outdoor temperature over one day; get_energy gives \
the electricity consumed and the heat produced, per hour or per day; get_error_log lists \
the faults the unit recorded. Values come from \
Mitsubishi's cloud, which the unit updates about once a minute: they can lag slightly. \
Temperatures are in °C; dates and times are local to the heat pump. Control tools (set_zone, \
set_power), \
when the user enabled them, change a real heating system: they default to dry_run=true, so \
show the user what would change and ask before calling again with dry_run=false. If a tool reports an authentication error, tell the \
user to run `mcp-melcloud-home --login` in a terminal, then retry.";

#[derive(Clone)]
pub struct MelcloudServer {
    client: Arc<Client>,
    tool_router: ToolRouter<Self>,
}

impl MelcloudServer {
    pub fn new(client: Client) -> Self {
        let mut tool_router = Self::tools();
        if client.config().allow_write {
            tool_router.merge(Self::write_tools());
        }
        Self {
            client: Arc::new(client),
            tool_router,
        }
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetPowerParams {
    /// Name of the air-to-water unit. Optional when the account has only one.
    #[serde(default)]
    pub unit: Option<String>,
    /// true to switch the unit on, false to switch it off.
    pub on: bool,
    /// When true (default), check the change and return what it would do without sending
    /// anything.
    #[serde(default = "yes")]
    pub dry_run: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetZoneParams {
    /// Name of the air-to-water unit. Optional when the account has only one.
    #[serde(default)]
    pub unit: Option<String>,
    /// Heating zone: 1 or 2.
    pub zone: u8,
    /// New room target in °C, within the `limits` get_status reports. Unchanged if omitted.
    #[serde(default)]
    pub target_c: Option<f64>,
    /// New way of driving the zone. Unchanged if omitted.
    #[serde(default)]
    pub mode: Option<ZoneMode>,
    /// When true (default), check the change and return what it would do without sending
    /// anything.
    #[serde(default = "yes")]
    pub dry_run: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusParams {
    /// Name of one unit, as the user named it in the app (case-insensitive). Default: every
    /// unit of the account.
    #[serde(default)]
    pub unit: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TemperaturesParams {
    /// Name of the air-to-water unit. Optional when the account has only one.
    #[serde(default)]
    pub unit: Option<String>,
    /// Local day: "YYYY-MM-DD", "today" or "yesterday". Default: today.
    #[serde(default)]
    pub date: Option<String>,
    /// Start of the window, "HH:MM" local. Default: midnight.
    #[serde(default)]
    pub from_time: Option<String>,
    /// End of the window, "HH:MM" local ("24:00" = end of day). Default: end of day, or
    /// now for today.
    #[serde(default)]
    pub to_time: Option<String>,
    /// Size of a row in minutes, 1 to 120. Default: 30. At most 300 rows per call: use a
    /// small step with a narrow window to look at cycles.
    #[serde(default)]
    pub step_minutes: Option<u32>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorLogParams {
    /// Name of the air-to-water unit. Optional when the account has only one.
    #[serde(default)]
    pub unit: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnergyParams {
    /// Name of the air-to-water unit. Optional when the account has only one.
    #[serde(default)]
    pub unit: Option<String>,
    /// First local day: "YYYY-MM-DD", "today" or "yesterday". Default: today, or `to`.
    #[serde(default)]
    pub from: Option<String>,
    /// Last local day, inclusive, same formats. Default: `from`.
    #[serde(default)]
    pub to: Option<String>,
    /// hour or day. Default: hour for a single day, day for several. At most 7 days per
    /// call by hour, 31 by day.
    #[serde(default)]
    pub granularity: Option<Granularity>,
}

#[tool_router(router = tools, vis = "pub")]
impl MelcloudServer {
    /// Current state of the heat pump(s). For an air-to-water unit: `power`, `standby`,
    /// `activity` (what it is doing now: idle, heating, hot_water, cooling, freeze_stat,
    /// legionella_prevention), `outdoor_c`, and per zone the measured `room_c`, the
    /// `target_c` and the `mode` driving it (room = room thermostat, flow = fixed water
    /// temperature, curve = weather compensation; cool_room / cool_flow when cooling).
    /// `target_c` is the room set point: it only steers the zone in room mode.
    /// `hot_water` (tank_c, target_c, boost, prohibited) is present only when the unit has
    /// a tank. `in_error` / `error_code` report a fault, `connected` whether the unit
    /// reaches the cloud. `limits` gives the allowed set-point ranges and step,
    /// `energy_reports` whether energy figures exist and if they are measured or estimated
    /// by the unit.
    #[tool(annotations(
        title = "Heat pump status",
        read_only_hint = true,
        open_world_hint = true
    ))]
    async fn get_status(&self, Parameters(p): Parameters<StatusParams>) -> ToolResult {
        status(&self.client, p.unit.as_deref()).await
    }

    /// Water and outdoor temperatures of an air-to-water unit over one local day, as rows
    /// of `step_minutes`. Each cell is the mean over the row's period (the unit logs a
    /// reading when a value changes, in 0.5 °C steps; a value holds until the next one).
    /// Columns, when the unit has them: `flow_c` / `return_c` (water leaving and coming
    /// back to the heat pump), `zone1_flow_c` / `zone1_return_c`, `zone2_flow_c` /
    /// `zone2_return_c`, `tank_c` / `tank_target_c` (hot water), `boiler_flow_c` /
    /// `boiler_return_c`, `outdoor_c` (the outdoor unit's own sensor). `time` is the start
    /// of the row. `activity` lists what the unit was doing as [from, to, what]: heating,
    /// hot_water, cooling, freeze_stat or legionella. History starts when the unit was
    /// added to MELCloud Home.
    #[tool(annotations(
        title = "Heat pump temperatures",
        read_only_hint = true,
        open_world_hint = true
    ))]
    async fn get_temperatures(&self, Parameters(p): Parameters<TemperaturesParams>) -> ToolResult {
        temperatures(&self.client, &p).await
    }

    /// Electricity consumed and heat produced by an air-to-water unit, in kWh, per hour
    /// or per day. By hour, rows are [start, consumed_kwh, produced_kwh] and only the
    /// hours with a figure are listed; by day, [date, consumed_kwh, produced_kwh, cop,
    /// outdoor_avg_c]. `cop` is produced / consumed (heat delivered per kWh of
    /// electricity). `figures` tells whether the unit measures its energy or estimates
    /// it: estimated figures are indicative, not a meter. `total` sums the rows; days
    /// without any figure are listed in `no_data`. The current hour moves until it is
    /// over. History starts when the unit was added to MELCloud Home and goes back about
    /// three months.
    #[tool(annotations(
        title = "Heat pump energy (kWh)",
        read_only_hint = true,
        open_world_hint = true
    ))]
    async fn get_energy(&self, Parameters(p): Parameters<EnergyParams>) -> ToolResult {
        energy(&self.client, &p).await
    }

    /// Faults recorded by an air-to-water unit, most recent first (at most 50): `time`,
    /// the manufacturer's `code`, a `reason` when the cloud gives one, and `cleared` when
    /// the fault ended. An empty list means the unit never reported a fault. For a fault
    /// in progress, get_status shows `in_error` and `error_code`.
    #[tool(annotations(
        title = "Heat pump error log",
        read_only_hint = true,
        open_world_hint = true
    ))]
    async fn get_error_log(&self, Parameters(p): Parameters<ErrorLogParams>) -> ToolResult {
        error_log(&self.client, p.unit.as_deref()).await
    }
}

// ---------------------------------------------------------------------------
// Control tools (registered only with MELCLOUD_ALLOW_WRITE=1)
// ---------------------------------------------------------------------------

#[tool_router(router = write_tools, vis = "pub")]
impl MelcloudServer {
    /// Change a heating zone of an air-to-water unit: its room target (`target_c`) and/or
    /// the way it is driven (`mode`: room = room thermostat, flow = fixed water
    /// temperature, curve = weather compensation; cool_room / cool_flow on units that
    /// cool). The room target only steers a zone in room mode. The change is checked
    /// against the unit's own ranges and steps, and nothing is sent for a value that is
    /// already set. dry_run defaults to true: it returns `would_change` and `current`
    /// without touching the unit. With dry_run=false the change is sent and the state is
    /// read back: `applied` says whether the unit shows it, with `before` and `after`.
    /// `notes` flag what the user should know (an active schedule may override the
    /// change, a target that does not steer the zone…). This acts on real heating: get
    /// the user's agreement on the dry run first.
    #[tool(annotations(
        title = "Set heating zone",
        read_only_hint = false,
        destructive_hint = true,
        idempotent_hint = true,
        open_world_hint = true
    ))]
    async fn set_zone(&self, Parameters(p): Parameters<SetZoneParams>) -> ToolResult {
        set_zone(&self.client, &p).await
    }

    /// Switch an air-to-water unit on or off as a whole: off stops the heating in every
    /// zone (and the hot water when there is a tank) until it is switched on again. Not a
    /// way to lower the heating: use set_zone for that. dry_run defaults to true and
    /// returns `would_change` and `current` without touching the unit; with dry_run=false
    /// the change is sent and read back (`applied`, `before`, `after`). This acts on real
    /// heating: get the user's agreement on the dry run first, all the more in winter.
    #[tool(annotations(
        title = "Switch heat pump on or off",
        read_only_hint = false,
        destructive_hint = true,
        idempotent_hint = true,
        open_world_hint = true
    ))]
    async fn set_power(&self, Parameters(p): Parameters<SetPowerParams>) -> ToolResult {
        set_power(&self.client, &p).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for MelcloudServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "mcp-melcloud-home",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }
}

/// `--tool`: run a tool by name with its arguments as a JSON object, as an MCP client
/// would.
pub async fn run(client: &Client, name: &str, arguments: &str) -> ToolResult {
    fn parse<T: serde::de::DeserializeOwned>(arguments: &str) -> Result<T, String> {
        serde_json::from_str(arguments).map_err(|e| format!("arguments: {e}"))
    }
    match name {
        "get_status" => {
            let p: StatusParams = parse(arguments)?;
            status(client, p.unit.as_deref()).await
        }
        "get_temperatures" => temperatures(client, &parse(arguments)?).await,
        "get_energy" => energy(client, &parse(arguments)?).await,
        "get_error_log" => {
            let p: ErrorLogParams = parse(arguments)?;
            error_log(client, p.unit.as_deref()).await
        }
        "set_zone" => set_zone(client, &parse(arguments)?).await,
        "set_power" => set_power(client, &parse(arguments)?).await,
        other => Err(format!(
            "unknown tool '{other}' (get_status, get_temperatures, get_energy, get_error_log, \
             set_zone, set_power)"
        )),
    }
}

/// `get_status`, also what `--login` and `--check` print.
pub async fn status(client: &Client, unit: Option<&str>) -> ToolResult {
    let context = client
        .get("/context", &[])
        .await
        .map_err(|e| e.to_string())?;
    status::status(&context, unit).map(|v| v.to_string())
}

/// `get_temperatures`.
pub async fn temperatures(client: &Client, p: &TemperaturesParams) -> ToolResult {
    let window = Window::resolve(
        p.date.as_deref(),
        p.from_time.as_deref(),
        p.to_time.as_deref(),
        p.step_minutes,
        local_now(),
    )?;
    let context = client
        .get("/context", &[])
        .await
        .map_err(|e| e.to_string())?;
    let units = context::units(&context);
    let unit = context::pick_air_to_water(&units, p.unit.as_deref())?;
    let id = unit.id().ok_or("this unit has no id in /context")?;
    let query = window.query(id);
    let query: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let payload = client
        .get("/report/v1/internaltemperatures", &query)
        .await
        .map_err(|e| e.to_string())?;
    let chart = reports::chart(&payload).ok_or("unexpected answer from the temperature report")?;
    Ok(temperatures::shape(chart, unit, &window).to_string())
}

/// `get_energy`.
pub async fn energy(client: &Client, p: &EnergyParams) -> ToolResult {
    let (today, _) = local_now();
    let range = Range::resolve(p.from.as_deref(), p.to.as_deref(), p.granularity, today)?;
    let context = client
        .get("/context", &[])
        .await
        .map_err(|e| e.to_string())?;
    let units = context::units(&context);
    let unit = context::pick_air_to_water(&units, p.unit.as_deref())?;
    let figures = status::energy_reports(unit);
    if figures == "none" {
        return Err(format!(
            "'{}' reports no energy figures (neither measured nor estimated)",
            unit.name()
        ));
    }
    let id = unit.id().ok_or("this unit has no id in /context")?;
    let mut days = Vec::new();
    for date in range.days() {
        let query = energy::query(id, date);
        let query: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let payload = client
            .get("/report/v1/combined-energy", &query)
            .await
            .map_err(|e| format!("{date}: {e}"))?;
        let chart = reports::chart(&payload)
            .ok_or_else(|| format!("{date}: unexpected answer from the energy report"))?;
        days.push(energy::day(chart, date));
    }
    Ok(energy::shape(unit, figures, &range, &days).to_string())
}

/// `set_zone`.
pub async fn set_zone(client: &Client, p: &SetZoneParams) -> ToolResult {
    apply(client, p.unit.as_deref(), p.dry_run, |unit| {
        control::zone(unit, p.zone, p.target_c, p.mode)
    })
    .await
}

/// `set_power`.
pub async fn set_power(client: &Client, p: &SetPowerParams) -> ToolResult {
    apply(client, p.unit.as_deref(), p.dry_run, |unit| {
        control::power(unit, p.on)
    })
    .await
}

const WRITES_DISABLED: &str = "control is disabled: set MELCLOUD_ALLOW_WRITE=1 (or enable it \
                               in the extension's settings) to let this server change what \
                               the heat pump does";
const NOT_SHOWN_YET: &str = "MELCloud Home accepted the change but does not show it yet: \
                             check get_status in a minute";

/// How long to wait before each read-back of `/context` after a write (two at most).
#[cfg(not(test))]
const READ_BACK_SECS: [u64; 2] = [2, 4];
#[cfg(test)]
const READ_BACK_SECS: [u64; 2] = [0, 0];

/// Plan a change on one unit, then either describe it (`dry_run`) or send it and read the
/// state back.
async fn apply(
    client: &Client,
    unit: Option<&str>,
    dry_run: bool,
    plan: impl Fn(&Unit<'_>) -> Result<Plan, String>,
) -> ToolResult {
    if !client.config().allow_write {
        return Err(WRITES_DISABLED.to_owned());
    }
    let context = client
        .get("/context", &[])
        .await
        .map_err(|e| e.to_string())?;
    let units = context::units(&context);
    let unit = context::pick_air_to_water(&units, unit)?;
    let plan = plan(unit)?;
    let before = control::snapshot(unit);

    let mut out = Map::new();
    out.insert("dry_run".into(), dry_run.into());
    out.insert("unit".into(), unit.name().into());
    let mut notes = plan.notes.clone();
    if plan.is_noop() || dry_run {
        if !plan.is_noop() {
            out.insert("would_change".into(), plan.changes.clone().into());
        }
        out.insert("current".into(), before);
        out.insert("notes".into(), notes.into());
        return Ok(Value::Object(out).to_string());
    }

    let id = unit.id().ok_or("this unit has no id in /context")?;
    let path = format!("/monitor/atwunit/{id}");
    // Clients disagree on the spelling of a zone mode in this body. A refused request
    // changes nothing, so the other spelling is tried once.
    let sent = match client.put(&path, &plan.body(Casing::Camel)).await {
        Err(ApiError::BadRequest(_)) if plan.sends_mode() => {
            let retry = client.put(&path, &plan.body(Casing::Pascal)).await;
            if retry.is_ok() {
                eprintln!(
                    "mcp-melcloud-home: zone mode accepted in PascalCase, refused in camelCase"
                );
            }
            retry
        }
        first => {
            if first.is_ok() && plan.sends_mode() {
                eprintln!("mcp-melcloud-home: zone mode accepted in camelCase");
            }
            first
        }
    };
    sent.map_err(|e| e.to_string())?;

    // The unit takes the change through the cloud: give it a moment, twice at most.
    let (mut applied, mut after) = (false, Value::Null);
    for wait in READ_BACK_SECS {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        match client.get("/context", &[]).await {
            Ok(context) => {
                let units = context::units(&context);
                if let Some(unit) = units.iter().find(|u| u.id() == Some(id)) {
                    applied = plan.applied(unit);
                    after = control::snapshot(unit);
                }
            }
            Err(e) => after = json!({ "read_back_error": e.to_string() }),
        }
        if applied {
            break;
        }
    }
    if !applied {
        notes.push(NOT_SHOWN_YET.to_owned());
    }
    out.insert("changed".into(), plan.changes.clone().into());
    out.insert("applied".into(), applied.into());
    out.insert("before".into(), before);
    out.insert("after".into(), after);
    out.insert("notes".into(), notes.into());
    Ok(Value::Object(out).to_string())
}

/// At most this many entries of the error log.
const MAX_ERRORS: usize = 50;

/// `get_error_log`.
pub async fn error_log(client: &Client, unit: Option<&str>) -> ToolResult {
    let context = client
        .get("/context", &[])
        .await
        .map_err(|e| e.to_string())?;
    let units = context::units(&context);
    let unit = context::pick_air_to_water(&units, unit)?;
    let id = unit.id().ok_or("this unit has no id in /context")?;
    let log = client
        .get(&format!("/monitor/atwunit/{id}/errorlog"), &[])
        .await
        .map_err(|e| e.to_string())?;
    Ok(shape_error_log(unit.name(), &log).to_string())
}

/// The log is a list of `{timestamp, errorCode, errorReason, clearedTimestamp}`. Only
/// those four fields are passed on, under readable names.
fn shape_error_log(unit: &str, log: &Value) -> Value {
    let mut errors: Vec<Map<String, Value>> = log
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry.is_object())
        .map(|entry| {
            let mut out = Map::new();
            for (key, name) in [
                ("timestamp", "time"),
                ("errorCode", "code"),
                ("errorReason", "reason"),
                ("clearedTimestamp", "cleared"),
            ] {
                let value = get_ci(entry, key).filter(|v| !v.is_null() && *v != &json!(""));
                if let Some(value) = value {
                    out.insert(name.into(), value.clone());
                }
            }
            out
        })
        .filter(|entry| !entry.is_empty())
        .collect();
    // Most recent first: ISO timestamps sort as text.
    errors.sort_by(|a, b| {
        let time =
            |e: &Map<String, Value>| e.get("time").and_then(Value::as_str).map(str::to_owned);
        time(b).cmp(&time(a))
    });
    errors.truncate(MAX_ERRORS);
    json!({ "unit": unit, "errors": errors })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc as StdArc, Mutex};

    use super::*;
    use crate::config::Config;
    use crate::mock::{self, Request, Response};
    use crate::session::Store;

    const UNIT_ID: &str = "99999999-8888-7777-6666-555555555555";

    /// A stand-in for the API: `/context` from the fixture, and a `PUT` that applies what
    /// it is sent to it.
    struct Api {
        context: Value,
        puts: Vec<Value>,
        /// Refuse zone modes spelt this way with a `400`.
        refuse: Option<Casing>,
        /// Answer `200` but change nothing.
        ignore_writes: bool,
        /// Refuse every write with a `400`.
        refuse_all: bool,
    }

    fn handle(api: &mut Api, req: Request) -> Response {
        assert_eq!(req.header("authorization"), Some("Bearer test-token"));
        if req.method == "GET" && req.path == "/context" {
            return Response::json(200, &api.context.to_string());
        }
        assert_eq!(
            (req.method.as_str(), req.path.as_str()),
            ("PUT", &*format!("/monitor/atwunit/{UNIT_ID}"))
        );
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(
            body.as_object().unwrap().len(),
            12,
            "every field must be present"
        );
        api.puts.push(body.clone());
        if api.refuse_all {
            return Response::json(400, r#"{"detail":"no"}"#).status(400);
        }
        let settings = api.context["buildings"][0]["airToWaterUnits"][0]["settings"]
            .as_array_mut()
            .unwrap();
        let mut set = |name: String, value: String| {
            settings.retain(|s| s["name"] != name);
            settings.push(json!({"name": name, "value": value}));
        };
        if let Some(on) = body["power"].as_bool()
            && !api.ignore_writes
        {
            set(
                "Power".to_owned(),
                if on { "True" } else { "False" }.to_owned(),
            );
        }
        for zone in 1..=2 {
            if let Some(mode) = body[format!("operationModeZone{zone}")].as_str() {
                let camel = mode.starts_with(|c: char| c.is_lowercase());
                if api.refuse == Some(if camel { Casing::Camel } else { Casing::Pascal }) {
                    return Response::json(400, "").status(400);
                }
                if !api.ignore_writes {
                    let mut pascal = mode.to_owned();
                    pascal[..1].make_ascii_uppercase();
                    set(format!("OperationModeZone{zone}"), pascal);
                }
            }
            if let Some(target) = body[format!("setTemperatureZone{zone}")].as_f64() {
                if !api.ignore_writes {
                    set(format!("SetTemperatureZone{zone}"), target.to_string());
                }
            }
        }
        Response::json(200, "")
    }

    async fn fixture(
        allow_write: bool,
        tweak: impl FnOnce(&mut Api),
    ) -> (StdArc<Mutex<Api>>, Client) {
        let mut api = Api {
            context: context::fixtures::context(),
            puts: Vec::new(),
            refuse: None,
            ignore_writes: false,
            refuse_all: false,
        };
        // One air-to-water unit, so that no name is needed.
        api.context["buildings"][0]["airToWaterUnits"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        tweak(&mut api);
        let api = StdArc::new(Mutex::new(api));
        let shared = api.clone();
        let base = mock::serve(move |req| handle(&mut shared.lock().unwrap(), req)).await;
        let mut cfg = Config::from_env();
        cfg.base_url = base.clone();
        cfg.auth_url = base;
        cfg.allow_write = allow_write;
        let client = Client::with_store(cfg, Store::memory(None))
            .unwrap()
            .without_pacing();
        client.assume_signed_in("test-token").await;
        (api, client)
    }

    fn zone_params(json: &str) -> SetZoneParams {
        serde_json::from_str(json).unwrap()
    }

    async fn set(client: &Client, json: &str) -> Value {
        serde_json::from_str(&set_zone(client, &zone_params(json)).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_dry_run_sends_nothing() {
        let (api, client) = fixture(true, |_| {}).await;
        // dry_run is the default.
        let out = set(&client, r#"{"zone": 1, "target_c": 19.5}"#).await;
        assert_eq!(
            out,
            json!({
                "dry_run": true, "unit": "Heat pump",
                "would_change": {"zone": 1, "target_c": {"from": 21.0, "to": 19.5}},
                "current": {"power": true, "activity": "heating", "zones": [
                    {"zone": 1, "mode": "room", "room_c": 20.5, "target_c": 21.0},
                    {"zone": 2, "mode": "curve", "room_c": 18.5, "target_c": 18.0}
                ]},
                "notes": ["a schedule is active on this unit: its next step may override this change"]
            })
        );
        assert!(api.lock().unwrap().puts.is_empty());
        assert!(!out.to_string().contains("9999"));
    }

    #[tokio::test]
    async fn a_change_is_sent_once_and_read_back() {
        let (api, client) = fixture(true, |_| {}).await;
        let out = set(
            &client,
            r#"{"zone": 1, "target_c": 19.5, "dry_run": false}"#,
        )
        .await;
        assert_eq!(out["applied"], true);
        assert_eq!(
            out["changed"],
            json!({"zone": 1, "target_c": {"from": 21.0, "to": 19.5}})
        );
        assert_eq!(out["before"]["zones"][0]["target_c"], 21.0);
        assert_eq!(out["after"]["zones"][0]["target_c"], 19.5);
        assert_eq!(out["notes"].as_array().unwrap().len(), 1);
        let api = api.lock().unwrap();
        assert_eq!(api.puts.len(), 1);
        assert_eq!(api.puts[0]["setTemperatureZone1"], 19.5);
        assert!(api.puts[0]["power"].is_null() && api.puts[0]["operationModeZone1"].is_null());
    }

    #[tokio::test]
    async fn what_is_already_set_is_not_sent() {
        let (api, client) = fixture(true, |_| {}).await;
        let out = set(&client, r#"{"zone": 1, "target_c": 21, "dry_run": false}"#).await;
        assert_eq!(out["notes"], json!(["nothing to change: already set"]));
        assert!(out.get("applied").is_none() && out.get("would_change").is_none());
        assert!(api.lock().unwrap().puts.is_empty());
    }

    #[tokio::test]
    async fn a_zone_mode_goes_out_in_the_spelling_the_api_takes() {
        // Accepts camelCase: one request.
        let (api, client) = fixture(true, |_| {}).await;
        let out = set(&client, r#"{"zone": 2, "mode": "flow", "dry_run": false}"#).await;
        assert_eq!(
            (
                out["applied"].clone(),
                out["after"]["zones"][1]["mode"].clone()
            ),
            (json!(true), json!("flow"))
        );
        assert_eq!(api.lock().unwrap().puts.len(), 1);
        assert_eq!(
            api.lock().unwrap().puts[0]["operationModeZone2"],
            "heatFlowTemperature"
        );

        // Refuses camelCase: the PascalCase spelling follows, once.
        let (api, client) = fixture(true, |api| api.refuse = Some(Casing::Camel)).await;
        let out = set(&client, r#"{"zone": 2, "mode": "flow", "dry_run": false}"#).await;
        assert_eq!(out["applied"], true);
        let api = api.lock().unwrap();
        assert_eq!(api.puts.len(), 2);
        assert_eq!(api.puts[1]["operationModeZone2"], "HeatFlowTemperature");
    }

    #[tokio::test]
    async fn an_out_of_range_target_never_leaves() {
        let (api, client) = fixture(true, |_| {}).await;
        let err = set_zone(
            &client,
            &zone_params(r#"{"zone": 1, "target_c": 45, "dry_run": false}"#),
        )
        .await
        .unwrap_err();
        assert!(err.contains("10 to 30"), "{err}");
        assert!(api.lock().unwrap().puts.is_empty());
    }

    #[tokio::test]
    async fn a_refused_write_is_an_error() {
        let (api, client) = fixture(true, |api| api.refuse_all = true).await;
        // A target alone: one attempt, no second spelling to try.
        let err = set_zone(
            &client,
            &zone_params(r#"{"zone": 1, "target_c": 19.5, "dry_run": false}"#),
        )
        .await
        .unwrap_err();
        assert!(err.contains("HTTP 400") && !err.contains("9999"), "{err}");
        assert_eq!(api.lock().unwrap().puts.len(), 1);
        // A mode: both spellings, then the error.
        let err = set_zone(
            &client,
            &zone_params(r#"{"zone": 2, "mode": "flow", "dry_run": false}"#),
        )
        .await
        .unwrap_err();
        assert!(err.contains("HTTP 400"), "{err}");
        assert_eq!(api.lock().unwrap().puts.len(), 3);
    }

    #[tokio::test]
    async fn a_change_the_cloud_does_not_show_is_reported_as_pending() {
        let (api, client) = fixture(true, |api| api.ignore_writes = true).await;
        let out = set(
            &client,
            r#"{"zone": 1, "target_c": 19.5, "dry_run": false}"#,
        )
        .await;
        assert_eq!(out["applied"], false);
        assert_eq!(out["after"]["zones"][0]["target_c"], 21.0);
        assert!(
            out["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n == NOT_SHOWN_YET)
        );
        assert_eq!(api.lock().unwrap().puts.len(), 1);
    }

    #[tokio::test]
    async fn switches_the_unit_off_and_on() {
        let (api, client) = fixture(true, |_| {}).await;
        let run = |json: &'static str| {
            let client = &client;
            async move {
                let p: SetPowerParams = serde_json::from_str(json).unwrap();
                serde_json::from_str::<Value>(&set_power(client, &p).await.unwrap()).unwrap()
            }
        };
        let out = run(r#"{"on": false}"#).await;
        assert_eq!(
            out["would_change"],
            json!({"power": {"from": true, "to": false}})
        );
        assert!(api.lock().unwrap().puts.is_empty());

        let out = run(r#"{"on": false, "dry_run": false}"#).await;
        assert_eq!(
            (&out["applied"], &out["after"]["power"]),
            (&json!(true), &json!(false))
        );
        assert!(
            out["notes"][0]
                .as_str()
                .unwrap()
                .contains("stops the heating")
        );
        assert_eq!(api.lock().unwrap().puts.len(), 1);
        assert_eq!(api.lock().unwrap().puts[0]["power"], false);

        // Already off: nothing more is sent.
        let out = run(r#"{"on": false, "dry_run": false}"#).await;
        assert_eq!(out["notes"], json!(["nothing to change: already set"]));
        let out = run(r#"{"on": true, "dry_run": false}"#).await;
        assert_eq!(out["after"]["power"], true);
        assert_eq!(api.lock().unwrap().puts.len(), 2);
    }

    #[tokio::test]
    async fn control_is_off_unless_enabled() {
        let (api, client) = fixture(false, |_| {}).await;
        let err = set_zone(
            &client,
            &zone_params(r#"{"zone": 1, "target_c": 19.5, "dry_run": false}"#),
        )
        .await
        .unwrap_err();
        assert!(err.contains("MELCLOUD_ALLOW_WRITE"), "{err}");
        assert!(api.lock().unwrap().puts.is_empty());
        // And the tool is not even listed.
        let names = |server: &MelcloudServer| -> Vec<String> {
            let mut names: Vec<String> = server
                .tool_router
                .list_all()
                .into_iter()
                .map(|t| t.name.to_string())
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            names(&MelcloudServer::new(client)),
            [
                "get_energy",
                "get_error_log",
                "get_status",
                "get_temperatures"
            ]
        );
        let (_, client) = fixture(true, |_| {}).await;
        assert_eq!(
            names(&MelcloudServer::new(client)),
            [
                "get_energy",
                "get_error_log",
                "get_status",
                "get_temperatures",
                "set_power",
                "set_zone"
            ]
        );
    }

    #[test]
    fn tool_arguments_are_checked() {
        let p: TemperaturesParams =
            serde_json::from_str(r#"{"date": "yesterday", "step_minutes": 5}"#).unwrap();
        assert_eq!(
            (p.date.as_deref(), p.step_minutes, p.unit),
            (Some("yesterday"), Some(5), None)
        );
        let p: EnergyParams = serde_json::from_str(r#"{"granularity": "day"}"#).unwrap();
        assert_eq!(p.granularity, Some(Granularity::Day));
        assert!(
            serde_json::from_str::<StatusParams>("{}")
                .unwrap()
                .unit
                .is_none()
        );
        // A misspelt argument is an error, not a silent default.
        assert!(serde_json::from_str::<TemperaturesParams>(r#"{"step": 5}"#).is_err());
        assert!(serde_json::from_str::<EnergyParams>(r#"{"granularity": "week"}"#).is_err());
    }

    #[test]
    fn an_empty_error_log_is_an_empty_list() {
        // The real answer for a unit that never had a fault (2026-12-08).
        assert_eq!(
            shape_error_log("Heat pump", &json!([])),
            json!({"unit": "Heat pump", "errors": []})
        );
        assert_eq!(
            shape_error_log("Heat pump", &Value::Null)["errors"],
            json!([])
        );
    }

    #[test]
    fn error_log_entries_are_renamed_and_sorted() {
        // Entry shape as other clients describe it, made-up values.
        let log = json!([
            {"timestamp": "2026-11-30T06:02:29Z", "errorCode": "E4", "errorReason": null, "clearedTimestamp": null,
             "unitId": "99999999-8888-7777-6666-555555555555"},
            {"Timestamp": "2026-12-02T18:40:00Z", "ErrorCode": "L9", "ErrorReason": "Low flow", "ClearedTimestamp": "2026-12-02T19:05:00Z"},
            {"timestamp": "", "errorCode": ""},
            "not an entry"
        ]);
        let out = shape_error_log("Heat pump", &log);
        assert_eq!(
            out["errors"],
            json!([
                {"time": "2026-12-02T18:40:00Z", "code": "L9", "reason": "Low flow", "cleared": "2026-12-02T19:05:00Z"},
                {"time": "2026-11-30T06:02:29Z", "code": "E4"}
            ])
        );
        assert!(!out.to_string().contains("9999"));
    }

    #[test]
    fn the_error_log_is_capped() {
        let log: Vec<Value> = (0..80)
            .map(|i| json!({"timestamp": format!("2026-11-{:02}T00:00:{:02}Z", 1 + i % 28, i % 60), "errorCode": "E4"}))
            .collect();
        let out = shape_error_log("Heat pump", &Value::Array(log));
        assert_eq!(out["errors"].as_array().unwrap().len(), MAX_ERRORS);
        assert_eq!(
            out["errors"][0]["time"].as_str().unwrap()[..10],
            *"2026-11-28"
        );
    }
}
