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

use crate::client::Client;
use crate::context;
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
Temperatures are in °C; dates and times are local to the heat pump. Read-only for now: this \
server cannot change a set point yet. If a tool reports an authentication error, tell the \
user to run `mcp-melcloud-home --login` in a terminal, then retry.";

#[derive(Clone)]
pub struct MelcloudServer {
    client: Arc<Client>,
    tool_router: ToolRouter<Self>,
}

impl MelcloudServer {
    pub fn new(client: Client) -> Self {
        Self {
            client: Arc::new(client),
            tool_router: Self::tools(),
        }
    }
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
        other => Err(format!(
            "unknown tool '{other}' (get_status, get_temperatures, get_energy, get_error_log)"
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
    use super::*;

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
