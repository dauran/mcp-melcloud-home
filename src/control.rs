//! Changing what an air-to-water unit does: `PUT /monitor/atwunit/{id}`.
//!
//! This is production heating equipment. A change is first turned into a [`Plan`], checked
//! against what the unit reports about itself: only fields the official app sends, only
//! values inside the unit's own ranges and steps, nothing when the value is already set.
//! The plan also knows what `/context` must show once the unit has taken the change.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::context::Unit;
use crate::status;

/// The body always carries every field; `null` means "leave as is". The four
/// `set…FlowTemperature…` fields are never set: the app does not send them.
const FIELDS: [&str; 12] = [
    "power",
    "setTankWaterTemperature",
    "forcedHotWaterMode",
    "setTemperatureZone1",
    "setTemperatureZone2",
    "operationModeZone1",
    "operationModeZone2",
    "inStandbyMode",
    "setHeatFlowTemperatureZone1",
    "setCoolFlowTemperatureZone1",
    "setHeatFlowTemperatureZone2",
    "setCoolFlowTemperatureZone2",
];

/// Room targets when the unit's own range is missing or implausible.
const FALLBACK_RANGE: (f64, f64) = (10.0, 30.0);

/// How a zone is driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ZoneMode {
    /// Room thermostat: the unit aims at the zone's target room temperature.
    Room,
    /// Fixed water (flow) temperature.
    Flow,
    /// Weather compensation curve.
    Curve,
    /// Cooling on the room temperature.
    CoolRoom,
    /// Cooling with a fixed water temperature.
    CoolFlow,
}

impl ZoneMode {
    /// The name `/context` reports.
    fn api(self) -> &'static str {
        match self {
            ZoneMode::Room => "HeatRoomTemperature",
            ZoneMode::Flow => "HeatFlowTemperature",
            ZoneMode::Curve => "HeatCurve",
            ZoneMode::CoolRoom => "CoolRoomTemperature",
            ZoneMode::CoolFlow => "CoolFlowTemperature",
        }
    }

    fn cooling(self) -> bool {
        matches!(self, ZoneMode::CoolRoom | ZoneMode::CoolFlow)
    }
}

/// Spelling of a zone mode in the request body. `/context` reports PascalCase; clients
/// disagree on what the `PUT` accepts (see `docs/melcloud-home-api.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Casing {
    Camel,
    Pascal,
}

/// A validated change, ready to send.
#[derive(Debug)]
pub struct Plan {
    /// Body fields to set, zone modes spelt as `/context` reports them.
    fields: Vec<(&'static str, Value)>,
    /// Settings `/context` shows once the change is in: `(name, value)`.
    expect: Vec<(String, Value)>,
    /// What changes, for the person: `{"target_c": {"from": 19.0, "to": 19.5}}`.
    pub changes: Map<String, Value>,
    /// Things worth knowing before or after applying.
    pub notes: Vec<String>,
}

impl Plan {
    /// Everything asked for is already set.
    pub fn is_noop(&self) -> bool {
        self.fields.is_empty()
    }

    pub fn sends_mode(&self) -> bool {
        self.fields
            .iter()
            .any(|(key, _)| key.starts_with("operationMode"))
    }

    /// The request body: every field, `null` except the ones to change.
    pub fn body(&self, casing: Casing) -> Value {
        let mut body: Map<String, Value> = FIELDS
            .iter()
            .map(|key| ((*key).to_owned(), Value::Null))
            .collect();
        for (key, value) in &self.fields {
            let value = match (value.as_str(), casing) {
                (Some(mode), Casing::Camel) if key.starts_with("operationMode") => {
                    let mut chars = mode.chars();
                    let first = chars
                        .next()
                        .map_or(String::new(), |c| c.to_lowercase().to_string());
                    Value::String(first + chars.as_str())
                }
                _ => value.clone(),
            };
            body.insert((*key).to_owned(), value);
        }
        Value::Object(body)
    }

