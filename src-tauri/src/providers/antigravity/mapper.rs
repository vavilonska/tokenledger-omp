use std::marker::PhantomData;

use chrono::{DateTime, Utc};
use serde::{
    de::{value::MapAccessDeserializer, MapAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::{Map, Value};

use crate::models::{QuotaFormat, QuotaWindow};

struct Bucket {
    key: &'static str,
    alias: Option<&'static str>,
    id: &'static str,
    label: &'static str,
    period_seconds: u64,
}

const BUCKETS: [Bucket; 4] = [
    Bucket {
        key: "gemini-5h",
        alias: None,
        id: "geminiPro",
        label: "Session",
        period_seconds: 5 * 60 * 60,
    },
    Bucket {
        key: "gemini-weekly",
        alias: None,
        id: "geminiWeekly",
        label: "Weekly",
        period_seconds: 7 * 24 * 60 * 60,
    },
    Bucket {
        key: "3p-5h",
        alias: Some("claude-5h"),
        id: "claude",
        label: "Claude",
        period_seconds: 5 * 60 * 60,
    },
    Bucket {
        key: "3p-weekly",
        alias: Some("claude-weekly"),
        id: "claudeWeekly",
        label: "Claude Weekly",
        period_seconds: 7 * 24 * 60 * 60,
    },
];

#[derive(Debug, PartialEq, Eq)]
pub(super) enum QuotaParseError {
    Invalid,
    Expired,
}

struct Measurement {
    remaining: f64,
    resets_at: Option<DateTime<Utc>>,
}

impl Measurement {
    fn read(bucket: &Value, read_fraction: impl FnOnce(&Value) -> Option<f64>) -> Option<Self> {
        if !matches!(
            bucket.get("disabled"),
            None | Some(Value::Null | Value::Bool(false))
        ) {
            return None;
        }
        let remaining = read_fraction(bucket.get("remaining_fraction")?)?;
        if !(0.0..=1.0).contains(&remaining) {
            return None;
        }
        let resets_at = bucket
            .get("reset_time")
            .and_then(Value::as_str)
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.to_utc())
            .filter(|value| *value != DateTime::<Utc>::UNIX_EPOCH);
        Some(Self {
            remaining,
            resets_at,
        })
    }

    fn into_window(self, bucket: &Bucket) -> QuotaWindow {
        QuotaWindow {
            id: bucket.id.into(),
            label: bucket.label.into(),
            used_percent: ((1.0 - self.remaining) * 100.0).round(),
            resets_at: self.resets_at,
            period_seconds: bucket.period_seconds,
            format: QuotaFormat::Percent,
            used_value: None,
            limit_value: None,
            unit: None,
            estimated: false,
            source_note: None,
        }
    }
}

fn current_windows(
    measurements: [Option<Measurement>; BUCKETS.len()],
    now: DateTime<Utc>,
) -> Result<Vec<QuotaWindow>, QuotaParseError> {
    if measurements.iter().all(Option::is_none) {
        return Err(QuotaParseError::Invalid);
    }
    let windows: Vec<_> = BUCKETS
        .iter()
        .zip(measurements)
        .filter_map(|(bucket, measurement)| {
            let measurement = measurement?;
            measurement
                .resets_at
                .is_none_or(|reset| reset > now)
                .then(|| measurement.into_window(bucket))
        })
        .collect();
    if windows.is_empty() {
        Err(QuotaParseError::Expired)
    } else {
        Ok(windows)
    }
}

fn read_json_object<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, QuotaParseError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let payload = object(&mut deserializer).map_err(|_| QuotaParseError::Invalid)?;
    deserializer.end().map_err(|_| QuotaParseError::Invalid)?;
    Ok(payload)
}

// A derived struct would also accept a positional JSON array. The wire protocol
// uses objects; enforce that shape while retaining duplicate-field rejection.
fn object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Object<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Object(PhantomData))
}

#[cfg(any(windows, test))]
pub(super) fn parse_cli_quota_summary(
    bytes: &[u8],
    now: DateTime<Utc>,
) -> Result<Vec<QuotaWindow>, QuotaParseError> {
    use std::borrow::Cow;

    #[derive(Deserialize)]
    struct Response<'a> {
        #[serde(borrow)]
        status: Cow<'a, str>,
        num_turns: u64,
        #[serde(borrow)]
        conversation_id: Cow<'a, str>,
        #[serde(borrow, deserialize_with = "object")]
        command: UsageCommand<'a>,
    }

    #[derive(Deserialize)]
    struct UsageCommand<'a> {
        #[serde(borrow)]
        name: Cow<'a, str>,
        #[serde(deserialize_with = "object")]
        data: UsageData,
    }

    #[derive(Deserialize)]
    struct UsageData {
        groups: Vec<Value>,
    }

    let response: Response<'_> = read_json_object(bytes)?;
    if response.status != "SUCCESS"
        || response.num_turns != 0
        || !response.conversation_id.is_empty()
        || response.command.name != "usage"
    {
        return Err(QuotaParseError::Invalid);
    }

    let mut measurements = [const { None }; BUCKETS.len()];
    for bucket in response
        .command
        .data
        .groups
        .iter()
        .filter_map(|group| group.get("buckets")?.as_array())
        .flatten()
    {
        let Some(key) = bucket.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(index) = BUCKETS.iter().position(|spec| spec.key == key) else {
            continue;
        };
        if measurements[index].is_none() {
            measurements[index] = Measurement::read(bucket, |value| {
                value
                    .as_f64()
                    .or_else(|| value.as_str()?.parse::<f64>().ok())
            });
        }
    }
    current_windows(measurements, now)
}

