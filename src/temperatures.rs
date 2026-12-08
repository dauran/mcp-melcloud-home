//! The `get_temperatures` tool: water and outdoor temperatures over one local day, from
//! `GET /report/v1/internaltemperatures`.
//!
//! The report logs a reading when a value changes (at most about one a minute), so each
//! series is a step function. It is resampled here into fixed buckets, each carrying the
//! time-weighted mean of the series over the bucket.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::context::Unit;
use crate::reports::{number, parse_stamp, points, stamp};
use crate::util::{Date, get_ci, round};

const DEFAULT_STEP: u32 = 30;
const MAX_STEP: u32 = 120;
/// Above this the answer stops being readable: narrow the window or raise the step.
const MAX_ROWS: u32 = 300;

/// Report dataset → column, and the capability without which the series is a placeholder
/// (a unit without a tank still reports a flat 25 °C tank temperature).
const SERIES: [(&str, &str, Option<&str>); 11] = [
    ("flow_temperature", "flow_c", None),
    ("return_temperature", "return_c", None),
    ("flow_temperature_zone1", "zone1_flow_c", None),
    ("return_temperature_zone1", "zone1_return_c", None),
    ("flow_temperature_zone2", "zone2_flow_c", Some("hasZone2")),
    (
        "return_temperature_zone2",
        "zone2_return_c",
        Some("hasZone2"),
    ),
    ("tank_water_temperature", "tank_c", Some("hasHotWater")),
    (
        "set_tank_water_temperature",
        "tank_target_c",
        Some("hasHotWater"),
    ),
    (
        "flow_temperature_boiler",
        "boiler_flow_c",
        Some("hasBoiler"),
    ),
    (
        "return_temperature_boiler",
        "boiler_return_c",
        Some("hasBoiler"),
    ),
    ("outside_temperature", "outdoor_c", None),
];

/// What to fetch and how to cut it: one local day, from `start` to `end` (minutes of the
/// day, `end` excluded), in buckets of `step` minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub date: Date,
    pub start: u32,
    pub end: u32,
    pub step: u32,
}

impl Window {
    /// `now` is the machine's local date and minute of the day.
    pub fn resolve(
        date: Option<&str>,
        from_time: Option<&str>,
        to_time: Option<&str>,
        step: Option<u32>,
        now: (Date, u32),
    ) -> Result<Self, String> {
        let (today, minute) = now;
        let date = match date.map(str::trim).filter(|d| !d.is_empty()) {
            None | Some("today") => today,
            Some("yesterday") => today.add_days(-1),
            Some(text) => Date::parse(text)
                .ok_or_else(|| format!("date '{text}': expected YYYY-MM-DD, today or yesterday"))?,
        };
        if date > today {
            return Err(format!("date {date} is in the future (today is {today})"));
        }
        let step = step.unwrap_or(DEFAULT_STEP);
        if !(1..=MAX_STEP).contains(&step) {
            return Err(format!("step_minutes {step}: expected 1 to {MAX_STEP}"));
        }
        let start = match from_time {
            Some(text) => clock(text)?,
            None => 0,
        };
        let mut end = match to_time {
            Some(text) => clock(text)?,
            None => 1440,
        };
        if date == today {
            end = end.min(minute);
        }
        // Buckets start on round times: 09:00, 09:30…
        let start = start - start % step;
        if start >= end {
            return Err(if date == today && to_time.is_none() {
                format!("nothing yet for {date} from {}", hhmm(start))
            } else {
                "from_time must be earlier than to_time".to_owned()
            });
        }
        let rows = (end - start).div_ceil(step);
        if rows > MAX_ROWS {
            return Err(format!(
                "{rows} rows: raise step_minutes or narrow from_time / to_time (at most \
                 {MAX_ROWS} rows per call)"
            ));
        }
        Ok(Window {
            date,
            start,
            end,
            step,
        })
    }

