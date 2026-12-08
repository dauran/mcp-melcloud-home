//! The `get_status` tool: the current state of the units, shaped from `GET /context`.

use serde_json::{Map, Value, json};

use crate::context::{self, Kind, Unit};

/// Current state of every unit, or of the one named `unit`.
pub fn status(context: &Value, unit: Option<&str>) -> Result<Value, String> {
    let units = context::units(context);
    let selected = context::select(&units, unit)?;
    let shaped: Vec<Value> = selected
        .into_iter()
        .map(|u| match u.kind {
            Kind::AirToWater => air_to_water(u),
            Kind::AirToAir => air_to_air(u),
        })
        .collect();
    Ok(json!({ "units": shaped }))
}

fn header(u: &Unit<'_>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("name".into(), u.name().into());
    out.insert("building".into(), u.building.into());
    out.insert("type".into(), u.kind.label().into());
    if let Some(connected) = u.raw.get("isConnected").and_then(Value::as_bool) {
        out.insert("connected".into(), connected.into());
    }
    out
}

fn air_to_water(u: &Unit<'_>) -> Value {
    let s = u.settings();
    let get = |name: &str| s.get(name).filter(|v| !v.is_null()).cloned();
    let flag = |name: &str| u.capability(name).and_then(Value::as_bool);
    let mut out = header(u);

    // Fault state: the unit flag, the setting, or a code on its own.
    let error_code = get("ErrorCode");
    let in_error = u.raw.get("isInError").and_then(Value::as_bool) == Some(true)
        || s.get("IsInError").and_then(Value::as_bool) == Some(true)
        || error_code.is_some();
    out.insert("in_error".into(), in_error.into());
    if let Some(code) = error_code {
        out.insert("error_code".into(), code);
    }

    for (setting, key) in [("Power", "power"), ("InStandbyMode", "standby")] {
        if let Some(v) = get(setting) {
            out.insert(key.into(), v);
        }
    }
    if let Some(mode) = s.get("OperationMode").and_then(Value::as_str) {
        out.insert("activity".into(), activity(mode).into());
    }
    if let Some(v) = get("OutdoorTemperature") {
        out.insert("outdoor_c".into(), v);
    }

    out.insert("zones".into(), zones(u).into());

    // A unit without a tank still reports tank settings (a flat 25 °C placeholder and a
    // target): only the capability says whether there is one.
    let hot_water = flag("hasHotWater") == Some(true);
    if hot_water {
        let mut tank = Map::new();
        for (setting, key) in [
            ("TankWaterTemperature", "tank_c"),
            ("SetTankWaterTemperature", "target_c"),
            ("ForcedHotWaterMode", "boost"),
            ("ProhibitHotWater", "prohibited"),
        ] {
            if let Some(v) = get(setting) {
                tank.insert(key.into(), v);
            }
        }
        out.insert("hot_water".into(), tank.into());
    }
    if s.get("HasCoolingMode").and_then(Value::as_bool) == Some(true) {
        out.insert("cooling_available".into(), true.into());
    }
    if let Some(v) = u.raw.get("scheduleEnabled").and_then(Value::as_bool) {
        out.insert("schedule_enabled".into(), v.into());
    }

    // What a set point may be, for whoever changes one.
    let range = |min: &str, max: &str| -> Option<Value> {
        let (min, max) = (u.capability(min)?.as_f64()?, u.capability(max)?.as_f64()?);
        (min < max).then(|| json!([min, max]))
    };
    let mut limits = Map::new();
    if let Some(r) = range("minSetTemperature", "maxSetTemperature") {
        limits.insert("zone_target_c".into(), r);
    }
    if let Some(half) = flag("hasHalfDegrees") {
        limits.insert("step_c".into(), if half { 0.5 } else { 1.0 }.into());
    }
    if hot_water && let Some(r) = range("minSetTankTemperature", "maxSetTankTemperature") {
        limits.insert("tank_target_c".into(), r);
    }
    if !limits.is_empty() {
        out.insert("limits".into(), limits.into());
    }

    out.insert("energy_reports".into(), energy_reports(u).into());

    Value::Object(out)
}

/// The heating zones of an air-to-water unit: how each is driven, its room temperature and
/// its target.
pub fn zones(u: &Unit<'_>) -> Vec<Value> {
    let s = u.settings();
    let mut zones = Vec::new();
    for n in 1..=2 {
        if n == 2 && u.capability("hasZone2").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let mut zone = Map::new();
        zone.insert("zone".into(), n.into());
        if let Some(mode) = s
            .get(&format!("OperationModeZone{n}"))
            .and_then(Value::as_str)
        {
            zone.insert("mode".into(), zone_mode(mode).into());
        }
        for (setting, key) in [
            ("RoomTemperatureZone", "room_c"),
            ("SetTemperatureZone", "target_c"),
        ] {
            if let Some(v) = s.get(&format!("{setting}{n}")).filter(|v| !v.is_null()) {
                zone.insert(key.into(), v.clone());
            }
        }
        if zone.len() > 1 {
            zones.push(Value::Object(zone));
        }
    }
    zones
}

