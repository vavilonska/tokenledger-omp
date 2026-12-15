use chrono::{DateTime, Duration, Utc};

use crate::{
    models::{ProviderSnapshot, QuotaWindow, ValueMetric},
    policy::REFRESH_INTERVAL,
    providers::{CacheIdentity, ProviderRefresh},
    storage::ClaudeRateLimit,
};

use super::{rate_limit_notice, ClaudeProvider};

const BACKOFF_MINUTES: [i64; 5] = [5, 10, 20, 40, 60];

#[derive(Default)]
pub(super) struct LiveUsageState {
    key: String,
    pub(super) published: bool,
    limit: Option<ClaudeRateLimit>,
    last_good: Option<SavedLimits>,
}

// The local ledger is independent of the remote read. Never restore its old totals or warnings.
struct SavedLimits {
    plan: Option<String>,
    quotas: Vec<QuotaWindow>,
    values: Vec<ValueMetric>,
    refreshed_at: DateTime<Utc>,
}

impl LiveUsageState {
    #[cfg(test)]
    pub(super) fn expire_limit_for_test(&mut self, deadline: DateTime<Utc>) {
        self.limit.as_mut().unwrap().retry_at = deadline;
    }

    pub(super) fn published_for(&self, key: &str) -> bool {
        self.published && self.key == key
    }

    pub(super) fn bind(&mut self, provider: &ClaudeProvider, key: String) {
        if self.key == key {
            return;
        }
        let limit = provider.account_identity.as_ref().and_then(|_| {
            provider
                .storage
                .load_claude_rate_limit(&key)
                .unwrap_or_else(|_| {
                    crate::app_warn!("cache", "Claude retry time could not be read");
                    None
                })
        });
        *self = Self {
            key,
            limit,
            ..Self::default()
        };
    }

    pub(super) fn identity<'a>(&'a self, provider: &ClaudeProvider) -> CacheIdentity<'a> {
        if provider.account_identity.is_some() {
            CacheIdentity::Resolved(&self.key)
        } else {
            CacheIdentity::Unavailable
        }
    }

    pub(super) fn record_limit(
        &mut self,
        provider: &ClaudeProvider,
        now: DateTime<Utc>,
        retry_after: Option<u64>,
    ) -> DateTime<Utc> {
        let limit = next_rate_limit(now, retry_after, self.limit);
        self.limit = Some(limit);
        if provider.account_identity.is_some()
            && provider
                .storage
                .save_claude_rate_limit(&self.key, limit)
                .is_err()
        {
            crate::app_warn!("cache", "Claude retry time could not be saved");
        }
        limit.retry_at
    }

    pub(super) fn accept(&mut self, provider: &ClaudeProvider, refresh: &ProviderRefresh) {
        if refresh.cache_identity.as_deref() != Some(self.key.as_str()) {
            return;
        }
        self.published = true;
        if refresh.paused_until.is_some() {
            return;
        }
        let snapshot = &refresh.snapshot;
        let had_limit = self.limit.take().is_some();
        if provider.account_identity.is_none() {
            return;
        }
        if had_limit
            && provider
                .storage
                .clear_expired_claude_rate_limit(&self.key, snapshot.refreshed_at)
                .is_err()
        {
            crate::app_warn!("cache", "Claude retry time could not be cleared");
        }
        self.last_good = Some(SavedLimits {
            plan: snapshot.plan.clone(),
            quotas: snapshot.quotas.clone(),
            values: snapshot.value_metrics.clone(),
            refreshed_at: snapshot.refreshed_at,
        });
    }

    fn load_saved(&mut self, provider: &ClaudeProvider) {
        if self.last_good.is_some() || provider.account_identity.is_none() {
            return;
        }
        self.last_good = provider
            .storage
            .load_snapshot_for_identity(provider.provider_id(), CacheIdentity::Resolved(&self.key))
            .unwrap_or_else(|_| {
                crate::app_warn!("cache", "Claude saved limits could not be read");
                None
            })
            .filter(|snapshot| {
                snapshot.provider_id == provider.provider_id() && snapshot.notices.is_empty()
            })
            .map(|snapshot| SavedLimits {
                plan: snapshot.plan,
                quotas: snapshot.quotas,
                values: snapshot.value_metrics,
                refreshed_at: snapshot.refreshed_at,
            });
    }

    // An expired wait still carries the consecutive-limit count and must trigger a live attempt.
    pub(super) fn cached_until(
        &mut self,
        provider: &ClaudeProvider,
        now: DateTime<Utc>,
        force: bool,
    ) -> Option<DateTime<Utc>> {
        if let Some(limit) = self.limit {
            return (limit.retry_at > now).then_some(limit.retry_at);
        }
        if force {
            return None;
        }
        self.load_saved(provider);
        let saved = self.last_good.as_ref()?;
        if saved.refreshed_at > now || (saved.quotas.is_empty() && saved.values.is_empty()) {
            return None;
        }
        let due = saved
            .refreshed_at
            .checked_add_signed(Duration::from_std(REFRESH_INTERVAL).ok()?)?;
        let due = saved
            .quotas
            .iter()
            .filter_map(|quota| quota.resets_at)
            .min()
            .map_or(due, |reset| due.min(reset));
        (due > now).then_some(due)
    }

    pub(super) fn cached_refresh(
        &mut self,
        provider: &ClaudeProvider,
        mut local: ProviderSnapshot,
        deadline: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> ProviderRefresh {
        self.load_saved(provider);
        if let Some(saved) = &self.last_good {
            local.quotas.extend(
                saved
                    .quotas
                    .iter()
                    .filter(|quota| quota.resets_at.is_none_or(|reset| reset > now))
                    .cloned(),
            );
            local.value_metrics.clone_from(&saved.values);
            if has_limits(&local) {
                local.plan.clone_from(&saved.plan);
                local.refreshed_at = saved.refreshed_at;
            }
        }
        if self.limit.is_some() {
            local.notices.push(rate_limit_notice(
                retry_seconds(deadline, now),
                has_limits(&local),
            ));
        }
        self.result(local, Some(deadline))
    }

    pub(super) fn result(
        &self,
        snapshot: ProviderSnapshot,
        paused_until: Option<DateTime<Utc>>,
    ) -> ProviderRefresh {
        ProviderRefresh {
            snapshot,
            paused_until,
            // Also binds an in-memory-only pause to its worker. Persistence is separately
            // gated by the stable account and by the absence of a pause deadline.
            cache_identity: Some(self.key.clone()),
            account: None,
            reset_credit_subject: None,
        }
    }
}