    /// Whether `unit` (a fresh `/context`) shows the change.
    pub fn applied(&self, unit: &Unit<'_>) -> bool {
        let settings = unit.settings();
        self.expect
            .iter()
            .all(|(name, want)| match (settings.get(name), want) {
                (Some(Value::Number(got)), Value::Number(want)) => got
                    .as_f64()
                    .zip(want.as_f64())
                    .is_some_and(|(a, b)| (a - b).abs() < 0.01),
                (Some(got), want) => got == want,
                (None, _) => false,
            })
    }
}

/// Checks shared by every change, and the notes they leave.
fn prepare(unit: &Unit<'_>) -> Result<Vec<String>, String> {
    if unit.raw.get("isConnected").and_then(Value::as_bool) == Some(false) {
        return Err(format!(
            "'{}' is not connected to MELCloud Home: a change would not reach it",
            unit.name()
        ));
    }
    let mut notes = Vec::new();
    if unit.raw.get("scheduleEnabled").and_then(Value::as_bool) == Some(true) {
        notes.push(
            "a schedule is active on this unit: its next step may override this change".to_owned(),
        );
    }
    Ok(notes)
}

/// Change the room target and/or the driving mode of a zone.
pub fn zone(
    unit: &Unit<'_>,
    zone: u8,
    target_c: Option<f64>,
    mode: Option<ZoneMode>,
) -> Result<Plan, String> {
    let name = unit.name();
    let flag = |cap: &str| unit.capability(cap).and_then(Value::as_bool);
    if !(1..=2).contains(&zone) {
        return Err(format!("zone {zone}: expected 1 or 2"));
    }
    if zone == 2 && flag("hasZone2") != Some(true) {
        return Err(format!("'{name}' has no zone 2"));
    }
    if target_c.is_none() && mode.is_none() {
        return Err("nothing to change: give target_c and/or mode".to_owned());
    }
    let mut notes = prepare(unit)?;
    let settings = unit.settings();
    let current_mode = settings
        .get(&format!("OperationModeZone{zone}"))
        .and_then(Value::as_str);
    let cooling = match mode {
        Some(mode) => mode.cooling(),
        None => current_mode.is_some_and(|m| m.starts_with("Cool")),
    };

    let mut plan = Plan {
        fields: Vec::new(),
        expect: Vec::new(),
        changes: Map::new(),
        notes: Vec::new(),
    };
    plan.changes.insert("zone".into(), zone.into());

    if let Some(mode) = mode {
        if mode.cooling() && settings.get("HasCoolingMode").and_then(Value::as_bool) != Some(true) {
            return Err(format!("'{name}' has no cooling mode"));
        }
        if matches!(mode, ZoneMode::Room | ZoneMode::CoolRoom)
            && flag(&format!("hasThermostatZone{zone}")) == Some(false)
        {
            return Err(format!(
                "zone {zone} of '{name}' has no room thermostat: it cannot be driven on the \
                 room temperature"
            ));
        }
        if current_mode != Some(mode.api()) {
            let key = if zone == 1 {
                "operationModeZone1"
            } else {
                "operationModeZone2"
            };
            plan.fields.push((key, mode.api().into()));
            plan.expect
                .push((format!("OperationModeZone{zone}"), mode.api().into()));
            plan.changes.insert(
                "mode".into(),
                json!({
                    "from": current_mode.map(status::zone_mode),
                    "to": status::zone_mode(mode.api())
                }),
            );
        }
    }

    if let Some(target) = target_c {
        let (min, max) = target_range(unit);
        if !target.is_finite() || target < min || target > max {
            return Err(format!(
                "target_c {target}: '{name}' accepts {min} to {max} °C"
            ));
        }
        // Half degrees when the unit says so, and never when cooling.
        let step = if flag("hasHalfDegrees") == Some(true) && !cooling {
            0.5
        } else {
            1.0
        };
        if ((target / step).round() * step - target).abs() > 1e-9 {
            return Err(format!(
                "target_c {target}: '{name}' takes steps of {step} °C here"
            ));
        }
        let current = settings
            .get(&format!("SetTemperatureZone{zone}"))
            .and_then(Value::as_f64);
        if current.is_none_or(|c| (c - target).abs() >= 0.01) {
            let key = if zone == 1 {
                "setTemperatureZone1"
            } else {
                "setTemperatureZone2"
            };
            plan.fields.push((key, json!(target)));
            plan.expect
                .push((format!("SetTemperatureZone{zone}"), json!(target)));
            plan.changes
                .insert("target_c".into(), json!({"from": current, "to": target}));
        }
        // A room target only steers a zone driven on the room temperature.
        let effective = mode.map(ZoneMode::api).or(current_mode);
        if let Some(driven) = effective.filter(|m| !m.ends_with("RoomTemperature")) {
            notes.push(format!(
                "zone {zone} is driven in {} mode: its room target does not steer it",
                status::zone_mode(driven)
            ));
        }
    }

    if settings.get("Power").and_then(Value::as_bool) == Some(false) {
        notes.push("the unit is switched off: this applies once it is switched on".to_owned());
    }
    if plan.is_noop() {
        notes = vec!["nothing to change: already set".to_owned()];
    }
    plan.notes = notes;
    Ok(plan)
}

/// Switch the whole unit on or off.
pub fn power(unit: &Unit<'_>, on: bool) -> Result<Plan, String> {
    let mut notes = prepare(unit)?;
    let current = unit.settings().get("Power").and_then(Value::as_bool);
    let mut plan = Plan {
        fields: Vec::new(),
        expect: Vec::new(),
        changes: Map::new(),
        notes: Vec::new(),
    };
    if current == Some(on) {
        plan.notes = vec!["nothing to change: already set".to_owned()];
        return Ok(plan);
    }
    plan.fields.push(("power", on.into()));
    plan.expect.push(("Power".to_owned(), on.into()));
    plan.changes
        .insert("power".into(), json!({"from": current, "to": on}));
    if !on {
        let hot_water = unit.capability("hasHotWater").and_then(Value::as_bool) == Some(true);
        notes.insert(
            0,
            format!(
                "switching the unit off stops the heating in every zone{}",
                if hot_water { " and the hot water" } else { "" }
            ),
        );
    }
    plan.notes = notes;
    Ok(plan)
}

/// The unit's range for a room target, when it is a sane one.
fn target_range(unit: &Unit<'_>) -> (f64, f64) {
    let cap = |name: &str| unit.capability(name).and_then(Value::as_f64);
    match (cap("minSetTemperature"), cap("maxSetTemperature")) {
        (Some(min), Some(max)) if (5.0..=35.0).contains(&min) && min < max && max <= 35.0 => {
            (min, max)
        }
        _ => FALLBACK_RANGE,
    }
}

/// What the control tools show before and after: the settings they can change.
pub fn snapshot(unit: &Unit<'_>) -> Value {
    let settings = unit.settings();
    let mut out = Map::new();
    if let Some(power) = settings.get("Power").filter(|v| !v.is_null()) {
        out.insert("power".into(), power.clone());
    }
    if let Some(mode) = settings.get("OperationMode").and_then(Value::as_str) {
        out.insert("activity".into(), status::activity(mode).into());
    }
    out.insert("zones".into(), status::zones(unit).into());
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{self, fixtures};

    /// The fixture's first unit: zone 1 `room` at 21, zone 2 `curve` at 18, half degrees,
    /// 10–30 °C, no cooling, a schedule.
    fn with<T>(check: impl FnOnce(&Unit<'_>) -> T) -> T {
        let context = fixtures::context();
        let units = context::units(&context);
        check(&units[0])
    }

    /// The same unit with some settings or capabilities replaced.
    fn patched(settings: &[(&str, &str)], caps: &[(&str, Value)], top: &[(&str, Value)]) -> Value {
        let mut context = fixtures::context();
        let unit = &mut context["buildings"][0]["airToWaterUnits"][0];
        for (name, value) in settings {
            let list = unit["settings"].as_array_mut().unwrap();
            list.retain(|s| s["name"] != *name);
            list.push(json!({"name": name, "value": value}));
        }
        for (name, value) in caps {
            unit["capabilities"][*name] = value.clone();
        }
        for (name, value) in top {
            unit[*name] = value.clone();
        }
        context
    }

    #[test]
    fn plans_a_target_change() {
        with(|unit| {
            let plan = zone(unit, 1, Some(19.5), None).unwrap();
            assert!(!plan.is_noop() && !plan.sends_mode());
            assert_eq!(
                Value::Object(plan.changes.clone()),
                json!({"zone": 1, "target_c": {"from": 21.0, "to": 19.5}})
            );
            // Every field is in the body, null except the one to change.
            let body = plan.body(Casing::Camel);
            assert_eq!(body.as_object().unwrap().len(), 12);
            assert_eq!(body["setTemperatureZone1"], 19.5);
            let set: Vec<&String> = body
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, _)| k)
                .collect();
            assert_eq!(set, ["setTemperatureZone1"]);
            assert_eq!(plan.body(Casing::Pascal), body);
            assert_eq!(
                plan.notes,
                ["a schedule is active on this unit: its next step may override this change"]
            );
        });
    }

