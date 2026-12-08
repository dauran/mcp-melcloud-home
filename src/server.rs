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

use crate::client::Client;
use crate::context;
use crate::reports;
use crate::status;
use crate::temperatures::{self, Window};
use crate::util::local_now;

type ToolResult = Result<String, String>;

const INSTRUCTIONS: &str = "The user's Mitsubishi Electric heat pump(s) as MELCloud Home shows \
them, mainly air-to-water units (Ecodan): get_status gives the current state of each unit \
(running or idle, room temperatures and targets per zone, outdoor temperature, hot-water \
tank when there is one, faults); get_temperatures gives the history of the water temperatures \
(flow and return, per zone) and of the outdoor temperature over one day. Values come from \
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
pub struct StatusParams {
    /// Name of one unit, as the user named it in the app (case-insensitive). Default: every
    /// unit of the account.
    #[serde(default)]
    pub unit: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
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