fn has_limits(snapshot: &ProviderSnapshot) -> bool {
    !snapshot.quotas.is_empty() || !snapshot.value_metrics.is_empty()
}

fn retry_seconds(deadline: DateTime<Utc>, now: DateTime<Utc>) -> u64 {
    ((deadline - now).num_milliseconds().max(0) as u64).div_ceil(1000)
}

/// Re-evaluate expiry and the pause notice even if no new request is due yet.
pub(crate) fn update_cached_view(
    snapshot: &mut ProviderSnapshot,
    deadline: DateTime<Utc>,
    now: DateTime<Utc>,
) -> bool {
    snapshot
        .quotas
        .retain(|quota| quota.resets_at.is_none_or(|reset| reset > now));
    let retained = has_limits(snapshot);
    if let Some(notice) = snapshot
        .notices
        .iter_mut()
        .find(|notice| notice.id == "rateLimited")
    {
        *notice = rate_limit_notice(retry_seconds(deadline, now), retained);
        retained
    } else {
        now - snapshot.refreshed_at >= crate::policy::STALE_AFTER
    }
}

pub(super) fn next_rate_limit(
    now: DateTime<Utc>,
    retry_after: Option<u64>,
    previous: Option<ClaudeRateLimit>,
) -> ClaudeRateLimit {
    let index = previous
        .map_or(0, |limit| usize::from(limit.consecutive_limits))
        .min(BACKOFF_MINUTES.len() - 1);
    let minimum = now + Duration::minutes(BACKOFF_MINUTES[index]);
    let retry_at = retry_after
        .and_then(|seconds| i64::try_from(seconds).ok())
        .and_then(Duration::try_seconds)
        .and_then(|delay| now.checked_add_signed(delay))
        .map_or(minimum, |server| server.max(minimum));
    ClaudeRateLimit {
        retry_at,
        consecutive_limits: (index + 1) as u8,
    }
}