    #[test]
    fn plans_a_mode_change_in_both_spellings() {
        with(|unit| {
            let plan = zone(unit, 2, None, Some(ZoneMode::Flow)).unwrap();
            assert!(plan.sends_mode());
            assert_eq!(
                Value::Object(plan.changes.clone()),
                json!({"zone": 2, "mode": {"from": "curve", "to": "flow"}})
            );
            assert_eq!(
                plan.body(Casing::Camel)["operationModeZone2"],
                "heatFlowTemperature"
            );
            assert_eq!(
                plan.body(Casing::Pascal)["operationModeZone2"],
                "HeatFlowTemperature"
            );
            assert!(plan.body(Casing::Camel)["operationModeZone1"].is_null());
        });
    }

    #[test]
    fn a_target_on_a_zone_not_driven_by_the_room_is_flagged() {
        with(|unit| {
            // Zone 2 is on the weather curve.
            let plan = zone(unit, 2, Some(19.0), None).unwrap();
            assert!(
                plan.notes.iter().any(|n| n.contains("curve mode")),
                "{:?}",
                plan.notes
            );
            // Switching it to the room thermostat in the same call: no such note.
            let plan = zone(unit, 2, Some(19.0), Some(ZoneMode::Room)).unwrap();
            assert!(!plan.notes.iter().any(|n| n.contains("does not steer")));
            assert_eq!(plan.body(Casing::Camel)["setTemperatureZone2"], 19.0);
            assert_eq!(
                plan.body(Casing::Camel)["operationModeZone2"],
                "heatRoomTemperature"
            );
            // And moving zone 1 away from the room thermostat is flagged too.
            let plan = zone(unit, 1, Some(20.0), Some(ZoneMode::Curve)).unwrap();
            assert!(plan.notes.iter().any(|n| n.contains("curve mode")));
        });
    }

