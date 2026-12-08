//! Reading the `GET /context` payload: the account, its buildings and their units, with
//! each unit's current state and capabilities.
//!
//! Shapes as documented in `docs/melcloud-home-api.md`.

use serde_json::{Map, Value, json};

/// A compact, id-free overview of the account: what `--check` prints.
pub fn overview(context: &Value) -> Value {
    // Buildings shared by another account come in a separate list.
    let buildings: Vec<Value> = ["buildings", "guestBuildings"]
        .iter()
        .filter_map(|key| context.get(key)?.as_array())
        .flatten()
        .map(|b| {
            let mut out = Map::new();
            out.insert("name".into(), b.get("name").cloned().unwrap_or(Value::Null));
            if let Some(tz) = b.get("timezone").filter(|v| !v.is_null()) {
                out.insert("timezone".into(), tz.clone());
            }
            for (key, label) in [
                ("airToWaterUnits", "air_to_water"),
                ("airToAirUnits", "air_to_air"),
            ] {
                let units: Vec<Value> = b
                    .get(key)
                    .and_then(Value::as_array)
                    .map(|units| units.iter().map(unit).collect())
                    .unwrap_or_default();
                if !units.is_empty() {
                    out.insert(label.into(), Value::Array(units));
                }
            }
            Value::Object(out)
        })
        .collect();
    json!({ "buildings": buildings })
}

fn unit(u: &Value) -> Value {
    let mut out = Map::new();
    for (key, label) in [
        ("givenDisplayName", "name"),
        ("isConnected", "connected"),
        ("isInError", "in_error"),
        ("timeZone", "timezone"),
        ("ftcModel", "ftc_model"),
        ("scheduleEnabled", "schedule_enabled"),
    ] {
        if let Some(v) = u.get(key).filter(|v| !v.is_null()) {
            out.insert(label.into(), v.clone());
        }
    }
    if let Some(list) = u.get("settings").and_then(Value::as_array) {
        out.insert("settings".into(), settings(list));
    }
    if let Some(caps) = u.get("capabilities").filter(|v| v.is_object()) {
        out.insert("capabilities".into(), caps.clone());
    }
    Value::Object(out)
}

/// `[{"name":"Power","value":"True"},…]` → `{"Power":true,…}`.
pub fn settings(list: &[Value]) -> Value {
    let mut out = Map::new();
    for item in list {
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            out.insert(
                name.to_owned(),
                typed(item.get("value").unwrap_or(&Value::Null)),
            );
        }
    }
    Value::Object(out)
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
                json!(n)
            }
            _ => Value::String(t.to_owned()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            {"name": "HasZone2", "value": "None"},
            {"name": "Odd", "value": "1e3"},
            {"name": "Already", "value": 7},
            {"value": "nameless"}
        ]);
        assert_eq!(
            settings(list.as_array().unwrap()),
            json!({
                "Power": true,
                "InStandbyMode": false,
                "OperationModeZone1": "HeatCurve",
                "RoomTemperatureZone1": 20.5,
                "SetTankWaterTemperature": 50.0,
                "OutdoorTemperature": -3.0,
                "ErrorCode": null,
                "HasZone2": "None",
                "Odd": "1e3",
                "Already": 7
            })
        );
    }

    #[test]
    fn the_overview_drops_identifiers() {
        let context = json!({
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
                    "ftcModel": 3,
                    "rssi": -30,
                    "isConnected": true,
                    "isInError": false,
                    "settings": [{"name": "Power", "value": "True"}],
                    "capabilities": {"hasHotWater": true, "hasZone2": false}
                }],
                "airToAirUnits": []
            }],
            "guestBuildings": [{"id": "x", "name": "Shared", "airToAirUnits": [
                {"id": "y", "givenDisplayName": "Office", "isConnected": false}
            ]}]
        });
        let out = overview(&context);
        assert_eq!(
            out,
            json!({"buildings": [
                {"name": "Home", "timezone": "Europe/Paris", "air_to_water": [{
                    "name": "Heat pump", "connected": true, "in_error": false,
                    "timezone": "Europe/Paris", "ftc_model": 3,
                    "settings": {"Power": true},
                    "capabilities": {"hasHotWater": true, "hasZone2": false}
                }]},
                {"name": "Shared", "air_to_air": [{"name": "Office", "connected": false}]}
            ]})
        );
        let text = out.to_string();
        for secret in ["11111111", "aaaaaaaa", "99999999", "AABBCC", "jane", "Doe"] {
            assert!(!text.contains(secret), "{secret}");
        }
    }

    #[test]
    fn an_empty_account_is_an_empty_list() {
        assert_eq!(overview(&json!({})), json!({"buildings": []}));
    }
}