/// Whether the unit has energy figures, and of which kind: `measured`, `estimated` (by
/// the unit itself, indicative) or `none`.
pub fn energy_reports(u: &Unit<'_>) -> &'static str {
    let both = |a: &str, b: &str| {
        [a, b]
            .iter()
            .all(|name| u.capability(name).and_then(Value::as_bool) == Some(true))
    };
    if both(
        "hasMeasuredEnergyConsumption",
        "hasMeasuredEnergyProduction",
    ) {
        "measured"
    } else if both(
        "hasEstimatedEnergyConsumption",
        "hasEstimatedEnergyProduction",
    ) {
        "estimated"
    } else {
        "none"
    }
}

/// Air-to-air units are not this server's focus: their settings as the API names them.
fn air_to_air(u: &Unit<'_>) -> Value {
    let mut out = header(u);
    out.insert("settings".into(), Value::Object(u.settings()));
    Value::Object(out)
}

/// `OperationMode` is what the unit is doing right now, not a setting.
pub fn activity(mode: &str) -> String {
    match mode {
        "Stop" => "idle".to_owned(),
        other => snake(other),
    }
}

/// How a zone is driven.
pub fn zone_mode(mode: &str) -> String {
    match mode {
        "HeatRoomTemperature" => "room".to_owned(),
        "HeatFlowTemperature" => "flow".to_owned(),
        "HeatCurve" => "curve".to_owned(),
        "CoolRoomTemperature" => "cool_room".to_owned(),
        "CoolFlowTemperature" => "cool_flow".to_owned(),
        other => snake(other),
    }
}

/// `LegionellaPrevention` → `legionella_prevention`.
fn snake(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 4);
    for (i, c) in text.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::fixtures;

    #[test]
    fn shapes_every_unit() {
        let out = status(&fixtures::context(), None).unwrap();
        assert_eq!(
            out,
            json!({"units": [
                {
                    "name": "Heat pump", "building": "Home", "type": "air_to_water",
                    "connected": true, "in_error": false,
                    "power": true, "standby": false, "activity": "heating", "outdoor_c": -2.0,
                    "zones": [
                        {"zone": 1, "mode": "room", "room_c": 20.5, "target_c": 21.0},
                        {"zone": 2, "mode": "curve", "room_c": 18.5, "target_c": 18.0}
                    ],
                    "schedule_enabled": true,
                    "limits": {"zone_target_c": [10.0, 30.0], "step_c": 0.5},
                    "energy_reports": "estimated"
                },
                {
                    "name": "Annexe", "building": "Home", "type": "air_to_water",
                    "connected": true, "in_error": true, "error_code": "E4",
                    "power": true, "activity": "hot_water", "outdoor_c": 3.0,
                    "zones": [{"zone": 1, "mode": "flow", "room_c": 19.0, "target_c": 20.0}],
                    "hot_water": {"tank_c": 47.5, "target_c": 52.0, "boost": true, "prohibited": false},
                    "limits": {"zone_target_c": [10.0, 30.0], "step_c": 1.0, "tank_target_c": [40.0, 60.0]},
                    "energy_reports": "measured"
                },
                {
                    "name": "Office", "building": "Shared", "type": "air_to_air",
                    "connected": false,
                    "settings": {"Power": false, "SetTemperature": 22.0}
                }
            ]})
        );
    }

    #[test]
    fn carries_no_identifier() {
        let text = status(&fixtures::context(), None).unwrap().to_string();
        for secret in [
            "11111111", "aaaaaaaa", "99999999", "77777777", "AABBCC", "jane", "Doe",
        ] {
            assert!(!text.contains(secret), "{secret}");
        }
    }

    #[test]
    fn filters_by_unit_name() {
        let out = status(&fixtures::context(), Some("annexe")).unwrap();
        assert_eq!(out["units"].as_array().unwrap().len(), 1);
        assert_eq!(out["units"][0]["name"], "Annexe");
        let err = status(&fixtures::context(), Some("Garage")).unwrap_err();
        assert!(err.contains("'Heat pump'"), "{err}");
    }

    #[test]
    fn an_account_without_units_is_an_empty_list() {
        assert_eq!(status(&json!({}), None).unwrap(), json!({"units": []}));
    }

    #[test]
    fn names_modes_and_activities() {
        assert_eq!(activity("Stop"), "idle");
        assert_eq!(activity("HotWater"), "hot_water");
        assert_eq!(activity("LegionellaPrevention"), "legionella_prevention");
        assert_eq!(activity("FreezeStat"), "freeze_stat");
        assert_eq!(zone_mode("CoolFlowTemperature"), "cool_flow");
        assert_eq!(zone_mode("SomethingNew"), "something_new");
    }

    #[test]
    fn a_unit_without_a_tank_has_no_hot_water_block() {
        // The first fixture unit reports tank settings but `hasHotWater: false`.
        let out = status(&fixtures::context(), Some("Heat pump")).unwrap();
        assert!(out["units"][0].get("hot_water").is_none());
        assert!(out["units"][0]["limits"].get("tank_target_c").is_none());
    }
}