    #[test]
    fn what_is_already_set_is_not_sent() {
        with(|unit| {
            let plan = zone(unit, 1, Some(21.0), Some(ZoneMode::Room)).unwrap();
            assert!(plan.is_noop());
            assert_eq!(plan.notes, ["nothing to change: already set"]);
            assert_eq!(Value::Object(plan.changes.clone()), json!({"zone": 1}));
            // Only the part that differs goes out.
            let plan = zone(unit, 1, Some(21.0), Some(ZoneMode::Curve)).unwrap();
            assert!(plan.body(Casing::Camel)["setTemperatureZone1"].is_null());
            assert_eq!(plan.body(Casing::Camel)["operationModeZone1"], "heatCurve");
        });
    }

    #[test]
    fn refuses_what_the_unit_cannot_take() {
        with(|unit| {
            let err = |z, t, m| zone(unit, z, t, m).unwrap_err();
            assert!(err(3, Some(20.0), None).contains("1 or 2"));
            assert!(err(0, Some(20.0), None).contains("1 or 2"));
            assert!(err(1, None, None).contains("nothing to change"));
            assert!(err(1, Some(9.5), None).contains("10 to 30"));
            assert!(err(1, Some(30.5), None).contains("10 to 30"));
            assert!(err(1, Some(f64::NAN), None).contains("accepts"));
            assert!(err(1, Some(20.3), None).contains("steps of 0.5"));
            assert!(err(1, None, Some(ZoneMode::CoolRoom)).contains("no cooling"));
        });
        let context = fixtures::context();
        let units = context::units(&context);
        // "Annexe": one zone, whole degrees.
        assert!(
            zone(&units[1], 2, Some(20.0), None)
                .unwrap_err()
                .contains("no zone 2")
        );
        assert!(
            zone(&units[1], 1, Some(20.5), None)
                .unwrap_err()
                .contains("steps of 1")
        );
        assert!(zone(&units[1], 1, Some(21.0), None).is_ok());

        let offline = patched(&[], &[], &[("isConnected", json!(false))]);
        let err = zone(&context::units(&offline)[0], 1, Some(20.0), None).unwrap_err();
        assert!(err.contains("not connected"), "{err}");

        let no_stat = patched(&[], &[("hasThermostatZone2", json!(false))], &[]);
        let err = zone(&context::units(&no_stat)[0], 2, None, Some(ZoneMode::Room)).unwrap_err();
        assert!(err.contains("no room thermostat"), "{err}");
    }

