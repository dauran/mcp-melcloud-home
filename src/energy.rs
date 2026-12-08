//! The `get_energy` tool: electricity consumed and heat produced by an air-to-water unit,
//! from `GET /report/v1/combined-energy`.
//!
//! The report is asked one local day at a time: over a longer window the server adds a
//! fake point at each midnight. Points outside the requested day are dropped for the same
//! reason.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::context::Unit;
use crate::reports::{number, points, stamp};
use crate::util::{Date, get_ci, round};

/// One request per day, half a second apart: keep a call within a few seconds.
const MAX_DAYS_HOURLY: i64 = 7;
const MAX_DAYS_DAILY: i64 = 31;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Granularity {
    Hour,
    Day,
}

/// The local days to fetch, `from` to `to` included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub from: Date,
    pub to: Date,
    pub granularity: Granularity,
}

impl Range {
    pub fn resolve(
        from: Option<&str>,
        to: Option<&str>,
        granularity: Option<Granularity>,
        today: Date,
    ) -> Result<Self, String> {
        let parse = |text: Option<&str>| -> Result<Option<Date>, String> {
            match text.map(str::trim).filter(|t| !t.is_empty()) {
                None => Ok(None),
                Some("today") => Ok(Some(today)),
                Some("yesterday") => Ok(Some(today.add_days(-1))),
                Some(t) => Date::parse(t)
                    .map(Some)
                    .ok_or_else(|| format!("date '{t}': expected YYYY-MM-DD, today or yesterday")),
            }
        };
        let (from, to) = match (parse(from)?, parse(to)?) {
            (Some(from), Some(to)) => (from, to),
            (Some(day), None) | (None, Some(day)) => (day, day),
            (None, None) => (today, today),
        };
        if from > to {
            return Err("from must not be later than to".to_owned());
        }
        if to > today {
            return Err(format!("{to} is in the future (today is {today})"));
        }
        let granularity = granularity.unwrap_or(if from == to {
            Granularity::Hour
        } else {
            Granularity::Day
        });
        let (days, max) = (
            to.days() - from.days() + 1,
            match granularity {
                Granularity::Hour => MAX_DAYS_HOURLY,
                Granularity::Day => MAX_DAYS_DAILY,
            },
        );
        if days > max {
            return Err(format!(
                "{days} days: at most {MAX_DAYS_HOURLY} per call by hour, {MAX_DAYS_DAILY} by day"
            ));
        }
        Ok(Range {
            from,
            to,
            granularity,
        })
    }

    pub fn days(&self) -> impl Iterator<Item = Date> {
        (self.from.days()..=self.to.days()).map(Date::from_days)
    }
}

