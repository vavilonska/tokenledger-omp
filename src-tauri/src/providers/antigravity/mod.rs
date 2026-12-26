mod cli;
pub(super) mod local_usage;
mod mapper;
mod native_usage;
pub(super) mod statusline;

pub(super) use native_usage::file_receipt;

use std::{path::PathBuf, sync::Arc};

use chrono::{DateTime, Utc};

use crate::{
    models::{
        MetricDefinition, MetricSection, ProviderDefinition, ProviderErrorKind, ProviderSnapshot,
        UsageHistory, UsagePeriodSelection,
    },
    pricing::PricingStore,
    providers::{
        log_usage::{scan_or_cached_usage, LogCacheError},
        CacheIdentity, ProviderError, UsageProvider,
    },
    storage::Storage,
};

use mapper::QuotaReport;

pub(crate) fn definition() -> ProviderDefinition {
    ProviderDefinition {
        id: "antigravity".into(),
        display_name: "Antigravity".into(),
        short_name: "A".into(),
        fallback_enabled: false,
        local_usage_source_note: Some(local_usage::SOURCE_NOTE.into()),
        links: vec![],
        metrics: vec![
            MetricDefinition::quota(
                "antigravity.geminiPro",
                "Session",
                "geminiPro",
                true,
                true,
                MetricSection::AlwaysVisible,
                true,
                "S",
            )
            .with_quota_reset(Some(UsagePeriodSelection::SessionCycle)),
            MetricDefinition::quota(
                "antigravity.geminiWeekly",
                "Weekly",
                "geminiWeekly",
                false,
                true,
                MetricSection::AlwaysVisible,
                true,
                "W",
            )
            .with_quota_reset(Some(UsagePeriodSelection::WeeklyCycle)),
            MetricDefinition::quota(
                "antigravity.claude",
                "Claude",
                "claude",
                true,
                true,
                MetricSection::OnDemand,
                false,
                "C",
            )
            .with_quota_reset(None),
            MetricDefinition::quota(
                "antigravity.claudeWeekly",
                "Claude Weekly",
                "claudeWeekly",
                false,
                true,
                MetricSection::OnDemand,
                false,
                "CW",
            )
            .with_quota_reset(None),
            MetricDefinition::trend("antigravity.trend"),
            MetricDefinition::usage(
                "antigravity.sessionCycle",
                "5h API Value",
                UsagePeriodSelection::SessionCycle,
                MetricSection::OnDemand,
                "5$",
            ),
            MetricDefinition::usage(
                "antigravity.weeklyCycle",
                "Weekly API Value",
                UsagePeriodSelection::WeeklyCycle,
                MetricSection::OnDemand,
                "W$",
            ),
            MetricDefinition::usage(
                "antigravity.today",
                "Today",
                UsagePeriodSelection::Today,
                MetricSection::OnDemand,
                "T",
            ),
            MetricDefinition::usage(
                "antigravity.yesterday",
                "Yesterday",
                UsagePeriodSelection::Yesterday,
                MetricSection::OnDemand,
                "Y",
            ),
            MetricDefinition::usage(
                "antigravity.last30",
                "Last 30 Days",
                UsagePeriodSelection::Last30Days,
                MetricSection::OnDemand,
                "M",
            ),
        ],
    }
}

pub struct AntigravityProvider {
    snapshot_path: PathBuf,
    tool_directory: PathBuf,
    storage: Arc<Storage>,
    pricing: Arc<PricingStore>,
}

impl AntigravityProvider {
    pub fn new(
        snapshot_path: PathBuf,
        tool_directory: PathBuf,
        storage: Arc<Storage>,
        pricing: Arc<PricingStore>,
    ) -> Self {
        Self {
            snapshot_path,
            tool_directory,
            storage,
            pricing,
        }
    }

