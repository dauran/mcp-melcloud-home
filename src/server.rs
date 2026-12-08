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
use crate::status;

type ToolResult = Result<String, String>;

const INSTRUCTIONS: &str = "The user's Mitsubishi Electric heat pump(s) as MELCloud Home shows \
them, mainly air-to-water units (Ecodan): get_status gives the current state of each unit \
(running or idle, room temperatures and targets per zone, outdoor temperature, hot-water \
tank when there is one, faults). Values come from Mitsubishi's cloud, which the unit updates \
about once a minute: they can lag slightly. Temperatures are in °C. Read-only for now: this \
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
