use std::marker::PhantomData;

use chrono::{DateTime, Duration, Utc};
use serde::{
    de::{value::MapAccessDeserializer, MapAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::{Map, Value};

use crate::models::{QuotaFormat, QuotaWindow, WeeklyQuotaCycle};

struct Bucket {
    key: &'static str,
    alias: Option<&'static str>,
    id: &'static str,
    label: &'static str,
    period_seconds: u64,
}

const WEEK_SECONDS: u64 = 7 * 24 * 60 * 60;
pub(super) const RESET_JITTER: Duration = Duration::minutes(5);
pub(super) const GEMINI_WEEKLY: &str = "geminiWeekly";
const RETAINED_WEEKS_PER_POOL: usize = 16;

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
        id: GEMINI_WEEKLY,
        label: "Weekly",
        period_seconds: WEEK_SECONDS,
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
        period_seconds: WEEK_SECONDS,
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
        // Missing/empty timers and the CLI's epoch sentinels represent an
        // untimed bucket. A malformed timer is not evidence of an idle reset.
        let resets_at = match bucket.get("reset_time") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if text.is_empty() => None,
            Some(value) => {
                let reset = DateTime::parse_from_rfc3339(value.as_str()?).ok()?.to_utc();
                (reset > DateTime::<Utc>::UNIX_EPOCH).then_some(reset)
            }
        };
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ArgonPools {
    pub(super) session: bool,
    // Only an explicit separate meter can close a weekly confirmation span.
    pub(super) weekly: Option<bool>,
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct QuotaReport {
    pub(super) windows: Vec<QuotaWindow>,
    pub(super) shared_argon: ArgonPools,
    expired_buckets: u8,
}

impl QuotaReport {
    pub(super) fn retain_current_at(&mut self, now: DateTime<Utc>) -> Result<(), QuotaParseError> {
        let mut has_current_timed_bucket = false;
        self.windows.retain(|window| match window.resets_at {
            None => true,
            Some(reset) if reset > now => {
                has_current_timed_bucket = true;
                true
            }
            Some(_) => {
                self.expired_buckets |= bucket_mask(&window.id);
                match window.id.as_str() {
                    "geminiPro" => self.shared_argon.session = false,
                    "geminiWeekly" => self.shared_argon.weekly = None,
                    _ => {}
                }
                false
            }
        });
        // An idle bucket does not make a report with only expired timed quotas current.
        if self.has_expired_windows() && !has_current_timed_bucket {
            Err(QuotaParseError::Expired)
        } else {
            Ok(())
        }
    }

    pub(super) fn has_expired_windows(&self) -> bool {
        self.expired_buckets != 0
    }

    /// Both reports must have been filtered at the same time before comparing them.
    pub(super) fn replaces_expired_from(&self, earlier: &Self) -> bool {
        self.windows.iter().any(|window| {
            window.resets_at.is_some() && earlier.expired_buckets & bucket_mask(&window.id) != 0
        })
    }
}

fn bucket_mask(id: &str) -> u8 {
    BUCKETS
        .iter()
        .position(|bucket| bucket.id == id)
        .map_or(0, |index| 1 << index)
}

fn quota_report(
    measurements: [Option<Measurement>; BUCKETS.len()],
) -> Result<QuotaReport, QuotaParseError> {
    let windows: Vec<_> = BUCKETS
        .iter()
        .zip(measurements)
        .filter_map(|(bucket, measurement)| Some(measurement?.into_window(bucket)))
        .collect();
    if windows.is_empty() {
        Err(QuotaParseError::Invalid)
    } else {
        Ok(QuotaReport {
            windows,
            ..QuotaReport::default()
        })
    }
}

/// The usage archive may predate quota receipts. It can establish a boundary,
/// but without a reading it cannot establish a manual reset.
#[derive(Clone, Copy)]
pub(super) struct WeekAnchor {
    pub start: DateTime<Utc>,
    pub reset: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
}

#[derive(Default)]
pub(super) struct WeeklyUpdate {
    pub changed: bool,
    pub gemini_end: Option<DateTime<Utc>>,
    pub gemini_percent: Option<f64>,
    pub uncertain_until: Option<DateTime<Utc>>,
}

fn cutover(
    prior: WeekAnchor,
    target: DateTime<Utc>,
    before: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    // Cycle keys are in milliseconds, even when the report has finer precision.
    let first = DateTime::from_timestamp_millis(prior.start.timestamp_millis() + 1)?;
    let last = before
        .min(prior.reset)
        .checked_sub_signed(Duration::nanoseconds(1))?;
    (first <= last).then(|| target.clamp(first, last))
}

/// Advance both pools once. Gemini's local usage projection consumes the exact
/// committed cut and start, never a second inference from reset minus seven days.
pub(super) fn observe_weekly_quotas(
    cycles: &mut Vec<WeeklyQuotaCycle>,
    quotas: &[QuotaWindow],
    observed_at: DateTime<Utc>,
    usage_anchor: Option<WeekAnchor>,
) -> WeeklyUpdate {
    let mut update = WeeklyUpdate::default();
    for quota in quotas {
        let gemini = quota.id == GEMINI_WEEKLY;
        if (!gemini && quota.id != "claudeWeekly")
            || quota.period_seconds != WEEK_SECONDS
            || quota.estimated
            || !quota.used_percent.is_finite()
        {
            continue;
        }
        let mut latest = cycles.iter_mut().find(|cycle| cycle.quota_id == quota.id);
        if latest
            .as_ref()
            .is_some_and(|row| observed_at < row.last_observed_at)
        {
            continue;
        }
        let mut prior = latest.as_ref().map(|row| WeekAnchor {
            start: row.started_at,
            reset: row.scheduled_reset_at,
            end: row.ended_at,
        });
        if let Some(anchor) =
            usage_anchor.filter(|a| gemini && prior.is_none_or(|p| p.start < a.start))
        {
            prior = Some(anchor);
            latest = None;
        }
        let used = quota.used_percent.clamp(0.0, 100.0);
        let Some(reset) = quota.resets_at else {
            if let (Some(row), Some(anchor)) = (latest, prior) {
                if quota.used_percent == 0.0
                    && row.last_observed_used_percent >= 5.0
                    && anchor.end.is_none()
                    && observed_at < anchor.reset
                    && observed_at.timestamp_millis() > anchor.start.timestamp_millis()
                {
                    row.ended_at = Some(observed_at);
                    if gemini {
                        update.gemini_end = row.ended_at;
                    }
                    update.changed = true;
                }
            }
            continue;
        };
        let Some(mut start) = reset.checked_sub_signed(Duration::weeks(1)) else {
            continue;
        };
        if reset <= observed_at {
            continue;
        }
        let mut close = None;
        let mut uncertain_until = None;
        if let Some(anchor) = prior {
            let shift = reset - anchor.reset;
            if shift < -RESET_JITTER {
                continue;
            }
            let same = shift <= RESET_JITTER;
            if let Some(end) = anchor.end {
                // An idle report closed the segment without opening another.
                // Neither a replay nor a resumed timer can reopen it.
                if observed_at < end || (same && end == anchor.reset) {
                    continue;
                }
                start = if same { end } else { start.max(end) };
            } else if same {
                if let Some(row) = latest.as_ref().filter(|row| {
                    let old = row.last_observed_used_percent;
                    observed_at < anchor.reset
                        && ((quota.used_percent == 0.0 && old >= 5.0)
                            || (used > 0.0 && old - used >= 10.0))
                }) {
                    let (target, before) = if used == 0.0 {
                        (observed_at, reset)
                    } else {
                        (row.last_observed_at, observed_at)
                    };
                    let Some(at) = cutover(anchor, target, before).filter(|at| *at <= observed_at)
                    else {
                        continue;
                    };
                    start = at;
                    close = Some(at);
                    if used != 0.0 && observed_at - at > Duration::minutes(10) {
                        uncertain_until = Some(observed_at);
                    }
                } else {
                    start = anchor.start;
                }
            } else if start.timestamp_millis() > anchor.start.timestamp_millis() {
                close = Some(start.min(anchor.reset));
            } else {
                // A shifted nominal week may still begin before a manual cut.
                // Keep the real boundary rather than overlap the closed segment.
                start = anchor.start;
            }
        }
        if start > observed_at {
            continue;
        }
        if gemini {
            update.gemini_end = close;
            update.gemini_percent = Some(quota.used_percent);
            update.uncertain_until = uncertain_until;
        }
        if let Some(row) = latest {
            if row.started_at == start {
                if row.scheduled_reset_at != reset
                    || row.last_observed_at != observed_at
                    || row.last_observed_used_percent != used
                {
                    row.scheduled_reset_at = reset;
                    row.last_observed_at = observed_at;
                    row.last_observed_used_percent = used;
                    update.changed = true;
                }
                continue;
            }
            if close.is_some() {
                row.ended_at = close;
            }
        }
        cycles.push(WeeklyQuotaCycle {
            quota_id: quota.id.clone(),
            started_at: start,
            scheduled_reset_at: reset,
            ended_at: None,
            last_observed_at: observed_at,
            last_observed_used_percent: used,
        });
        cycles.sort_unstable_by(|left, right| {
            right
                .started_at
                .cmp(&left.started_at)
                .then_with(|| left.quota_id.cmp(&right.quota_id))
        });
        let mut retained = 0;
        cycles.retain(|cycle| {
            if cycle.quota_id != quota.id {
                return true;
            }
            retained += 1;
            retained <= RETAINED_WEEKS_PER_POOL
        });
        update.changed = true;
    }
    for cycle in cycles {
        if cycle.ended_at.is_none() && cycle.scheduled_reset_at <= observed_at {
            cycle.ended_at = Some(cycle.scheduled_reset_at);
            update.changed = true;
        }
    }
    update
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
pub(super) fn parse_cli_quota_summary(bytes: &[u8]) -> Result<QuotaReport, QuotaParseError> {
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
    let mut shared_argon = ArgonPools::default();
    let mut separate_argon = false;
    for (group, bucket) in response
        .command
        .data
        .groups
        .iter()
        .filter_map(|group| Some((group, group.get("buckets")?.as_array()?)))
        .flat_map(|(group, buckets)| buckets.iter().map(move |bucket| (group, bucket)))
    {
        let Some(key) = bucket.get("id").and_then(Value::as_str) else {
            continue;
        };
        if key.starts_with("gemini-argon-") || key.starts_with("gemini-4-argon-") {
            separate_argon = true;
        }
        let Some(index) = BUCKETS.iter().position(|spec| spec.key == key) else {
            continue;
        };
        if measurements[index].is_none() {
            measurements[index] = Measurement::read(bucket, |value| {
                value
                    .as_f64()
                    .or_else(|| value.as_str()?.parse::<f64>().ok())
            });
            if measurements[index].is_some() {
                match key {
                    "gemini-5h" => shared_argon.session = group_reports_argon(group),
                    "gemini-weekly" if group_reports_argon(group) => {
                        shared_argon.weekly = Some(true)
                    }
                    _ => {}
                }
            }
        }
    }
    let mut report = quota_report(measurements)?;
    report.shared_argon = if separate_argon {
        ArgonPools {
            session: false,
            weekly: Some(false),
        }
    } else {
        shared_argon
    };
    Ok(report)
}

#[cfg(any(windows, test))]
fn group_reports_argon(group: &Value) -> bool {
    group
        .get("description")
        .and_then(Value::as_str)
        .and_then(|text| text.strip_prefix("Models within this group:"))
        .is_some_and(|models| {
            models.split(',').any(|name| {
                let name = name.trim();
                name.eq_ignore_ascii_case("Gemini 4 Argon")
                    || name.eq_ignore_ascii_case("gemini-4-argon")
            })
        })
}

pub(super) fn parse_statusline(
    bytes: &[u8],
) -> Result<(Option<String>, QuotaReport), QuotaParseError> {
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
    let report = quota_report(measurements)?;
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
    Ok((plan, report))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn active_cli(bytes: &[u8], now: DateTime<Utc>) -> Result<Vec<QuotaWindow>, QuotaParseError> {
        let mut report = parse_cli_quota_summary(bytes)?;
        report.retain_current_at(now)?;
        Ok(report.windows)
    }

    fn active_statusline(
        bytes: &[u8],
        now: DateTime<Utc>,
    ) -> Result<(Option<String>, Vec<QuotaWindow>), QuotaParseError> {
        let (plan, mut report) = parse_statusline(bytes)?;
        report.retain_current_at(now)?;
        Ok((plan, report.windows))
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
        let quotas = active_cli(CLI.as_bytes(), now()).unwrap();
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
    fn argon_membership_requires_the_winning_cli_group_and_no_separate_meter() {
        let mut response = json!({
            "status": "SUCCESS", "num_turns": 0, "conversation_id": "",
            "command": {"name": "usage", "data": {"groups": [
                {"description": "Models within this group: Gemini 4 Neon, Gemini 4 Argon",
                 "buckets": [{"id":"gemini-5h","remaining_fraction":0.7,"reset_time":now()}]},
                {"description": "Models within this group: Gemini 4 Argon Image",
                 "buckets": [{"id":"gemini-weekly","remaining_fraction":"0.8","reset_time":"2026-12-01T12:00:00Z"}]},
                {"description": "Models within this group: Gemini 4 Argon",
                 "buckets": [{"id":"gemini-weekly","remaining_fraction":0.1}]}
            ]}}
        });
        let parse =
            |value: &Value| parse_cli_quota_summary(&serde_json::to_vec(value).unwrap()).unwrap();
        let mut report = parse(&response);
        assert!(report.shared_argon.session);
        assert_eq!(report.shared_argon.weekly, None);
        report.retain_current_at(now()).unwrap();
        assert_eq!(report.shared_argon, ArgonPools::default());

        response["command"]["data"]["groups"][1]["description"] =
            json!("Models within this group: gemini-4-argon");
        assert_eq!(parse(&response).shared_argon.weekly, Some(true));
        for id in ["gemini-argon-wtu-weekly", "gemini-4-argon-5h"] {
            response["command"]["data"]["groups"][2]["buckets"][0]["id"] = json!(id);
            let report = parse(&response);
            assert!(!report.shared_argon.session);
            assert_eq!(report.shared_argon.weekly, Some(false));
            assert_eq!(report.windows.len(), 2);
            assert_eq!(report.windows[1].used_percent, 20.0);
        }

        let (_, statusline) = parse_statusline(
            br#"{
            "plan_tier":"Pro","model":{"display_name":"Gemini 4 Argon"},
            "quota":{"gemini-weekly":{"remaining_fraction":0.2,
                "description":"Models within this group: Gemini 4 Argon"}}
        }"#,
        )
        .unwrap();
        assert_eq!(statusline.shared_argon, ArgonPools::default());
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
                active_cli(CLI.replace(valid, invalid).as_bytes(), now()),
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
                active_cli(&serde_json::to_vec(&rejected).unwrap(), now()),
                Err(QuotaParseError::Invalid)
            );
        }
    }

    #[test]
    fn normalizes_statusline_plan_and_canonical_keys_without_filling_expired_buckets() {
        let (plan, quotas) = active_statusline(
            br#"{"plan_tier":"  google AI pRo  ","quota":{
                "gemini-5h":{"remaining_fraction":0.4,"reset_time":"2026-11-30T14:00:00+02:00"},
                "gemini-weekly":{"remaining_fraction":0.25,"reset_time":"2026-12-01T12:00:00Z"},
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
        assert!(quotas[0].resets_at.is_some());
        assert!(quotas[1].resets_at.is_none());

        for canonical in [json!(null), json!({"remaining_fraction":1.01})] {
            let payload = json!({"quota":{
                "3p-5h":canonical,
                "claude-5h":{"remaining_fraction":0.4}
            }});
            assert_eq!(
                active_statusline(&serde_json::to_vec(&payload).unwrap(), now()),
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
                active_statusline(&serde_json::to_vec(&payload).unwrap(), now()).unwrap();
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
    fn invalid_timers_are_not_idle_observations() {
        for timer in [json!("garbage"), json!(42), json!({}), json!(false)] {
            let payload = json!({"quota":{
                "gemini-weekly":{"remaining_fraction":1,"reset_time":timer},
                "claude-weekly":{"remaining_fraction":0.5}
            }});
            let (_, windows) =
                active_statusline(&serde_json::to_vec(&payload).unwrap(), now()).unwrap();
            assert_eq!(windows.len(), 1);
            assert_eq!(windows[0].id, "claudeWeekly");
        }
        for timer in [
            json!(null),
            json!(""),
            json!("0001-01-01T00:00:00Z"),
            json!("1970-01-01T00:00:00Z"),
        ] {
            let payload =
                json!({"quota":{"gemini-weekly":{"remaining_fraction":1,"reset_time":timer}}});
            let (_, windows) =
                active_statusline(&serde_json::to_vec(&payload).unwrap(), now()).unwrap();
            assert_eq!((windows[0].used_percent, windows[0].resets_at), (0.0, None));
        }
    }

    #[test]
    fn cut_requires_a_distinct_millisecond_inside_the_old_window() {
        let start = now() + Duration::microseconds(100);
        let reset = start + Duration::weeks(1);
        let mut quota = Measurement {
            remaining: 0.5,
            resets_at: Some(reset),
        }
        .into_window(&BUCKETS[1]);
        let mut history = Vec::new();
        let mut observe = |at, used| {
            quota.used_percent = used;
            observe_weekly_quotas(&mut history, std::slice::from_ref(&quota), at, None)
        };
        observe(start, 50.0);
        assert!(!observe(start + Duration::microseconds(1), 10.0).changed);
        assert!(!observe(start + Duration::microseconds(2), 0.0).changed);
        let cut = observe(start + Duration::seconds(1), 10.0);
        let first = now() + Duration::milliseconds(1);
        assert_eq!(cut.gemini_end, Some(first));
        assert_eq!(history[0].started_at, first);
        assert_eq!(history[1].ended_at, Some(first));
        assert_eq!(history[1].last_observed_used_percent, 50.0);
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
            active_cli(cli.as_bytes(), now()),
            Err(QuotaParseError::Expired)
        );
        assert_eq!(
            active_statusline(statusline.as_bytes(), now()),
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
                active_statusline(payload, now()),
                Err(QuotaParseError::Invalid)
            );
        }
    }

    #[test]
    fn expires_timed_buckets_without_using_untimed_values_as_replacements() {
        let now = now();
        let (_, mut statusline) = parse_statusline(
            br#"{"quota":{
                "gemini-5h":{"remaining_fraction":0.25,"reset_time":"2026-11-30T12:00:00Z"},
                "gemini-weekly":{"remaining_fraction":0.75,"reset_time":"2026-12-01T12:00:00Z"}
            }}"#,
        )
        .unwrap();
        assert_eq!(statusline.retain_current_at(now), Ok(()));
        assert_eq!(statusline.retain_current_at(now), Ok(()));
        assert!(statusline.has_expired_windows());
        assert_eq!(statusline.windows[0].id, "geminiWeekly");

        for (id, reset, replaces) in [
            ("gemini-weekly", "2026-12-01T12:00:00Z", false),
            ("gemini-5h", "0001-01-01T00:00:00Z", false),
            ("gemini-5h", "1970-01-01T00:00:00Z", false),
            ("gemini-5h", "2026-11-30T12:00:00Z", false),
            ("gemini-5h", "2026-11-30T13:00:00Z", true),
        ] {
            let payload = json!({
                "status":"SUCCESS","num_turns":0,"conversation_id":"",
                "command":{"name":"usage","data":{"groups":[{"buckets":[
                    {"id":id,"remaining_fraction":0.5,"reset_time":reset},
                    {"id":"3p-weekly","remaining_fraction":0.75,"reset_time":"2026-12-01T12:00:00Z"}
                ]}]}}
            });
            let mut cli = parse_cli_quota_summary(&serde_json::to_vec(&payload).unwrap()).unwrap();
            assert_eq!(cli.retain_current_at(now), Ok(()));
            assert_eq!(
                cli.replaces_expired_from(&statusline),
                replaces,
                "{id} {reset}"
            );
        }

        let (_, mut idle_and_expired) = parse_statusline(
            br#"{"quota":{
                "gemini-5h":{"remaining_fraction":0.25,"reset_time":"2026-11-30T12:00:00Z"},
                "gemini-weekly":{"remaining_fraction":1,"reset_time":"0001-01-01T00:00:00Z"}
            }}"#,
        )
        .unwrap();
        for _ in 0..2 {
            assert_eq!(
                idle_and_expired.retain_current_at(now),
                Err(QuotaParseError::Expired)
            );
        }
    }
}
