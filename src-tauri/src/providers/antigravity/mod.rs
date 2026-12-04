mod cli;
mod mapper;
mod statusline;

use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::{
    models::{
        MetricDefinition, MetricSection, ProviderDefinition, ProviderErrorKind, ProviderSnapshot,
        UsageHistory,
    },
    providers::{ProviderError, UsageProvider},
};

pub(crate) use mapper::observe_weekly_quotas;
use mapper::QuotaReport;

pub(crate) fn definition() -> ProviderDefinition {
    ProviderDefinition {
        id: "antigravity".into(),
        display_name: "Antigravity".into(),
        short_name: "A".into(),
        fallback_enabled: false,
        local_usage_source_note: None,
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
            .with_quota_reset(),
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
            .with_quota_reset(),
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
            .with_quota_reset(),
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
            .with_quota_reset(),
        ],
    }
}

pub struct AntigravityProvider {
    snapshot_path: PathBuf,
    tool_directory: PathBuf,
}

impl AntigravityProvider {
    pub fn new(snapshot_path: PathBuf, tool_directory: PathBuf) -> Self {
        Self {
            snapshot_path,
            tool_directory,
        }
    }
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
        statusline::is_available(&self.snapshot_path) || cli::is_available(&self.tool_directory)
    }

    fn uses_snapshot_cache(&self) -> bool {
        false
    }

    fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
        let (plan, report, observed_at) = select_quota_source(
            statusline::quotas(&self.snapshot_path),
            || cli::quotas(&self.tool_directory),
            Utc::now,
        )
        .map_err(|error| ProviderError::from_display(ProviderErrorKind::LocalData, error))?;
        Ok(ProviderSnapshot {
            provider_id: "antigravity".into(),
            plan,
            quotas: report.windows,
            value_metrics: Vec::new(),
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage: UsageHistory::default(),
            warnings: Vec::new(),
            refreshed_at: observed_at,
        })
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
}