    /// Query of the report: the whole local day up to the end of the window. The server
    /// floors `from` to the unit's local midnight anyway.
    pub fn query(&self, unit_id: &str) -> [(&'static str, String); 4] {
        let to = if self.end >= 1440 {
            stamp(self.date, 1439, 59)
        } else {
            stamp(self.date, self.end, 0)
        };
        [
            ("unitId", unit_id.to_owned()),
            ("period", "Hourly".to_owned()),
            ("from", stamp(self.date, 0, 0)),
            ("to", to),
        ]
    }

    fn base(&self) -> i64 {
        self.date.days() * 86_400
    }
}

/// `HH:MM` → minute of the day (`24:00` is the end of the day).
fn clock(text: &str) -> Result<u32, String> {
    let bad = || format!("time '{text}': expected HH:MM");
    let (h, m) = text.trim().split_once(':').ok_or_else(bad)?;
    let (h, m): (u32, u32) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
    if (h < 24 && m < 60) || (h == 24 && m == 0) {
        Ok(h * 60 + m)
    } else {
        Err(bad())
    }
}

fn hhmm(minute: u32) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

/// One series of the report, ready to be resampled.
struct Series {
    column: &'static str,
    points: Vec<(i64, f64)>,
    /// The value it holds before its first point, if known.
    seed: Option<f64>,
}

/// Shape the report for the window: one row per bucket, one column per real series.
pub fn shape(chart: &Value, unit: &Unit<'_>, w: &Window) -> Value {
    let base = w.base();
    let (from, to) = (base + i64::from(w.start) * 60, base + i64::from(w.end) * 60);

    // The last reading before the day, per measure: the value a series starts with.
    let seeds: HashMap<&str, f64> = get_ci(chart, "previousTriggers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let at = parse_stamp(get_ci(t, "trigger")?.as_str()?)?;
            let value = number(get_ci(t, "value")?)?;
            (at <= from).then_some((get_ci(t, "measure")?.as_str()?, value))
        })
        .collect();

    let series: Vec<Series> = SERIES
        .iter()
        .filter(|(_, _, needs)| {
            needs.is_none_or(|cap| unit.capability(cap).and_then(Value::as_bool) == Some(true))
        })
        .map(|(id, column, _)| Series {
            column,
            points: points(chart, id),
            seed: seeds.get(id).copied(),
        })
        .collect();

    let starts: Vec<i64> = (w.start..w.end)
        .step_by(w.step as usize)
        .map(|m| base + i64::from(m) * 60)
        .collect();
    let means: Vec<Vec<Option<f64>>> = series
        .iter()
        .map(|series| {
            starts
                .iter()
                .map(|&b0| {
                    let b1 = (b0 + i64::from(w.step) * 60).min(to);
                    mean(&series.points, series.seed, b0, b1)
                })
                .collect()
        })
        .collect();
    // Only the series that have something to show in this window.
    let kept: Vec<usize> = (0..series.len())
        .filter(|&i| means[i].iter().any(Option::is_some))
        .collect();

    let mut columns = vec![json!("time")];
    columns.extend(kept.iter().map(|&i| json!(series[i].column)));
    let rows: Vec<Value> = starts
        .iter()
        .enumerate()
        .filter(|(row, _)| kept.iter().any(|&i| means[i][*row].is_some()))
        .map(|(row, &b0)| {
            let mut cells = vec![json!(hhmm(((b0 - base) / 60) as u32))];
            cells.extend(kept.iter().map(|&i| match means[i][row] {
                Some(v) => json!(round(v, 1)),
                None => Value::Null,
            }));
            Value::Array(cells)
        })
        .collect();

    let mut out = Map::new();
    out.insert("unit".into(), unit.name().into());
    out.insert("date".into(), w.date.to_string().into());
    out.insert("step_minutes".into(), w.step.into());
    if rows.is_empty() {
        out.insert("note".into(), "no reading in this window".into());
    } else {
        out.insert("columns".into(), columns.into());
        out.insert("rows".into(), rows.into());
    }
    let activity = activity(chart, base, from, to);
    if !activity.is_empty() {
        out.insert("activity".into(), activity.into());
    }
    Value::Object(out)
}

