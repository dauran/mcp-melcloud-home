//! Reading the `GET /context` payload: the account, its buildings and their units, with
//! each unit's current state and capabilities.
//!
//! Shapes as documented in `docs/melcloud-home-api.md`.

use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    AirToWater,
    AirToAir,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::AirToWater => "air_to_water",
            Kind::AirToAir => "air_to_air",
        }
    }
}

/// One unit of the account, as `/context` describes it.
#[derive(Debug, Clone, Copy)]
pub struct Unit<'a> {
    pub building: &'a str,
    pub kind: Kind,
    pub raw: &'a Value,
}

impl<'a> Unit<'a> {
    /// The name the user gave it in the app.
    pub fn name(&self) -> &'a str {
        self.raw
            .get("givenDisplayName")
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// What every other endpoint takes as `unitId`. Never shown to the model.
    pub fn id(&self) -> Option<&'a str> {
        self.raw.get("id").and_then(Value::as_str)
    }

    /// `settings` as a map of typed values.
    pub fn settings(&self) -> Map<String, Value> {
        self.raw
            .get("settings")
            .and_then(Value::as_array)
            .map(|list| settings(list))
            .unwrap_or_default()
    }

    pub fn capability(&self, name: &str) -> Option<&'a Value> {
        self.raw.get("capabilities")?.get(name)
    }
}

/// Every unit of the account, the user's own buildings first, then the shared ones.
pub fn units(context: &Value) -> Vec<Unit<'_>> {
    let mut out = Vec::new();
    for list in ["buildings", "guestBuildings"] {
        for building in context
            .get(list)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = building.get("name").and_then(Value::as_str).unwrap_or("");
            for (key, kind) in [
                ("airToWaterUnits", Kind::AirToWater),
                ("airToAirUnits", Kind::AirToAir),
            ] {
                for raw in building
                    .get(key)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    out.push(Unit {
                        building: name,
                        kind,
                        raw,
                    });
                }
            }
        }
    }
    out
}

/// The units a `unit` argument designates: all of them without one, otherwise those with
/// that name (case-insensitive). An unknown name is an error that lists the real ones.
pub fn select<'a, 'u>(
    units: &'u [Unit<'a>],
    name: Option<&str>,
) -> Result<Vec<&'u Unit<'a>>, String> {
    let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok(units.iter().collect());
    };
    let found: Vec<&Unit> = units
        .iter()
        .filter(|u| u.name().to_lowercase() == name.to_lowercase())
        .collect();
    if found.is_empty() {
        return Err(format!("no unit named '{name}' ({})", names(units)));
    }
    Ok(found)
}

/// Exactly one unit: the named one, or the only one of the account.
pub fn pick<'a, 'u>(units: &'u [Unit<'a>], name: Option<&str>) -> Result<&'u Unit<'a>, String> {
    let found = select(units, name)?;
    match found.as_slice() {
        [unit] => Ok(unit),
        [] => Err("this account has no unit".to_owned()),
        _ => Err(format!("several units match: name one ({})", names(units))),
    }
}

/// Exactly one air-to-water unit, for the tools that only exist for those: the named one,
/// or the only one of the account.
pub fn pick_air_to_water<'a, 'u>(
    units: &'u [Unit<'a>],
    name: Option<&str>,
) -> Result<&'u Unit<'a>, String> {
    let wanted = name.map(str::trim).filter(|n| !n.is_empty());
    if wanted.is_some() {
        let unit = pick(units, wanted)?;
        return if unit.kind == Kind::AirToWater {
            Ok(unit)
        } else {
            Err(format!(
                "'{}' is an air-to-air unit: this tool only covers air-to-water heat pumps",
                unit.name()
            ))
        };
    }
    let heat_pumps: Vec<&Unit> = units
        .iter()
        .filter(|u| u.kind == Kind::AirToWater)
        .collect();
    match heat_pumps.as_slice() {
        [unit] => Ok(unit),
        [] => Err("this account has no air-to-water unit".to_owned()),
        several => {
            let list: Vec<String> = several.iter().map(|u| format!("'{}'", u.name())).collect();
            Err(format!(
                "several air-to-water units: name one ({})",
                list.join(", ")
            ))
        }
    }
}