    fn finish_refresh(
        &self,
        quotas: Result<(Option<String>, QuotaReport, DateTime<Utc>), QuotaError>,
        now: impl FnOnce() -> DateTime<Utc>,
        collect: impl FnOnce(&Storage) -> Result<local_usage::Observations, LogCacheError>,
    ) -> Result<ProviderSnapshot, ProviderError> {
        let (plan, report, observed_at, quota_error) = match quotas {
            Ok((plan, report, at)) => (plan, report, at, None),
            Err(error) => (None, QuotaReport::default(), now(), Some(error)),
        };
        let mut warnings = Vec::new();
        let mut scan_failed = false;
        let mut observed_windows = None;
        let mut usage = scan_or_cached_usage(
            &self.storage,
            "antigravity",
            CacheIdentity::Unscoped,
            "Antigravity",
            || {
                // A valid quota reading is still evidence if the local files could
                // not be read. Commit both ledgers before falling back to cache.
                let (events, scan_error) = match collect(&self.storage) {
                    Ok(events) => (events, None),
                    Err(error) => (
                        local_usage::Observations {
                            incomplete: true,
                            ..Default::default()
                        },
                        Some(error),
                    ),
                };
                local_usage::update_usage(
                    &self.storage,
                    events,
                    observed_at,
                    &self.pricing.current(),
                    &report.windows,
                    report.shared_argon,
                )
                .and_then(|usage| match scan_error {
                    Some(error) => {
                        observed_windows = usage.observed_reset_windows;
                        Err(error)
                    }
                    None => Ok(usage),
                })
                .inspect_err(|_| scan_failed = true)
            },
            &mut warnings,
        );
        if scan_failed {
            // A cached open cycle could refer to a different identity or reset.
            usage.session_cycle = None;
            usage.weekly_cycle = None;
            usage.weekly_cycles.retain(|cycle| cycle.ended_at.is_some());
            retain_weekly_history(&mut usage, observed_at);
            usage.observed_reset_windows = Some(
                observed_windows
                    .unwrap_or_else(|| local_usage::current_windows(&report.windows, observed_at)),
            );
        }
        if let Some(error) = quota_error {
            if usage.daily.is_empty() && usage.weekly_cycles.is_empty() {
                return Err(ProviderError::from_display(
                    ProviderErrorKind::LocalData,
                    error,
                ));
            }
            // Local usage makes this a successful refresh. Log only the two
            // fieldless error kinds, never arbitrary snapshot warnings.
            crate::app_warn!(
                "plugin:antigravity",
                "quotas unavailable (statusline={:?}, cli={:?})",
                error.statusline,
                error.cli
            );
            warnings.push(error.to_string());
        }
        Ok(ProviderSnapshot {
            provider_id: "antigravity".into(),
            plan,
            quotas: report.windows,
            value_metrics: Vec::new(),
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage,
            warnings,
            refreshed_at: observed_at,
        })
    }
}

pub(crate) fn retain_weekly_history(usage: &mut UsageHistory, now: DateTime<Utc>) {
    usage.weekly_cycles.retain_mut(|cycle| {
        if cycle.ended_at.is_none() {
            if cycle.scheduled_reset_at > now {
                return false;
            }
            cycle.ended_at = Some(cycle.scheduled_reset_at);
        }
        let percent = cycle.usage.quota_used_percent;
        local_usage::apply_quota(&mut cycle.usage, percent);
        true
    });
}

#[derive(Debug, thiserror::Error)]
#[error(
    "Antigravity quotas unavailable. Statusline snapshot: {statusline}. Official agy CLI: {cli}."
)]
struct QuotaError {
    statusline: statusline::SnapshotError,
    cli: cli::CliError,
}

fn select_quota_source(
    statusline: Result<(Option<String>, QuotaReport), statusline::SnapshotError>,
    run_cli: impl FnOnce() -> Result<QuotaReport, cli::CliError>,
    now: impl Fn() -> DateTime<Utc>,
) -> Result<(Option<String>, QuotaReport, DateTime<Utc>), QuotaError> {
    let statusline = statusline.and_then(|(plan, mut report)| {
        let observed_at = now();
        report
            .retain_current_at(observed_at)
            .map_err(|_| statusline::SnapshotError::ExpiredWindows)?;
        Ok((plan, report, observed_at))
    });
    let statusline = match statusline {
        Ok((plan, report, observed_at)) if !report.has_expired_windows() => {
            return Ok((plan, report, observed_at));
        }
        other => other,
    };

    let cli = run_cli();
    let checked_at = now();
    let cli = cli.and_then(|mut report| {
        report
            .retain_current_at(checked_at)
            .map_err(|_| cli::CliError::ExpiredWindows)?;
        Ok(report)
    });
    let statusline_error = match statusline {
        Ok((plan, mut report, observed_at)) => {
            // Keep a still-usable snapshot unless the CLI proves one of its
            // expired pools has rolled over. Never merge windows or plans.
            if report.retain_current_at(checked_at).is_ok()
                && !cli
                    .as_ref()
                    .is_ok_and(|fresh| fresh.replaces_expired_from(&report))
            {
                return Ok((plan, report, observed_at));
            }
            statusline::SnapshotError::ExpiredWindows
        }
        Err(error) => error,
    };
    cli.map(|report| (None, report, checked_at))
        .map_err(|cli| QuotaError {
            statusline: statusline_error,
            cli,
        })
}