    #[test]
    fn falls_back_on_a_sane_range_when_the_unit_reports_nonsense() {
        let odd = patched(
            &[],
            &[
                ("minSetTemperature", json!(0)),
                ("maxSetTemperature", json!(0)),
            ],
            &[],
        );
        let units = context::units(&odd);
        assert!(zone(&units[0], 1, Some(30.0), None).is_ok());
        assert!(
            zone(&units[0], 1, Some(31.0), None)
                .unwrap_err()
                .contains("10 to 30")
        );
        assert!(zone(&units[0], 1, Some(9.0), None).is_err());
    }

    #[test]
    fn cooling_takes_whole_degrees() {
        let cool = patched(&[("HasCoolingMode", "True")], &[], &[]);
        let units = context::units(&cool);
        assert!(
            zone(&units[0], 1, Some(24.5), Some(ZoneMode::CoolRoom))
                .unwrap_err()
                .contains("steps of 1")
        );
        let plan = zone(&units[0], 1, Some(24.0), Some(ZoneMode::CoolRoom)).unwrap();
        assert_eq!(
            plan.body(Casing::Camel)["operationModeZone1"],
            "coolRoomTemperature"
        );
    }

    #[test]
    fn a_unit_switched_off_is_flagged() {
        let off = patched(
            &[("Power", "False")],
            &[],
            &[("scheduleEnabled", json!(false))],
        );
        let plan = zone(&context::units(&off)[0], 1, Some(20.0), None).unwrap();
        assert_eq!(
            plan.notes,
            ["the unit is switched off: this applies once it is switched on"]
        );
    }

    #[test]
    fn knows_when_the_change_is_in() {
        let plan = with(|unit| zone(unit, 1, Some(19.5), Some(ZoneMode::Curve)).unwrap());
        with(|unit| assert!(!plan.applied(unit)));
        let half = patched(&[("SetTemperatureZone1", "19.5")], &[], &[]);
        assert!(!plan.applied(&context::units(&half)[0]));
        let done = patched(
            &[
                ("SetTemperatureZone1", "19.5"),
                ("OperationModeZone1", "HeatCurve"),
            ],
            &[],
            &[],
        );
        assert!(plan.applied(&context::units(&done)[0]));
    }

    #[test]
    fn plans_a_power_change() {
        with(|unit| {
            let plan = power(unit, false).unwrap();
            assert_eq!(
                Value::Object(plan.changes.clone()),
                json!({"power": {"from": true, "to": false}})
            );
            let body = plan.body(Casing::Camel);
            assert_eq!(body["power"], false);
            assert_eq!(
                body.as_object()
                    .unwrap()
                    .values()
                    .filter(|v| !v.is_null())
                    .count(),
                1
            );
            assert!(!plan.sends_mode());
            assert_eq!(
                plan.notes,
                [
                    "switching the unit off stops the heating in every zone",
                    "a schedule is active on this unit: its next step may override this change"
                ]
            );
            assert!(!plan.applied(unit));
            // Already on.
            let plan = power(unit, true).unwrap();
            assert!(plan.is_noop());
            assert_eq!(plan.notes, ["nothing to change: already set"]);
        });
        let context = fixtures::context();
        let units = context::units(&context);
        // "Annexe" has a tank.
        let plan = power(&units[1], false).unwrap();
        assert!(
            plan.notes[0].ends_with("every zone and the hot water"),
            "{:?}",
            plan.notes
        );

        let off = patched(&[("Power", "False")], &[], &[]);
        let units = context::units(&off);
        let plan = power(&units[0], true).unwrap();
        assert_eq!(plan.body(Casing::Pascal)["power"], true);
        assert!(!plan.notes.iter().any(|n| n.contains("stops the heating")));
        assert!(power(&units[0], false).unwrap().is_noop());

        let offline = patched(&[], &[], &[("isConnected", json!(false))]);
        assert!(
            power(&context::units(&offline)[0], false)
                .unwrap_err()
                .contains("not connected")
        );
    }

    #[test]
    fn snapshots_what_can_be_changed() {
        with(|unit| {
            assert_eq!(
                snapshot(unit),
                json!({
                    "power": true, "activity": "heating",
                    "zones": [
                        {"zone": 1, "mode": "room", "room_c": 20.5, "target_c": 21.0},
                        {"zone": 2, "mode": "curve", "room_c": 18.5, "target_c": 18.0}
                    ]
                })
            );
        });
    }
}