fn names(units: &[Unit<'_>]) -> String {
    if units.is_empty() {
        return "this account has no unit".to_owned();
    }
    let list: Vec<String> = units.iter().map(|u| format!("'{}'", u.name())).collect();
    format!("units: {}", list.join(", "))
}

/// `[{"name":"Power","value":"True"},…]` → `{"Power":true,…}`.
pub fn settings(list: &[Value]) -> Map<String, Value> {
    let mut out = Map::new();
    for item in list {
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            out.insert(
                name.to_owned(),
                typed(item.get("value").unwrap_or(&Value::Null)),
            );
        }
    }
    out
}

/// The API sends every setting as a string: `"True"`, `"21.5"`, `""`, `"HeatCurve"`.
fn typed(value: &Value) -> Value {
    let Some(text) = value.as_str() else {
        return value.clone();
    };
    match text.trim() {
        "" => Value::Null,
        t if t.eq_ignore_ascii_case("true") => Value::Bool(true),
        t if t.eq_ignore_ascii_case("false") => Value::Bool(false),
        t => match t.parse::<f64>() {
            // Only plain decimal numbers: "1e3", "inf" or "NaN" stay text.
            Ok(n)
                if n.is_finite()
                    && t.chars()
                        .all(|c| c.is_ascii_digit() || c == '.' || c == '-') =>
            {
                Value::from(n)
            }
            _ => Value::String(t.to_owned()),
        },
    }
}