/// Time-weighted mean over `[b0, b1)` of the step function drawn by `points` (each value
/// holds until the next point), starting from `seed` when the first point comes later.
/// `None` when the series has no value anywhere in the bucket.
fn mean(points: &[(i64, f64)], seed: Option<f64>, b0: i64, b1: i64) -> Option<f64> {
    let first_inside = points.partition_point(|p| p.0 <= b0);
    let mut current = match first_inside {
        0 => seed,
        i => Some(points[i - 1].1),
    };
    let (mut at, mut sum, mut covered) = (b0, 0.0, 0i64);
    for &(t, v) in &points[first_inside..] {
        if t >= b1 {
            break;
        }
        if let Some(value) = current {
            sum += value * (t - at) as f64;
            covered += t - at;
        }
        current = Some(v);
        at = t;
    }
    if let Some(value) = current {
        sum += value * (b1 - at) as f64;
        covered += b1 - at;
    }
    (covered > 0).then(|| sum / covered as f64)
}

/// The coloured bands of the app's chart: `[from, to, what the unit was doing]`.
fn activity(chart: &Value, base: i64, from: i64, to: i64) -> Vec<Value> {
    let mut bands: Vec<(i64, i64, String)> = get_ci(chart, "annotations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let start = parse_stamp(get_ci(a, "xMin")?.as_str()?)?.max(from);
            let end = parse_stamp(get_ci(a, "xMax")?.as_str()?)?.min(to);
            // `REPORT.COMFORT_GRAPH.OVERLAY_KEY.HOT_WATER` → `hot_water`.
            let label = get_ci(a, "overlayLabel")?.as_str()?.rsplit('.').next()?;
            (start < end && !label.is_empty()).then(|| (start, end, label.to_ascii_lowercase()))
        })
        .collect();
    bands.sort();
    bands
        .into_iter()
        .map(|(start, end, label)| {
            json!([
                hhmm(((start - base) / 60) as u32),
                hhmm(((end - base) / 60) as u32),
                label
            ])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{self, fixtures};

    fn day() -> Date {
        Date::new(2026, 12, 8).unwrap()
    }

    fn now() -> (Date, u32) {
        (day(), 17 * 60 + 12)
    }

    fn window(from: &str, to: &str, step: u32) -> Window {
        Window::resolve(Some("2026-12-08"), Some(from), Some(to), Some(step), now()).unwrap()
    }

    /// The shape of a real answer (2026-12-08), made-up values: readings on change,
    /// synthetic points on the hour and at `to`, placeholders for missing hardware.
    fn chart() -> Value {
        let series =
            |id: &str, data: Value| json!({"id": id, "label": "X", "data": data, "hidden": false});
        json!([{
            "reportPeriod": "hourly",
            "datasets": [
                series("set_tank_water_temperature", json!([
                    {"x": "2026-12-08T09:40:00", "y": 50}, {"x": "2026-12-08T10:00:00", "y": 50}, {"x": "2026-12-08T11:00:00", "y": 50}
                ])),
                series("tank_water_temperature", json!([
                    {"x": "2026-12-08T09:40:00", "y": 25}, {"x": "2026-12-08T10:00:00", "y": 25}, {"x": "2026-12-08T11:00:00", "y": 25}
                ])),
                series("flow_temperature", json!([
                    {"x": "2026-12-08T09:40:00", "y": 38},
                    {"x": "2026-12-08T09:50:00", "y": 40},
                    {"x": "2026-12-08T10:00:00", "y": 40},
                    {"x": "2026-12-08T10:10:00", "y": 42},
                    {"x": "2026-12-08T10:20:00", "y": 44},
                    {"x": "2026-12-08T11:00:00", "y": 44}
                ])),
                series("return_temperature", json!([
                    {"x": "2026-12-08T09:40:00", "y": 33.5}, {"x": "2026-12-08T10:00:00", "y": 33.5},
                    {"x": "2026-12-08T10:15:00", "y": 35.5}, {"x": "2026-12-08T11:00:00", "y": 35.5}
                ])),
                series("flow_temperature_zone2", json!([
                    {"x": "2026-12-08T09:40:00", "y": 30}, {"x": "2026-12-08T11:00:00", "y": 30}
                ])),
                series("flow_temperature_boiler", json!([])),
                series("return_temperature_boiler", json!([
                    {"x": "2026-12-08T09:40:00", "y": 25}, {"x": "2026-12-08T11:00:00", "y": 25}
                ])),
                series("outside_temperature", json!([
                    {"x": "2026-12-08T09:40:00", "y": -1}, {"x": "2026-12-08T10:00:00", "y": -1},
                    {"x": "2026-12-08T10:30:00", "y": 0}, {"x": "2026-12-08T11:00:00", "y": 0}
                ]))
            ],
            "annotations": [
                {"type": "box", "xMin": "2026-12-08T10:40:00", "xMax": "2026-12-08T11:00:00",
                 "overlayLabel": "REPORT.COMFORT_GRAPH.OVERLAY_KEY.HOT_WATER"},
                {"type": "box", "xMin": "2026-12-08T09:40:00", "xMax": "2026-12-08T10:40:00",
                 "overlayLabel": "REPORT.COMFORT_GRAPH.OVERLAY_KEY.HEATING"}
            ],
            "previousTriggers": [
                {"trigger": "2026-12-08T09:40:00", "value": 38, "measure": "flow_temperature"},
                {"trigger": "9999-12-31T23:59:59", "value": null, "measure": "flow_temperature_boiler"}
            ],
            "from": "2026-12-08T00:00:00",
            "to": "2026-12-08T11:00:00"
        }])
    }

    #[test]
    fn resamples_step_functions_into_buckets() {
        let context = fixtures::context();
        let units = context::units(&context);
        // "Heat pump": two zones, no tank, no boiler capability.
        let out = shape(
            crate::reports::chart(&chart()).unwrap(),
            &units[0],
            &window("09:00", "11:00", 30),
        );
        assert_eq!(
            out,
            json!({
                "unit": "Heat pump", "date": "2026-12-08", "step_minutes": 30,
                "columns": ["time", "flow_c", "return_c", "zone2_flow_c", "outdoor_c"],
                "rows": [
                    // Data starts at 09:40: the bucket is averaged over what exists.
                    ["09:30", 39.0, 33.5, 30.0, -1.0],
                    // 10 min at 40, 10 at 42, 10 at 44; the synthetic 10:00 point changes nothing.
                    ["10:00", 42.0, 34.5, 30.0, -1.0],
                    ["10:30", 44.0, 35.5, 30.0, 0.0]
                ],
                "activity": [["09:40", "10:40", "heating"], ["10:40", "11:00", "hot_water"]]
            })
        );
    }

    #[test]
    fn placeholders_follow_the_capabilities() {
        let context = fixtures::context();
        let units = context::units(&context);
        // "Annexe" has a tank and no second zone.
        let out = shape(
            crate::reports::chart(&chart()).unwrap(),
            &units[1],
            &window("10:00", "11:00", 60),
        );
        assert_eq!(
            out["columns"],
            json!([
                "time",
                "flow_c",
                "return_c",
                "tank_c",
                "tank_target_c",
                "outdoor_c"
            ])
        );
        assert_eq!(
            out["rows"],
            json!([["10:00", 43.0, 35.0, 25.0, 50.0, -0.5]])
        );
    }

    #[test]
    fn a_series_starts_from_the_reading_before_the_day() {
        let chart = json!({
            "Datasets": [{"Id": "flow_temperature", "Data": [{"X": "2026-12-08T00:20:00", "Y": 30}]}],
            "PreviousTriggers": [{"Trigger": "2026-12-07T23:50:00", "Value": 36, "Measure": "flow_temperature"}]
        });
        let context = fixtures::context();
        let units = context::units(&context);
        let out = shape(&chart, &units[0], &window("00:00", "01:00", 30));
        assert_eq!(out["columns"], json!(["time", "flow_c"]));
        // 20 min at 36 (carried over), 10 min at 30; then 30 flat.
        assert_eq!(out["rows"], json!([["00:00", 34.0], ["00:30", 30.0]]));
    }

    #[test]
    fn an_empty_window_says_so() {
        let context = fixtures::context();
        let units = context::units(&context);
        let out = shape(
            &json!({"datasets": []}),
            &units[0],
            &window("00:00", "06:00", 60),
        );
        assert_eq!(
            out,
            json!({"unit": "Heat pump", "date": "2026-12-08", "step_minutes": 60, "note": "no reading in this window"})
        );
        // Readings only later in the day: nothing before them.
        let out = shape(
            crate::reports::chart(&chart()).unwrap(),
            &units[0],
            &window("00:00", "09:00", 60),
        );
        assert_eq!(out["note"], "no reading in this window");
    }

    #[test]
    fn means_weigh_each_value_by_how_long_it_held() {
        let pts = [(100, 10.0), (160, 20.0), (400, 30.0)];
        assert_eq!(mean(&pts, None, 100, 220), Some(15.0));
        assert_eq!(mean(&pts, None, 0, 100), None);
        assert_eq!(mean(&pts, Some(5.0), 0, 100), Some(5.0));
        assert_eq!(mean(&pts, None, 40, 160), Some(10.0));
        assert_eq!(mean(&pts, None, 500, 600), Some(30.0));
        assert_eq!(mean(&[], None, 0, 60), None);
        assert_eq!(mean(&[], Some(7.0), 0, 60), Some(7.0));
    }

    #[test]
    fn resolves_the_window() {
        let w = Window::resolve(None, None, None, None, now()).unwrap();
        // Today stops at the current minute.
        assert_eq!(
            (w.date, w.start, w.end, w.step),
            (day(), 0, 17 * 60 + 12, 30)
        );
        let w = Window::resolve(Some("yesterday"), None, None, Some(15), now()).unwrap();
        assert_eq!(
            (w.date.to_string().as_str(), w.start, w.end),
            ("2026-12-07", 0, 1440)
        );
        // Bucket starts are round times.
        let w =
            Window::resolve(Some("today"), Some("09:47"), Some("12:00"), Some(30), now()).unwrap();
        assert_eq!((w.start, w.end), (9 * 60 + 30, 12 * 60));
        let w = Window::resolve(
            Some("2026-12-08"),
            Some("16:00"),
            Some("24:00"),
            Some(5),
            now(),
        )
        .unwrap();
        assert_eq!(w.end, 17 * 60 + 12);

        let err = |d, f, t, s| Window::resolve(d, f, t, s, now()).unwrap_err();
        assert!(err(Some("2026-12-09"), None, None, None).contains("future"));
        assert!(err(Some("08/12/2026"), None, None, None).contains("YYYY-MM-DD"));
        assert!(err(None, Some("9h"), None, None).contains("HH:MM"));
        assert!(err(None, Some("24:30"), None, None).contains("HH:MM"));
        assert!(err(None, None, None, Some(0)).contains("step_minutes"));
        assert!(err(None, None, None, Some(240)).contains("step_minutes"));
        assert!(err(None, Some("12:00"), Some("10:00"), None).contains("earlier"));
        assert!(err(None, Some("18:00"), None, None).contains("nothing yet"));
        assert!(err(Some("yesterday"), None, None, Some(1)).contains("at most 300 rows"));
    }

    #[test]
    fn builds_the_query_in_local_time() {
        let q = window("09:00", "11:00", 30).query("unit-id");
        assert_eq!(
            q,
            [
                ("unitId", "unit-id".to_owned()),
                ("period", "Hourly".to_owned()),
                ("from", "2026-12-08T00:00:00.0000000".to_owned()),
                ("to", "2026-12-08T11:00:00.0000000".to_owned()),
            ]
        );
        let w = Window::resolve(Some("yesterday"), None, None, None, now()).unwrap();
        assert_eq!(w.query("u")[3].1, "2026-12-07T23:59:59.0000000");
    }
}
