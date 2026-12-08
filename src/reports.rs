//! Reading the answers of the `/report/v1/…` endpoints: a one-element list holding a chart
//! definition whose `datasets` carry `{x, y}` points, `x` being a timestamp in the unit's
//! local time, without a zone. See `docs/melcloud-home-api.md`.

use serde_json::Value;

use crate::util::{Date, get_ci};

/// A request bound in the unit's local time, as the apps send it:
/// `2026-12-08T09:30:00.0000000` (no zone marker).
pub fn stamp(date: Date, minute_of_day: u32, second: u32) -> String {
    format!(
        "{date}T{:02}:{:02}:{second:02}.0000000",
        minute_of_day / 60,
        minute_of_day % 60
    )
}

/// `2026-12-08T09:30:12` → seconds on a zone-less timeline (days since 1970 × 86400 +
/// seconds of the day). Enough to order and subtract local timestamps.
pub fn parse_stamp(text: &str) -> Option<i64> {
    let text = text.trim();
    let date = Date::parse(text.get(..10)?)?;
    let time = text.get(11..19)?;
    if !matches!(text.as_bytes()[10], b'T' | b' ') {
        return None;
    }
    let mut parts = time.split(':').map(|p| p.parse::<i64>().ok());
    let (h, m, s) = (parts.next()??, parts.next()??, parts.next()??);
    ((0..24).contains(&h) && (0..60).contains(&m) && (0..61).contains(&s))
        .then(|| date.days() * 86_400 + h * 3600 + m * 60 + s)
}

/// The chart inside a report answer (the list wrapper is optional).
pub fn chart(payload: &Value) -> Option<&Value> {
    match payload {
        Value::Array(items) => items.first().filter(|v| v.is_object()),
        Value::Object(_) => Some(payload),
        _ => None,
    }
}

/// The points of the dataset `id`, in time order. Points that cannot be read are skipped.
pub fn points(chart: &Value, id: &str) -> Vec<(i64, f64)> {
    let mut out: Vec<(i64, f64)> = get_ci(chart, "datasets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|d| get_ci(d, "id").and_then(Value::as_str) == Some(id))
        .filter_map(|d| get_ci(d, "data")?.as_array())
        .flatten()
        .filter_map(|p| {
            let x = parse_stamp(get_ci(p, "x")?.as_str()?)?;
            Some((x, number(get_ci(p, "y")?)?))
        })
        .collect();
    out.sort_by_key(|p| p.0);
    out
}

/// A JSON number, or a numeric string.
pub fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|n| n.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn formats_and_parses_local_timestamps() {
        let day = Date::new(2026, 12, 8).unwrap();
        assert_eq!(stamp(day, 0, 0), "2026-12-08T00:00:00.0000000");
        assert_eq!(stamp(day, 17 * 60 + 5, 0), "2026-12-08T17:05:00.0000000");
        assert_eq!(stamp(day, 1439, 59), "2026-12-08T23:59:59.0000000");

        let base = day.days() * 86_400;
        assert_eq!(parse_stamp("2026-12-08T00:00:00"), Some(base));
        assert_eq!(
            parse_stamp("2026-12-08T06:12:40"),
            Some(base + 6 * 3600 + 12 * 60 + 40)
        );
        assert_eq!(
            parse_stamp("2026-12-08 06:12:40.123456"),
            Some(base + 22_360)
        );
        assert_eq!(parse_stamp(&stamp(day, 600, 0)), Some(base + 36_000));
        for bad in [
            "",
            "2026-12-08",
            "2026-12-08X06:12:40",
            "2026-12-08T25:00:00",
            "9999-99-99T00:00:00",
        ] {
            assert_eq!(parse_stamp(bad), None, "{bad}");
        }
        // The "never" marker of `previousTriggers` is a valid, far-away date.
        assert!(parse_stamp("9999-12-31T23:59:59").unwrap() > base);
    }

    #[test]
    fn reads_points_whatever_the_key_case_or_the_order() {
        let payload = json!([{
            "Datasets": [
                {"Id": "flow_temperature", "Data": [
                    {"X": "2026-12-08T10:00:51", "Y": 41.5},
                    {"X": "2026-12-08T09:58:51", "Y": "41"},
                    {"X": "garbage", "Y": 1},
                    {"X": "2026-12-08T10:02:00", "Y": null}
                ]},
                {"id": "return_temperature", "data": []}
            ]
        }]);
        let chart = chart(&payload).unwrap();
        let base = Date::new(2026, 12, 8).unwrap().days() * 86_400;
        assert_eq!(
            points(chart, "flow_temperature"),
            [(base + 35_931, 41.0), (base + 36_051, 41.5)]
        );
        assert!(points(chart, "return_temperature").is_empty());
        assert!(points(chart, "missing").is_empty());
        assert!(super::chart(&json!([])).is_none());
        assert!(super::chart(&json!("x")).is_none());
        assert!(super::chart(&json!({"datasets": []})).is_some());
    }
}