impl UsageProvider for AntigravityProvider {
    fn definition(&self) -> ProviderDefinition {
        definition()
    }

    fn has_local_credentials(&self) -> bool {
        statusline::is_available(&self.snapshot_path)
            || native_usage::is_available()
            || self
                .storage
                .has_usage_events("antigravity", "", 1)
                .unwrap_or(false)
            || cli::is_available(&self.tool_directory)
    }

    fn uses_snapshot_cache(&self) -> bool {
        false
    }

    fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
        let quotas = select_quota_source(
            statusline::quotas(&self.snapshot_path),
            || cli::quotas(&self.tool_directory),
            Utc::now,
        );
        self.finish_refresh(quotas, Utc::now, local_usage::collect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> chrono::DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn statusline_report(quota: &str) -> (Option<String>, QuotaReport) {
        mapper::parse_statusline(format!(r#"{{"plan_tier":"Pro","quota":{quota}}}"#).as_bytes())
            .unwrap()
    }

    fn cli_report(buckets: &str) -> QuotaReport {
        mapper::parse_cli_quota_summary(
            format!(
                r#"{{"status":"SUCCESS","num_turns":0,"conversation_id":"","command":{{
                    "name":"usage","data":{{"groups":[{{"buckets":{buckets}}}]}}
                }}}}"#
            )
            .as_bytes(),
        )
        .unwrap()
    }

    fn partly_expired_statusline() -> (Option<String>, QuotaReport) {
        statusline_report(
            r#"{
                "gemini-5h":{"remaining_fraction":0.5,"reset_time":"2026-11-30T12:00:00Z"},
                "3p-weekly":{"remaining_fraction":0.25,"reset_time":"2026-12-02T00:00:00Z"}
            }"#,
        )
    }

    #[test]
    fn fresh_partial_snapshot_wins_without_a_cli_process() {
        let statusline = statusline_report(r#"{"claude-weekly":{"remaining_fraction":0.25}}"#);
        let (plan, report, observed_at) =
            select_quota_source(Ok(statusline), || panic!("must not launch agy"), now).unwrap();
        assert_eq!(plan.as_deref(), Some("Pro"));
        assert_eq!(observed_at, now());
        assert_eq!(report.windows.len(), 1);
        assert_eq!(report.windows[0].id, "claudeWeekly");
        assert_eq!(report.windows[0].used_percent, 75.0);
    }

    #[test]
    fn same_pool_with_a_future_reset_replaces_the_whole_statusline() {
        let (plan, report, _) = select_quota_source(
            Ok(partly_expired_statusline()),
            || {
                Ok(cli_report(
                    r#"[{"id":"gemini-5h","remaining_fraction":0.75,"reset_time":"2026-11-30T17:00:00Z"}]"#,
                ))
            },
            now,
        )
        .unwrap();
        assert_eq!(plan, None);
        assert_eq!(report.windows.len(), 1);
        assert_eq!(report.windows[0].id, "geminiPro");
        assert_eq!(report.windows[0].used_percent, 25.0);
    }

    #[test]
    fn keeps_current_statusline_without_evidence_that_an_expired_pool_rolled_over() {
        for cli in [
            Err(cli::CliError::Unavailable),
            Ok(cli_report(
                r#"[{"id":"gemini-weekly","remaining_fraction":0.75,"reset_time":"2026-12-01T00:00:00Z"}]"#,
            )),
            Ok(cli_report(
                r#"[{"id":"gemini-5h","remaining_fraction":0.75}]"#,
            )),
        ] {
            let (plan, report, _) =
                select_quota_source(Ok(partly_expired_statusline()), || cli, now).unwrap();
            assert_eq!(plan.as_deref(), Some("Pro"));
            assert_eq!(report.windows.len(), 1);
            assert_eq!(report.windows[0].id, "claudeWeekly");
        }
    }

    #[test]
    fn unusable_statusline_uses_only_the_cli_report() {
        let (plan, report, observed_at) = select_quota_source(
            Err(statusline::SnapshotError::Stale),
            || {
                Ok(cli_report(
                    r#"[{"id":"gemini-weekly","remaining_fraction":0.75}]"#,
                ))
            },
            now,
        )
        .unwrap();
        assert_eq!(plan, None);
        assert_eq!(observed_at, now());
        assert_eq!(report.windows.len(), 1);
        assert_eq!(report.windows[0].id, "geminiWeekly");
        assert_eq!(report.windows[0].used_percent, 25.0);
    }

    #[test]
    fn does_not_restore_statusline_that_expires_during_cli_fallback() {
        let clock = std::cell::Cell::new(now());
        let error = select_quota_source(
            Ok(partly_expired_statusline()),
            || {
                clock.set("2026-12-02T00:00:00Z".parse().unwrap());
                Ok(cli_report(
                    r#"[{"id":"gemini-weekly","remaining_fraction":0.75,"reset_time":"2026-12-02T00:00:00Z"}]"#,
                ))
            },
            || clock.get(),
        )
        .unwrap_err();
        assert!(matches!(
            error.statusline,
            statusline::SnapshotError::ExpiredWindows
        ));
        assert!(matches!(error.cli, cli::CliError::ExpiredWindows));
    }

    #[test]
    fn scan_failure_still_commits_both_weekly_boundaries_and_gap_for_replay() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let open = || {
            AntigravityProvider::new(
                home.join("statusline.json"),
                home.join("tools"),
                Arc::new(Storage::open(&home.join("usage.db")).unwrap()),
                Arc::new(PricingStore::new_without_refresh_for_test(home.join("pricing")).unwrap()),
            )
        };
        let report = |at, remaining| {
            let (plan, quotas) = statusline_report(&serde_json::json!({
                "gemini-weekly":{"remaining_fraction":remaining,"reset_time":"2026-12-02T12:00:00Z"},
                "3p-weekly":{"remaining_fraction":remaining,"reset_time":"2026-12-02T12:00:00Z"}
            }).to_string());
            Ok((plan, quotas, at))
        };
        let fail = |_: &Storage| Err(serde_json::from_str::<u8>("bad").unwrap_err().into());
        let split = now();
        let after = split + chrono::Duration::minutes(20);
        let provider = open();
        provider
            .finish_refresh(report(split, 0.3), now, fail)
            .unwrap();
        let failed = provider
            .finish_refresh(report(after, 0.8), now, fail)
            .unwrap();
        assert!(failed.usage.weekly_cycle.is_none());
        assert!(failed.usage.observed_reset_windows.unwrap().weekly);
        assert!(!failed.warnings.is_empty());
        drop(provider);

        let provider = open();
        let history = provider.storage.load_antigravity_quota_history().unwrap();
        assert_eq!(history.len(), 4);
        for id in ["geminiWeekly", "claudeWeekly"] {
            let mut rows = history.iter().filter(|row| row.quota_id == id);
            assert_eq!(rows.next().unwrap().started_at, split);
            let old = rows.next().unwrap();
            assert_eq!(old.ended_at, Some(split));
            assert_eq!(old.last_observed_at, split);
            assert_eq!(old.last_observed_used_percent, 70.0);
        }
        let stored = provider
            .storage
            .load_reset_cycles("antigravity", "", "geminiWeekly")
            .unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].cycle.started_at, split);
        assert_eq!(stored[0].recovery.uncertain_until, Some(after));
        assert_eq!(stored[1].cycle.ended_at, Some(split));
        let path = home.join(".gemini/antigravity/brain/deadbeef-abcd-1234-abcd-000000000001/.system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let line = |step, minutes, tokens| {
            serde_json::json!({
                "type":"PLANNER_RESPONSE","status":"DONE","step_index":step,
                "created_at":split + chrono::Duration::minutes(minutes),"model":"gemini-4-neon",
                "input_tokens":tokens,"cache_read_tokens":0,"output_tokens":0
            })
            .to_string()
        };
        std::fs::write(path, [line(1, -1, 100), line(2, 5, 200)].join("\n")).unwrap();
        // A legacy usage row can lose its percent. The matching quota receipt
        // at exactly the excluded right endpoint still covers the old usage.
        let mut archived = stored.into_iter().next_back().unwrap();
        archived.cycle.usage.quota_used_percent = None;
        provider
            .storage
            .save_reset_cycles("antigravity", "", "geminiWeekly", &[archived])
            .unwrap();
        let replay = provider
            .finish_refresh(
                report(after + chrono::Duration::minutes(1), 0.75),
                now,
                |storage| {
                    Ok(local_usage::Observations {
                        native: native_usage::scan_home(storage, Some(&home))?,
                        ..Default::default()
                    })
                },
            )
            .unwrap();
        let rows = replay.usage.weekly_cycles;
        assert_eq!(rows[0].usage.tokens, 200);
        assert!(!rows[0].usage.estimate_complete);
        assert_eq!(rows[0].usage.quota_used_percent, Some(25.0));
        assert!(rows[0].usage.reference_limit_usd.is_some());
        assert_eq!(rows[1].usage.tokens, 100);
        assert_eq!(rows[1].usage.quota_used_percent, Some(70.0));
    }

    #[test]
    fn dual_failure_reports_both_sources_without_a_report() {
        let error = select_quota_source(
            Err(statusline::SnapshotError::Stale),
            || Err(cli::CliError::Unavailable),
            now,
        )
        .unwrap_err();
        assert!(matches!(error.statusline, statusline::SnapshotError::Stale));
        assert!(matches!(error.cli, cli::CliError::Unavailable));
        let message = error.to_string();
        assert!(message.contains("Statusline snapshot:"));
        assert!(message.contains("Official agy CLI:"));
    }

    #[test]
    fn enabled_refresh_keeps_local_facts_but_never_restores_missing_quota_or_plan() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let storage = Arc::new(Storage::open(&home.join("usage.db")).unwrap());
        let provider = AntigravityProvider::new(
            home.join("statusline.json"),
            home.join("tools"),
            storage.clone(),
            Arc::new(PricingStore::new_without_refresh_for_test(home.join("pricing")).unwrap()),
        );
        let pi = home.join("pi");
        let collect = |storage: &Storage| {
            let (pi, incomplete) = crate::providers::pi_usage::antigravity_events_in(storage, &pi)?;
            Ok(local_usage::Observations {
                native: native_usage::scan_home(storage, Some(&home))?,
                pi,
                incomplete,
            })
        };
        let unavailable = || {
            select_quota_source(
                Err(statusline::SnapshotError::Stale),
                || Err(cli::CliError::Unavailable),
                now,
            )
        };
        let error = provider
            .finish_refresh(unavailable(), now, collect)
            .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::LocalData);
        let path = home.join(".gemini/antigravity/brain/deadbeef-abcd-1234-abcd-000000000001/.system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::json!({
                "type":"PLANNER_RESPONSE", "status":"DONE", "step_index":1,
                "created_at":now(), "model":"gemini-4-carbon",
                "input_tokens":100, "cache_read_tokens":50, "output_tokens":20
            })
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(&pi).unwrap();
        let pi_path = pi.join("session.jsonl");
        std::fs::write(&pi_path, serde_json::json!({
            "type":"message","id":"synthetic-request","timestamp":now(),
            "message":{"role":"assistant","provider":"google-antigravity","model":"gemini-4-neon",
                "usage":{"input":10,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":10,
                         "cost":{"total":999}}}
        }).to_string()).unwrap();
        let live = select_quota_source(
            Ok(statusline_report(
                r#"{
            "gemini-5h":{"remaining_fraction":0.5,"reset_time":"2026-11-30T13:00:00Z"},
            "gemini-weekly":{"remaining_fraction":0.75,"reset_time":"2026-12-02T12:00:00Z"}
        }"#,
            )),
            || panic!("current statusline must win"),
            now,
        );
        let prior = provider.finish_refresh(live, now, collect).unwrap();
        assert_eq!(prior.plan.as_deref(), Some("Pro"));
        let week = prior.usage.weekly_cycle.as_ref().unwrap();
        assert_eq!(week.tokens, 180);
        assert!((week.estimated_cost_usd.unwrap() - 0.000435).abs() < 1e-12);
        assert!((week.estimated_limit_usd.unwrap() - 0.00174).abs() < 1e-12);
        storage.save_snapshot(&prior).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(pi_path).unwrap();
        let partial = provider
            .finish_refresh(unavailable(), now, collect)
            .unwrap();
        assert!(partial.quotas.is_empty() && partial.plan.is_none());
        assert!(partial
            .warnings
            .iter()
            .any(|warning| warning.contains("Official agy CLI")));
        assert_eq!(partial.usage.today.unwrap().tokens, 180);
        assert!(partial.usage.weekly_cycle.is_none() && partial.usage.session_cycle.is_none());
        assert!(partial.usage.weekly_cycles.is_empty());
        let cached = provider
            .finish_refresh(unavailable(), now, |_| {
                Err(serde_json::from_str::<u8>("bad").unwrap_err().into())
            })
            .unwrap();
        assert!(cached.quotas.is_empty() && cached.plan.is_none());
        assert!(cached.usage.weekly_cycle.is_none() && cached.usage.session_cycle.is_none());
        assert!(cached.usage.weekly_cycles.is_empty());
        assert!(!cached.usage.observed_reset_windows.unwrap().weekly);
    }
}