pub(super) fn parse_statusline(
    bytes: &[u8],
    now: DateTime<Utc>,
) -> Result<(Option<String>, Vec<QuotaWindow>), QuotaParseError> {
    #[derive(Deserialize)]
    struct Payload {
        quota: Map<String, Value>,
        #[serde(default)]
        plan_tier: Value,
    }

    let Payload { quota, plan_tier } = read_json_object(bytes)?;
    let measurements = BUCKETS.each_ref().map(|bucket| {
        // A present canonical key wins even when it is disabled or malformed.
        let value = quota.get(bucket.key).or_else(|| quota.get(bucket.alias?))?;
        Measurement::read(value, Value::as_f64)
    });
    let windows = current_windows(measurements, now)?;
    let plan = plan_tier.as_str().and_then(|raw| {
        let raw = raw.trim();
        [
            ("Free", "Google AI Free"),
            ("Pro", "Google AI Pro"),
            ("Ultra", "Google AI Ultra"),
        ]
        .into_iter()
        .find(|(tier, branded)| raw.eq_ignore_ascii_case(tier) || raw.eq_ignore_ascii_case(branded))
        .map(|(tier, _)| tier.to_owned())
    });
    Ok((plan, windows))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    const CLI: &str = r#"{
        "status":"SUCCESS", "num_turns":0, "conversation_id":"",
        "command":{"name":"usage", "data":{"groups":[{"buckets":[
            {"id":"gemini-5h","remaining_fraction":1,"reset_time":"2026-11-30T12:00:00Z"},
            {"id":"gemini-weekly","remaining_fraction":"0.625","reset_time":"2026-12-02T10:00:00+02:00"},
            {"id":"3p-5h","remaining_fraction":0,"reset_time":"1970-01-01T01:00:00+01:00"},
            {"id":"3p-weekly","remaining_fraction":0.5,"disabled":true},
            {"id":"claude-weekly","remaining_fraction":0.5},
            {"id":"unrelated","remaining_fraction":0.25}
        ]}]}}
    }"#;

    #[test]
    fn maps_only_current_official_cli_buckets() {
        let quotas = parse_cli_quota_summary(CLI.as_bytes(), now()).unwrap();
        assert_eq!(quotas.len(), 2);
        assert_eq!(quotas[0].id, "geminiWeekly");
        assert_eq!(quotas[0].used_percent, 38.0);
        assert_eq!(quotas[0].period_seconds, 604_800);
        assert_eq!(
            quotas[0].resets_at,
            Some("2026-12-02T08:00:00Z".parse().unwrap())
        );
        assert_eq!(quotas[1].id, "claude");
        assert_eq!(quotas[1].used_percent, 100.0);
        assert_eq!(quotas[1].period_seconds, 18_000);
        assert_eq!(quotas[1].resets_at, None);
    }

    #[test]
    fn rejects_any_non_usage_or_ambiguous_cli_envelope() {
        for (valid, invalid) in [
            (r#""status":"SUCCESS""#, r#""status":"ERROR""#),
            (
                r#""status":"SUCCESS""#,
                r#""status":"ERROR","status":"SUCCESS""#,
            ),
            (r#""num_turns":0"#, r#""num_turns":1"#),
            (r#""num_turns":0"#, r#""num_turns":"0""#),
            (r#""num_turns":0"#, r#""num_turns":0.0"#),
            (r#""num_turns":0"#, r#""num_turns":1,"num_turns":0"#),
            (r#""conversation_id":"""#, r#""conversation_id":" ""#),
            (r#""conversation_id":"""#, r#""conversation_id":null"#),
            (r#""name":"usage""#, r#""name":"quota""#),
            (r#""name":"usage""#, r#""name":"quota","name":"usage""#),
        ] {
            assert_eq!(
                parse_cli_quota_summary(CLI.replace(valid, invalid).as_bytes(), now()),
                Err(QuotaParseError::Invalid),
                "{invalid}"
            );
        }
        let good: Value = serde_json::from_str(CLI).unwrap();
        let command = &good["command"];
        let data = &command["data"];
        let groups = &data["groups"];
        for rejected in [
            json!(["SUCCESS", 0, "", command]),
            json!({"status":"SUCCESS","num_turns":0,"conversation_id":"","command":["usage",data]}),
            json!({"status":"SUCCESS","num_turns":0,"conversation_id":"","command":{"name":"usage","data":[groups]}}),
            json!({"status":"SUCCESS","num_turns":0,"conversation_id":"","command":{"name":"usage","data":{"groups":{"notAnArray":groups}}}}),
            json!({"status":"SUCCESS","num_turns":0,"command": command}),
        ] {
            assert_eq!(
                parse_cli_quota_summary(&serde_json::to_vec(&rejected).unwrap(), now()),
                Err(QuotaParseError::Invalid)
            );
        }
    }

    #[test]
    fn normalizes_statusline_plan_and_canonical_keys_without_filling_expired_buckets() {
        let (plan, quotas) = parse_statusline(
            br#"{"plan_tier":"  google AI pRo  ","quota":{
                "gemini-5h":{"remaining_fraction":0.4,"reset_time":"2026-11-30T14:00:00+02:00"},
                "gemini-weekly":{"remaining_fraction":0.25,"reset_time":"invalid"},
                "claude-5h":{"remaining_fraction":0.5,"reset_time":"1970-01-01T00:00:00Z"},
                "claude-weekly":{"remaining_fraction":0.75},
                "3p-weekly":{"remaining_fraction":0.1,"disabled":true}
            }}"#,
            now(),
        )
        .unwrap();
        assert_eq!(plan.as_deref(), Some("Pro"));
        assert_eq!(quotas.len(), 2);
        assert_eq!(quotas[0].id, "geminiWeekly");
        assert_eq!(quotas[0].used_percent, 75.0);
        assert_eq!(quotas[1].id, "claude");
        assert_eq!(quotas[1].used_percent, 50.0);
        assert!(quotas.iter().all(|quota| quota.resets_at.is_none()));

        for canonical in [json!(null), json!({"remaining_fraction":1.01})] {
            let payload = json!({"quota":{
                "3p-5h":canonical,
                "claude-5h":{"remaining_fraction":0.4}
            }});
            assert_eq!(
                parse_statusline(&serde_json::to_vec(&payload).unwrap(), now()),
                Err(QuotaParseError::Invalid)
            );
        }
    }

    #[test]
    fn displays_only_known_statusline_tiers_and_all_four_supported_buckets() {
        for (tier, expected) in [
            (json!("  ULTRA "), Some("Ultra")),
            (json!("Google AI Free"), Some("Free")),
            (json!("Google AI Pro trial"), None),
            (json!(123), None),
        ] {
            let payload = json!({"plan_tier": tier, "quota":{
                "gemini-5h":{"remaining_fraction":0},
                "gemini-weekly":{"remaining_fraction":1},
                "3p-5h":{"remaining_fraction":0.5},
                "3p-weekly":{"remaining_fraction":0.25},
                "claude-5h":{"remaining_fraction":0.8}
            }});
            let (plan, windows) =
                parse_statusline(&serde_json::to_vec(&payload).unwrap(), now()).unwrap();
            assert_eq!(plan.as_deref(), expected);
            assert_eq!(
                windows
                    .iter()
                    .map(|window| (window.id.as_str(), window.used_percent))
                    .collect::<Vec<_>>(),
                [
                    ("geminiPro", 100.0),
                    ("geminiWeekly", 0.0),
                    ("claude", 50.0),
                    ("claudeWeekly", 75.0),
                ]
            );
        }
    }

    #[test]
    fn distinguishes_expired_from_invalid_quota_for_both_sources() {
        let expired =
            r#"{"id":"gemini-5h","remaining_fraction":1,"reset_time":"2026-11-30T11:59:59Z"}"#;
        let cli = format!(
            r#"{{"status":"SUCCESS","num_turns":0,"conversation_id":"","command":{{"name":"usage","data":{{"groups":[{{"buckets":[{expired}]}}]}}}}}}"#
        );
        let statusline = format!(r#"{{"quota":{{"gemini-5h":{expired}}}}}"#);
        assert_eq!(
            parse_cli_quota_summary(cli.as_bytes(), now()),
            Err(QuotaParseError::Expired)
        );
        assert_eq!(
            parse_statusline(statusline.as_bytes(), now()),
            Err(QuotaParseError::Expired)
        );
        for payload in [
            br#"{"quota":{"gemini-5h":{"remaining_fraction":-0.01}}}"#.as_slice(),
            br#"{"quota":{"gemini-5h":{"remaining_fraction":"0.50"}}}"#,
            br#"{"quota":{"gemini-5h":{"remaining_amount":1}}}"#,
            br#"{"quota":{"unrelated":{"remaining_fraction":0.5}}}"#,
            br#"{"quota":[]}"#,
            br#"[{"gemini-5h":{"remaining_fraction":0.5}},"Pro"]"#,
            br#"{"quota":{"gemini-5h":{"remaining_fraction":0.5}}} junk"#,
        ] {
            assert_eq!(
                parse_statusline(payload, now()),
                Err(QuotaParseError::Invalid)
            );
        }
    }
}