/// Replace every `{unit}` / `{unit:Name}` of `text` with the unit's id.
pub fn fill_unit(text: &str, units: &[Unit<'_>]) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{unit") {
        let end = start
            + rest[start..]
                .find('}')
                .ok_or_else(|| format!("'{text}': unclosed {{unit…}}"))?;
        let name = match &rest[start + "{unit".len()..end] {
            "" => None,
            named => Some(
                named
                    .strip_prefix(':')
                    .ok_or_else(|| format!("'{text}': expected {{unit}} or {{unit:Name}}"))?,
            ),
        };
        let unit = pick(units, name)?;
        out.push_str(&rest[..start]);
        out.push_str(unit.id().ok_or("this unit has no id in /context")?);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
pub mod fixtures {
    use serde_json::{Value, json};

    /// A `/context` with the shape a real account returns (2026-12-08), made-up values:
    /// an air-to-water unit with two zones and no hot-water tank, a second one with a
    /// tank, and a shared air-to-air unit.
    pub fn context() -> Value {
        json!({
            "id": "11111111-2222-3333-4444-555555555555",
            "firstname": "Jane", "lastname": "Doe", "email": "jane.doe@example.com",
            "buildings": [{
                "id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                "name": "Home",
                "timezone": "Europe/Paris",
                "airToWaterUnits": [{
                    "id": "99999999-8888-7777-6666-555555555555",
                    "givenDisplayName": "Heat pump",
                    "macAddress": "AABBCCDDEEFF",
                    "timeZone": "Europe/Paris",
                    "ftcModel": "ftC7",
                    "rssi": -30,
                    "isConnected": true,
                    "isInError": false,
                    "scheduleEnabled": true,
                    "settings": [
                        {"name": "Power", "value": "True"},
                        {"name": "InStandbyMode", "value": "False"},
                        {"name": "OperationMode", "value": "Heating"},
                        {"name": "HasZone2", "value": "Full"},
                        {"name": "OperationModeZone1", "value": "HeatRoomTemperature"},
                        {"name": "RoomTemperatureZone1", "value": "20.5"},
                        {"name": "SetTemperatureZone1", "value": "21"},
                        {"name": "ProhibitHotWater", "value": "False"},
                        {"name": "TankWaterTemperature", "value": "25"},
                        {"name": "SetTankWaterTemperature", "value": "50"},
                        {"name": "HasCoolingMode", "value": "False"},
                        {"name": "ForcedHotWaterMode", "value": "False"},
                        {"name": "IsInError", "value": "False"},
                        {"name": "ErrorCode", "value": ""},
                        {"name": "OutdoorTemperature", "value": "-2"},
                        {"name": "OperationModeZone2", "value": "HeatCurve"},
                        {"name": "RoomTemperatureZone2", "value": "18.5"},
                        {"name": "SetTemperatureZone2", "value": "18"}
                    ],
                    "capabilities": {
                        "hasHotWater": false,
                        "minSetTankTemperature": 40, "maxSetTankTemperature": 60,
                        "minSetTemperature": 10, "maxSetTemperature": 30,
                        "temperatureIncrement": 0.5,
                        "hasHalfDegrees": true,
                        "hasZone2": true,
                        "hasThermostatZone1": true, "hasThermostatZone2": true,
                        "hasMeasuredEnergyConsumption": false,
                        "hasMeasuredEnergyProduction": false,
                        "hasEstimatedEnergyConsumption": true,
                        "hasEstimatedEnergyProduction": true,
                        "ftcModel": 5
                    }
                }, {
                    "id": "77777777-8888-7777-6666-555555555555",
                    "givenDisplayName": "Annexe",
                    "isConnected": true,
                    "isInError": true,
                    "settings": [
                        {"name": "Power", "value": "True"},
                        {"name": "OperationMode", "value": "HotWater"},
                        {"name": "OperationModeZone1", "value": "HeatFlowTemperature"},
                        {"name": "RoomTemperatureZone1", "value": "19"},
                        {"name": "SetTemperatureZone1", "value": "20"},
                        {"name": "ProhibitHotWater", "value": "False"},
                        {"name": "TankWaterTemperature", "value": "47.5"},
                        {"name": "SetTankWaterTemperature", "value": "52"},
                        {"name": "ForcedHotWaterMode", "value": "True"},
                        {"name": "IsInError", "value": "True"},
                        {"name": "ErrorCode", "value": "E4"},
                        {"name": "OutdoorTemperature", "value": "3"}
                    ],
                    "capabilities": {
                        "hasHotWater": true,
                        "minSetTankTemperature": 40, "maxSetTankTemperature": 60,
                        "minSetTemperature": 10, "maxSetTemperature": 30,
                        "hasHalfDegrees": false,
                        "hasZone2": false,
                        "hasMeasuredEnergyConsumption": true,
                        "hasMeasuredEnergyProduction": true
                    }
                }],
                "airToAirUnits": []
            }],
            "guestBuildings": [{"id": "x", "name": "Shared", "airToAirUnits": [{
                "id": "y", "givenDisplayName": "Office", "isConnected": false,
                "settings": [{"name": "Power", "value": "False"}, {"name": "SetTemperature", "value": "22"}]
            }]}]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_become_typed_values() {
        let list = json!([
            {"name": "Power", "value": "True"},
            {"name": "InStandbyMode", "value": "False"},
            {"name": "OperationModeZone1", "value": "HeatCurve"},
            {"name": "RoomTemperatureZone1", "value": "20.5"},
            {"name": "SetTankWaterTemperature", "value": "50"},
            {"name": "OutdoorTemperature", "value": "-3"},
            {"name": "ErrorCode", "value": ""},
            {"name": "HasZone2", "value": "Full"},
            {"name": "Odd", "value": "1e3"},
            {"name": "Already", "value": 7},
            {"value": "nameless"}
        ]);
        assert_eq!(
            Value::Object(settings(list.as_array().unwrap())),
            json!({
                "Power": true,
                "InStandbyMode": false,
                "OperationModeZone1": "HeatCurve",
                "RoomTemperatureZone1": 20.5,
                "SetTankWaterTemperature": 50.0,
                "OutdoorTemperature": -3.0,
                "ErrorCode": null,
                "HasZone2": "Full",
                "Odd": "1e3",
                "Already": 7
            })
        );
    }

    #[test]
    fn lists_the_units_of_every_building() {
        let context = fixtures::context();
        let units = units(&context);
        let seen: Vec<(&str, &str, Kind)> = units
            .iter()
            .map(|u| (u.building, u.name(), u.kind))
            .collect();
        assert_eq!(
            seen,
            [
                ("Home", "Heat pump", Kind::AirToWater),
                ("Home", "Annexe", Kind::AirToWater),
                ("Shared", "Office", Kind::AirToAir),
            ]
        );
        assert_eq!(units[0].id(), Some("99999999-8888-7777-6666-555555555555"));
        assert_eq!(units[0].settings()["Power"], true);
        assert_eq!(units[0].capability("hasZone2"), Some(&json!(true)));
        assert_eq!(units[2].capability("hasZone2"), None);
        assert!(super::units(&json!({})).is_empty());
    }

    #[test]
    fn selects_units_by_name() {
        let context = fixtures::context();
        let units = units(&context);
        assert_eq!(select(&units, None).unwrap().len(), 3);
        assert_eq!(select(&units, Some("  ")).unwrap().len(), 3);
        assert_eq!(
            select(&units, Some("heat PUMP")).unwrap()[0].name(),
            "Heat pump"
        );
        let err = select(&units, Some("Garage")).unwrap_err();
        assert!(
            err.contains("'Garage'") && err.contains("'Annexe'"),
            "{err}"
        );

        assert_eq!(pick(&units, Some("annexe")).unwrap().name(), "Annexe");
        let err = pick(&units, None).unwrap_err();
        assert!(err.contains("several") && err.contains("'Office'"), "{err}");
        // No id in the messages.
        assert!(!err.contains("9999"));

        let one = &units[..1];
        assert_eq!(pick(one, None).unwrap().name(), "Heat pump");

        // Air-to-water only: the shared air-to-air unit does not count.
        let err = pick_air_to_water(&units, None).unwrap_err();
        assert!(err.contains("'Annexe'") && !err.contains("Office"), "{err}");
        assert_eq!(
            pick_air_to_water(&units, Some("ANNEXE")).unwrap().name(),
            "Annexe"
        );
        assert!(
            pick_air_to_water(&units, Some("Office"))
                .unwrap_err()
                .contains("air-to-air")
        );
        assert!(
            pick_air_to_water(&units, Some("Garage"))
                .unwrap_err()
                .contains("'Garage'")
        );
        let mixed = [units[0], units[2]];
        assert_eq!(pick_air_to_water(&mixed, None).unwrap().name(), "Heat pump");
        assert!(
            pick_air_to_water(&units[2..], None)
                .unwrap_err()
                .contains("no air-to-water")
        );
        assert!(pick(&[], None).unwrap_err().contains("no unit"));
    }

    #[test]
    fn fills_unit_placeholders() {
        let context = fixtures::context();
        let units = super::units(&context);
        let annexe = "77777777-8888-7777-6666-555555555555";
        assert_eq!(
            fill_unit("/monitor/atwunit/{unit:Annexe}/errorlog", &units).unwrap(),
            format!("/monitor/atwunit/{annexe}/errorlog")
        );
        assert_eq!(
            fill_unit("unitId={unit:annexe}", &units).unwrap(),
            format!("unitId={annexe}")
        );
        assert_eq!(fill_unit("period=Daily", &units).unwrap(), "period=Daily");
        // Several units: `{unit}` alone is ambiguous.
        assert!(
            fill_unit("unitId={unit}", &units)
                .unwrap_err()
                .contains("several")
        );
        assert_eq!(
            fill_unit("unitId={unit}", &units[..1]).unwrap(),
            "unitId=99999999-8888-7777-6666-555555555555"
        );
        assert!(
            fill_unit("{unit:Garage}", &units)
                .unwrap_err()
                .contains("'Garage'")
        );
        assert!(fill_unit("{unitX}", &units).is_err());
        assert!(fill_unit("{unit", &units).is_err());
    }
}
