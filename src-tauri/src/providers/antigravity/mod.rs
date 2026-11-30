mod cli;
mod mapper;
mod statusline;

use std::path::PathBuf;

use chrono::Utc;

use crate::{
    models::{
        MetricDefinition, MetricSection, ProviderDefinition, ProviderErrorKind, ProviderSnapshot,
        QuotaWindow, UsageHistory,
    },
    providers::{ProviderError, UsageProvider},
};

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
            ),
            MetricDefinition::quota(
                "antigravity.geminiWeekly",
                "Weekly",
                "geminiWeekly",
                false,
                true,
                MetricSection::AlwaysVisible,
                true,
                "W",
            ),
            MetricDefinition::quota(
                "antigravity.claude",
                "Claude",
                "claude",
                true,
                true,
                MetricSection::OnDemand,
                false,
                "C",
            ),
            MetricDefinition::quota(
                "antigravity.claudeWeekly",
                "Claude Weekly",
                "claudeWeekly",
                false,
                true,
                MetricSection::OnDemand,
                false,
                "CW",
            ),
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

type QuotaReport = (Option<String>, Vec<QuotaWindow>);

fn select_quota_source(
    statusline: Result<QuotaReport, statusline::SnapshotError>,
    run_cli: impl FnOnce() -> Result<Vec<QuotaWindow>, cli::CliError>,
) -> Result<QuotaReport, QuotaError> {
    // Even a partial report represents one source. Never fill its missing
    // windows or plan with a report that may belong to another account.
    statusline.or_else(|statusline| {
        run_cli()
            .map(|windows| (None, windows))
            .map_err(|cli| QuotaError { statusline, cli })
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
        let (plan, quotas) =
            select_quota_source(statusline::quotas(&self.snapshot_path, Utc::now()), || {
                cli::quotas(&self.tool_directory)
            })
            .map_err(|error| ProviderError::from_display(ProviderErrorKind::LocalData, error))?;
        Ok(ProviderSnapshot {
            provider_id: "antigravity".into(),
            plan,
            quotas,
            value_metrics: Vec::new(),
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage: UsageHistory::default(),
            warnings: Vec::new(),
            refreshed_at: Utc::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> chrono::DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn partial_valid_statusline_wins_without_a_cli_process() {
        let statusline = mapper::parse_statusline(
            br#"{"plan_tier":"Pro","quota":{
                "gemini-5h":{"remaining_fraction":0.5,"reset_time":"2026-11-30T12:00:00Z"},
                "claude-weekly":{"remaining_fraction":0.25}
            }}"#,
            now(),
        )
        .unwrap();
        let (plan, windows) =
            select_quota_source(Ok(statusline), || panic!("must not launch agy")).unwrap();
        assert_eq!(plan.as_deref(), Some("Pro"));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "claudeWeekly");
        assert_eq!(windows[0].used_percent, 75.0);
    }

    #[test]
    fn invalid_snapshot_uses_only_the_cli_report() {
        let (plan, windows) = select_quota_source(Err(statusline::SnapshotError::Stale), || {
            Ok(mapper::parse_cli_quota_summary(
                br#"{"status":"SUCCESS","num_turns":0,"conversation_id":"","command":{
                    "name":"usage","data":{"groups":[{"buckets":[
                        {"id":"gemini-weekly","remaining_fraction":0.75}
                    ]}]}
                }}"#,
                now(),
            )
            .unwrap())
        })
        .unwrap();
        assert_eq!(plan, None);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "geminiWeekly");
        assert_eq!(windows[0].used_percent, 25.0);
    }

    #[test]
    fn dual_failure_reports_both_sources_without_a_report() {
        let error = select_quota_source(Err(statusline::SnapshotError::Stale), || {
            Err(cli::CliError::Unavailable)
        })
        .unwrap_err();
        assert!(matches!(error.statusline, statusline::SnapshotError::Stale));
        assert!(matches!(error.cli, cli::CliError::Unavailable));
        let message = error.to_string();
        assert!(message.contains("Statusline snapshot:"));
        assert!(message.contains("Official agy CLI:"));
    }
}