/// Query of the report for one local day, bounds in the unit's local time.
pub fn query(unit_id: &str, date: Date) -> [(&'static str, String); 4] {
    [
        ("unitId", unit_id.to_owned()),
        ("period", "Daily".to_owned()),
        ("from", stamp(date, 0, 0)),
        ("to", stamp(date, 1439, 59)),
    ]
}

/// One local day of the report.
#[derive(Debug, PartialEq)]
pub struct Day {
    pub date: Date,
    /// `(hour, consumed kWh, produced kWh)` for the hours the report lists.
    pub hours: Vec<(u32, Option<f64>, Option<f64>)>,
    pub consumed: Option<f64>,
    pub produced: Option<f64>,
    pub outdoor_avg: Option<f64>,
}

impl Day {
    fn has_data(&self) -> bool {
        self.consumed.is_some() || self.produced.is_some()
    }
}

/// Read the chart of one day. A day without any figure (before the unit joined MELCloud
/// Home, or a unit that stayed off) has empty series and zero totals: it comes out empty.
pub fn day(chart: &Value, date: Date) -> Day {
    let start = date.days() * 86_400;
    let in_day = |id: &str| -> Vec<(u32, f64)> {
        points(chart, id)
            .into_iter()
            .filter(|(t, _)| (start..start + 86_400).contains(t))
            .map(|(t, v)| (((t - start) / 3600) as u32, v))
            .collect()
    };
    let consumed = in_day("interval_energy_consumed");
    let produced = in_day("interval_energy_produced");

    let mut hours: Vec<(u32, Option<f64>, Option<f64>)> = Vec::new();
    for hour in 0..24 {
        // Several points in one hour would be a change of the API: add them up.
        let of = |series: &[(u32, f64)]| -> Option<f64> {
            let values: Vec<f64> = series.iter().filter(|p| p.0 == hour).map(|p| p.1).collect();
            (!values.is_empty()).then(|| values.iter().sum())
        };
        let (c, p) = (of(&consumed), of(&produced));
        if c.is_some() || p.is_some() {
            hours.push((hour, c, p));
        }
    }

    // The day's totals: the sum of its points, or the report's own total when it gives a
    // figure without points.
    let total = |series: &[(u32, f64)], key: &str| -> Option<f64> {
        if series.is_empty() {
            get_ci(chart, key).and_then(number).filter(|t| *t > 0.0)
        } else {
            Some(series.iter().map(|p| p.1).sum())
        }
    };
    let consumed = total(&consumed, "totalConsumedEnergyForPeriod");
    let produced = total(&produced, "totalProducedEnergyForPeriod");
    let outdoor_avg = get_ci(chart, "averageOutdoorTemperature")
        .and_then(number)
        .filter(|_| consumed.is_some() || produced.is_some());
    Day {
        date,
        hours,
        consumed,
        produced,
        outdoor_avg,
    }
}

fn kwh(value: Option<f64>) -> Value {
    value.map_or(Value::Null, |v| json!(round(v, 2)))
}

/// Heat produced per unit of electricity consumed.
fn cop(consumed: Option<f64>, produced: Option<f64>) -> Value {
    match (consumed, produced) {
        (Some(c), Some(p)) if c > 0.0 => json!(round(p / c, 2)),
        _ => Value::Null,
    }
}

/// `figures` says whether the unit measures or estimates its energy.
pub fn shape(unit: &Unit<'_>, figures: &str, range: &Range, days: &[Day]) -> Value {
    let mut out = Map::new();
    out.insert("unit".into(), unit.name().into());
    out.insert("figures".into(), figures.into());

    let with_data: Vec<&Day> = days.iter().filter(|d| d.has_data()).collect();
    let rows: Vec<Value> = match range.granularity {
        Granularity::Hour => {
            out.insert("granularity".into(), "hour".into());
            out.insert(
                "columns".into(),
                json!(["start", "consumed_kwh", "produced_kwh"]),
            );
            with_data
                .iter()
                .flat_map(|d| {
                    d.hours.iter().map(|(hour, c, p)| {
                        json!([format!("{} {hour:02}:00", d.date), kwh(*c), kwh(*p)])
                    })
                })
                .collect()
        }
        Granularity::Day => {
            out.insert("granularity".into(), "day".into());
            out.insert(
                "columns".into(),
                json!([
                    "date",
                    "consumed_kwh",
                    "produced_kwh",
                    "cop",
                    "outdoor_avg_c"
                ]),
            );
            with_data
                .iter()
                .map(|d| {
                    json!([
                        d.date.to_string(),
                        kwh(d.consumed),
                        kwh(d.produced),
                        cop(d.consumed, d.produced),
                        d.outdoor_avg.map_or(Value::Null, |t| json!(round(t, 1)))
                    ])
                })
                .collect()
        }
    };
    out.insert("rows".into(), rows.into());

    let sum = |pick: fn(&Day) -> Option<f64>| -> Option<f64> {
        let values: Vec<f64> = with_data.iter().filter_map(|d| pick(d)).collect();
        (!values.is_empty()).then(|| values.iter().sum())
    };
    let (consumed, produced) = (sum(|d| d.consumed), sum(|d| d.produced));
    if !with_data.is_empty() {
        out.insert(
            "total".into(),
            json!({
                "consumed_kwh": kwh(consumed),
                "produced_kwh": kwh(produced),
                "cop": cop(consumed, produced)
            }),
        );
    }
    let no_data: Vec<String> = days
        .iter()
        .filter(|d| !d.has_data())
        .map(|d| d.date.to_string())
        .collect();
    if !no_data.is_empty() {
        out.insert("no_data".into(), no_data.into());
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{self, fixtures};
    use crate::reports::chart;

    fn date(d: u32) -> Date {
        Date::new(2026, 12, d).unwrap()
    }

    /// A day with activity, as other clients describe it (made-up values): one point per
    /// local hour, and the fake points the server adds at the next midnight.
    fn busy() -> Value {
        json!([{
            "reportPeriod": "daily",
            "datasets": [
                {"id": "interval_energy_consumed", "data": [
                    {"x": "2026-12-07T06:00:00", "y": 0.4},
                    {"x": "2026-12-07T07:00:00", "y": 0.6},
                    {"x": "2026-12-07T19:00:00", "y": 0.5},
                    {"x": "2026-12-08T00:00:00", "y": 0.5}
                ]},
                {"id": "interval_energy_produced", "data": [
                    {"x": "2026-12-07T06:00:00", "y": 1.5},
                    {"x": "2026-12-07T07:00:00", "y": 2.1},
                    {"x": "2026-12-08T00:00:00", "y": 2.1}
                ]},
                {"id": "outside_temperature", "data": [
                    {"x": "2026-12-07T00:00:00", "y": 3}, {"x": "2026-12-08T00:00:00", "y": 3}
                ]}
            ],
            "totalConsumedEnergyForPeriod": 1.5,
            "totalProducedEnergyForPeriod": 3.6,
            "scop": 2.4,
            "averageOutdoorTemperature": 3,
            "from": "2026-12-07T00:00:00",
            "to": "2026-12-07T23:59:59"
        }])
    }

    /// The real answer for a day before the unit was registered (2026-12-08).
    fn empty() -> Value {
        json!([{
            "reportPeriod": "daily",
            "datasets": [
                {"id": "interval_energy_consumed", "data": []},
                {"id": "interval_energy_produced", "data": []},
                {"id": "outside_temperature", "data": [
                    {"x": "2026-12-06T00:00:00", "y": 0}, {"x": "2026-12-07T00:00:00", "y": 0}
                ]}
            ],
            "totalConsumedEnergyForPeriod": 0,
            "totalProducedEnergyForPeriod": 0,
            "scop": null,
            "averageOutdoorTemperature": 0,
            "from": "2026-12-06T00:00:00",
            "to": "2026-12-06T23:59:59",
            "timeUnit": "hour",
            "stepSize": 6
        }])
    }

    #[test]
    fn reads_a_day_and_drops_what_is_outside_it() {
        let d = day(chart(&busy()).unwrap(), date(7));
        assert_eq!(
            d.hours,
            [
                (6, Some(0.4), Some(1.5)),
                (7, Some(0.6), Some(2.1)),
                (19, Some(0.5), None)
            ]
        );
        assert_eq!(
            (d.consumed, d.produced, d.outdoor_avg),
            (Some(1.5), Some(3.6), Some(3.0))
        );
    }

    #[test]
    fn an_empty_day_has_no_figure() {
        let d = day(chart(&empty()).unwrap(), date(6));
        assert_eq!(
            d,
            Day {
                date: date(6),
                hours: vec![],
                consumed: None,
                produced: None,
                outdoor_avg: None
            }
        );
        assert!(!d.has_data());
    }

    #[test]
    fn a_total_without_points_still_counts() {
        let report = json!({"Datasets": [], "TotalConsumedEnergyForPeriod": 4.2, "TotalProducedEnergyForPeriod": "12.6"});
        let d = day(&report, date(7));
        assert_eq!(
            (d.hours.len(), d.consumed, d.produced),
            (0, Some(4.2), Some(12.6))
        );
    }

    #[test]
    fn shapes_hours_and_days() {
        let context = fixtures::context();
        let units = context::units(&context);
        let days = [
            day(chart(&empty()).unwrap(), date(6)),
            day(chart(&busy()).unwrap(), date(7)),
        ];
        let range = Range {
            from: date(6),
            to: date(7),
            granularity: Granularity::Hour,
        };
        assert_eq!(
            shape(&units[0], "estimated", &range, &days),
            json!({
                "unit": "Heat pump", "figures": "estimated", "granularity": "hour",
                "columns": ["start", "consumed_kwh", "produced_kwh"],
                "rows": [
                    ["2026-12-07 06:00", 0.4, 1.5],
                    ["2026-12-07 07:00", 0.6, 2.1],
                    ["2026-12-07 19:00", 0.5, null]
                ],
                "total": {"consumed_kwh": 1.5, "produced_kwh": 3.6, "cop": 2.4},
                "no_data": ["2026-12-06"]
            })
        );
        let range = Range {
            granularity: Granularity::Day,
            ..range
        };
        assert_eq!(
            shape(&units[0], "measured", &range, &days),
            json!({
                "unit": "Heat pump", "figures": "measured", "granularity": "day",
                "columns": ["date", "consumed_kwh", "produced_kwh", "cop", "outdoor_avg_c"],
                "rows": [["2026-12-07", 1.5, 3.6, 2.4, 3.0]],
                "total": {"consumed_kwh": 1.5, "produced_kwh": 3.6, "cop": 2.4},
                "no_data": ["2026-12-06"]
            })
        );
        // Nothing at all: no total.
        let out = shape(&units[0], "estimated", &range, &days[..1]);
        assert_eq!(out["rows"], json!([]));
        assert!(out.get("total").is_none());
    }

    #[test]
    fn resolves_the_range() {
        let today = date(8);
        let r = |f, t, g| Range::resolve(f, t, g, today);
        assert_eq!(
            r(None, None, None).unwrap(),
            Range {
                from: today,
                to: today,
                granularity: Granularity::Hour
            }
        );
        assert_eq!(r(Some("yesterday"), None, None).unwrap().from, date(7));
        assert_eq!(r(None, Some("2026-12-05"), None).unwrap().from, date(5));
        let week = r(Some("2026-12-02"), Some("today"), None).unwrap();
        assert_eq!(
            (week.granularity, week.days().count()),
            (Granularity::Day, 7)
        );
        assert_eq!(week.days().last(), Some(today));
        assert_eq!(
            r(Some("2026-12-02"), Some("today"), Some(Granularity::Hour))
                .unwrap()
                .granularity,
            Granularity::Hour
        );
        assert_eq!(
            r(Some("today"), None, Some(Granularity::Day))
                .unwrap()
                .granularity,
            Granularity::Day
        );

        assert!(
            r(Some("2026-12-09"), None, None)
                .unwrap_err()
                .contains("future")
        );
        assert!(
            r(Some("2026-12-07"), Some("2026-12-05"), None)
                .unwrap_err()
                .contains("later")
        );
        assert!(
            r(Some("7 dec"), None, None)
                .unwrap_err()
                .contains("YYYY-MM-DD")
        );
        assert!(
            r(Some("2026-11-30"), Some("today"), Some(Granularity::Hour))
                .unwrap_err()
                .contains("at most 7")
        );
        assert!(
            r(Some("2026-11-01"), Some("today"), None)
                .unwrap_err()
                .contains("38 days")
        );
        assert!(r(Some("2026-11-08"), Some("today"), None).is_ok());
    }

    #[test]
    fn asks_for_one_local_day() {
        assert_eq!(
            query("unit-id", date(7)),
            [
                ("unitId", "unit-id".to_owned()),
                ("period", "Daily".to_owned()),
                ("from", "2026-12-07T00:00:00.0000000".to_owned()),
                ("to", "2026-12-07T23:59:59.0000000".to_owned()),
            ]
        );
    }
}
