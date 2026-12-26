use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};

use crate::{
    models::{
        MetricSource, ProviderDefinition, ProviderErrorKind, ProviderSnapshot, ProviderViewState,
        SnapshotSource, UsagePeriodSelection, WeeklyQuotaCycle,
    },
    policy::{
        FAILURE_RETRY_BACKOFF, LOW_CODEX_WEEKLY_REFRESH_INTERVAL, REFRESH_INTERVAL, STALE_AFTER,
    },
    providers::{
        antigravity::retain_weekly_history, claude, codex::ResetCreditSubject, ProviderError,
        ProviderRefresh, ProviderRegistry,
    },
    settings::SettingsService,
    storage::Storage,
};

// Cursor can make several bounded requests in sequence; allow its full healthy network budget
// before quarantining the synchronous provider worker.
const PROVIDER_REFRESH_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageViewState {
    pub providers: BTreeMap<String, ProviderViewState>,
    pub last_full_refresh_at: Option<chrono::DateTime<Utc>>,
    /// Earliest eligible enabled provider's background deadline; absent when none is scheduled.
    pub next_refresh_at: Option<chrono::DateTime<Utc>>,
}

pub struct ProviderService {
    registry: Arc<ProviderRegistry>,
    storage: Arc<Storage>,
    states: RwLock<BTreeMap<String, ProviderViewState>>,
    reset_credit_generation: AtomicU64,
    refresh_flights: HashMap<String, Arc<RefreshFlight>>,
    last_live_refresh: Mutex<HashMap<String, Instant>>,
    antigravity_quota_cycles: Mutex<Vec<WeeklyQuotaCycle>>,
    last_failed_refresh: Mutex<HashMap<String, Instant>>,
    last_full_refresh_at: RwLock<Option<chrono::DateTime<Utc>>>,
    refresh_schedule_changed: tokio::sync::watch::Sender<()>,
    refresh_timeout: Duration,
    settings: Option<Arc<SettingsService>>,
}

impl ProviderService {
    #[cfg(test)]
    pub fn new(registry: Arc<ProviderRegistry>, storage: Arc<Storage>) -> Self {
        Self::with_refresh_timeout_and_settings(registry, storage, PROVIDER_REFRESH_TIMEOUT, None)
    }

    pub fn new_with_settings(
        registry: Arc<ProviderRegistry>,
        storage: Arc<Storage>,
        settings: Arc<SettingsService>,
    ) -> Self {
        Self::with_refresh_timeout_and_settings(
            registry,
            storage,
            PROVIDER_REFRESH_TIMEOUT,
            Some(settings),
        )
    }

    #[cfg(test)]
    pub(crate) fn with_refresh_timeout(
        registry: Arc<ProviderRegistry>,
        storage: Arc<Storage>,
        refresh_timeout: Duration,
    ) -> Self {
        Self::with_refresh_timeout_and_settings(registry, storage, refresh_timeout, None)
    }

    fn with_refresh_timeout_and_settings(
        registry: Arc<ProviderRegistry>,
        storage: Arc<Storage>,
        refresh_timeout: Duration,
        settings: Option<Arc<SettingsService>>,
    ) -> Self {
        let mut states = BTreeMap::new();
        let mut refresh_flights = HashMap::new();
        for definition in &registry.catalog().providers {
            let id = definition.id.clone();
            let state = if let Some(provider) = registry
                .runtime(&id)
                .filter(|provider| provider.uses_snapshot_cache())
            {
                match storage.load_snapshot_for_identity(&id, provider.cache_identity()) {
                    Ok(Some(snapshot)) => {
                        crate::app_debug!("cache", "loaded cached snapshot for {id}");
                        ProviderViewState::from_cache(snapshot)
                    }
                    Ok(None) => ProviderViewState::default(),
                    Err(error) => {
                        crate::app_warn!(
                            "cache",
                            "cached snapshot for {id} could not be loaded: {error}"
                        );
                        ProviderViewState::default()
                    }
                }
            } else {
                ProviderViewState::default()
            };
            states.insert(id.clone(), state);
            refresh_flights.insert(id, Arc::new(RefreshFlight::new()));
        }
        let (refresh_schedule_changed, _) = tokio::sync::watch::channel(());
        let antigravity_quota_cycles = if states.contains_key("antigravity") {
            storage
                .load_antigravity_quota_history()
                .unwrap_or_else(|error| {
                    crate::app_warn!(
                        "cache",
                        "Antigravity quota history could not be loaded: {error}"
                    );
                    Vec::new()
                })
        } else {
            Vec::new()
        };
        Self {
            registry,
            storage,
            states: RwLock::new(states),
            reset_credit_generation: AtomicU64::new(1),
            refresh_flights,
            last_live_refresh: Mutex::new(HashMap::new()),
            last_failed_refresh: Mutex::new(HashMap::new()),
            antigravity_quota_cycles: Mutex::new(antigravity_quota_cycles),
            last_full_refresh_at: RwLock::new(None),
            refresh_schedule_changed,
            refresh_timeout,
            settings,
        }
    }

    pub fn state(&self) -> UsageViewState {
        self.state_at(Utc::now())
    }

    fn state_at(&self, now: DateTime<Utc>) -> UsageViewState {
        let mut providers = self
            .states
            .read()
            .map(|value| value.clone())
            .unwrap_or_default();
        for (provider_id, state) in &mut providers {
            self.update_snapshot_view(provider_id, state, now);
        }
        let last_full_refresh_at = self
            .last_full_refresh_at
            .read()
            .ok()
            .and_then(|value| value.to_owned());
        let enabled_provider_ids = self
            .settings
            .as_ref()
            .map(|settings| settings.enabled_provider_ids())
            .unwrap_or_else(|| providers.keys().cloned().collect());
        let next_refresh_at = self
            .next_refresh_delay_at(&enabled_provider_ids, now)
            .and_then(|delay| chrono::Duration::from_std(delay).ok())
            .map(|delay| now + delay);
        UsageViewState {
            providers,
            last_full_refresh_at,
            next_refresh_at,
        }
    }

    pub async fn refresh(self: &Arc<Self>, provider_id: &str, force: bool) -> ProviderViewState {
        let Some(provider) = self.registry.runtime(provider_id) else {
            crate::app_error!(
                "refresh",
                "refresh requested for unknown provider {provider_id}"
            );
            return ProviderViewState {
                error: Some("Unknown provider.".into()),
                error_kind: Some(ProviderErrorKind::Internal),
                ..ProviderViewState::default()
            };
        };
        let Some(flight) = self.refresh_flights.get(provider_id).cloned() else {
            return self.provider_state(provider_id);
        };
        let mut completed = flight.completed_tx.subscribe();
        let (target_generation, start_runner) = {
            let Ok(mut flight_state) = flight.state.lock() else {
                crate::app_error!(
                    "refresh",
                    "refresh coordination unavailable for {provider_id}"
                );
                return ProviderViewState {
                    error: Some("Provider refresh is temporarily unavailable.".into()),
                    error_kind: Some(ProviderErrorKind::Internal),
                    ..self.provider_state(provider_id)
                };
            };
            // Check freshness under the flight lock: another due request may
            // have completed just before this caller acquired it.
            let paused = !force
                && self.states.read().is_ok_and(|states| {
                    states
                        .get(provider_id)
                        .is_some_and(|state| state.paused_until.is_some())
                });
            if !force && !paused && self.is_fresh_this_session(provider_id) {
                drop(flight_state);
                crate::app_debug!("refresh", "cache hit {provider_id}");
                return self.provider_state(provider_id);
            }
            if !force && !paused && self.is_in_failure_backoff(provider_id) {
                drop(flight_state);
                crate::app_debug!(
                    "refresh",
                    "backoff skip {provider_id} (failed <{}s ago)",
                    FAILURE_RETRY_BACKOFF.as_secs()
                );
                return self.provider_state(provider_id);
            }
            if !flight_state.runner_active {
                let generation = flight_state.completed_generation.saturating_add(1);
                flight_state.runner_active = true;
                flight_state.attempt_generation = Some(generation);
                flight_state.requested_generation = generation;
                (generation, true)
            } else if flight_state.attempt_generation.is_none() {
                crate::app_debug!(
                    "refresh",
                    "timed-out refresh worker is still draining for {provider_id}"
                );
                drop(flight_state);
                return self.provider_state(provider_id);
            } else if force && !provider.joins_active_refresh() {
                let generation = flight_state
                    .attempt_generation
                    .expect("active refresh generation must exist")
                    .saturating_add(1);
                flight_state.requested_generation =
                    flight_state.requested_generation.max(generation);
                crate::app_debug!("refresh", "queued forced follow-up for {provider_id}");
                (flight_state.requested_generation, false)
            } else {
                (
                    flight_state
                        .attempt_generation
                        .expect("active refresh generation must exist"),
                    false,
                )
            }
        };

        if start_runner {
            let service = self.clone();
            let provider_id = provider_id.to_owned();
            let runner_flight = flight.clone();
            tauri::async_runtime::spawn(async move {
                service
                    .run_refresh_flight(provider_id, runner_flight, force)
                    .await;
            });
        }

        while *completed.borrow_and_update() < target_generation {
            if completed.changed().await.is_err() {
                break;
            }
        }
        self.provider_state(provider_id)
    }

    async fn run_refresh_flight(
        self: Arc<Self>,
        provider_id: String,
        flight: Arc<RefreshFlight>,
        initial_force: bool,
    ) {
        let Some(provider) = self.registry.runtime(&provider_id) else {
            return;
        };
        let mut force = initial_force;
        loop {
            let generation = flight
                .state
                .lock()
                .ok()
                .and_then(|state| state.attempt_generation)
                .unwrap_or_default();
            let started = Instant::now();
            let tag = format!("plugin:{provider_id}");
            crate::app_info!(&tag, "refresh start (force={force})");
            let mut verify_pause = false;
            let attempt_at = Utc::now();
            self.update_state(&provider_id, |state| {
                // An expired pause can still carry a failed retry. Both wait windows require
                // the same worker-side login check before returning the previous view.
                verify_pause = !force
                    && state.paused_until.is_some_and(|until| {
                        until > attempt_at || self.is_in_failure_backoff(&provider_id)
                    });
                state.refreshing = true;
                if !verify_pause {
                    state.error = None;
                    state.error_kind = None;
                    state.last_attempt_at = Some(attempt_at);
                }
            });
            let worker_provider = provider.clone();
            let mut worker = tauri::async_runtime::spawn_blocking(move || {
                if verify_pause && worker_provider.can_reuse_paused_view() {
                    return None;
                }
                Some(if force {
                    worker_provider.refresh_for_service()
                } else {
                    worker_provider.refresh_when_due()
                })
            });
            let mut late_worker = None;
            let refresh_result = match tokio::time::timeout(self.refresh_timeout, &mut worker).await
            {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => {
                    crate::app_error!(&tag, "refresh worker stopped unexpectedly");
                    Some(Err(ProviderError::new(
                        ProviderErrorKind::Internal,
                        "Provider refresh stopped unexpectedly.",
                    )))
                }
                Err(_) => {
                    crate::app_warn!(
                        &tag,
                        "refresh timed out after {}ms; late result will be discarded",
                        self.refresh_timeout.as_millis()
                    );
                    late_worker = Some(worker);
                    Some(Err(ProviderError::new(
                        ProviderErrorKind::Network,
                        "Provider refresh timed out.",
                    )))
                }
            };
            if let Some(refresh_result) = refresh_result {
                if verify_pause {
                    self.update_state(&provider_id, |state| {
                        state.last_attempt_at = Some(attempt_at)
                    });
                }
                let refresh_result = refresh_result.and_then(|mut refresh| {
                    refresh.snapshot =
                        validate_snapshot(&self.registry, &provider_id, refresh.snapshot)?;
                    Ok(refresh)
                });
                let refresh_result = refresh_result.map_err(|error| {
                    // An interrupted or invalid worker cannot attest that the previous view
                    // still belongs to this login.
                    if (late_worker.is_some() || error.kind() == ProviderErrorKind::Internal)
                        && provider.cache_identity() == crate::providers::CacheIdentity::Unavailable
                    {
                        error.without_snapshot()
                    } else {
                        error
                    }
                });
                match &refresh_result {
                    Ok(_) => {
                        crate::app_info!(&tag, "refresh end ({}ms)", started.elapsed().as_millis())
                    }
                    Err(error) => crate::app_warn!(
                        &tag,
                        "refresh failed ({}ms, kind={:?}): {error}",
                        started.elapsed().as_millis(),
                        error.kind()
                    ),
                }
                let state = self.apply_refresh_result(
                    &provider_id,
                    provider.uses_snapshot_cache(),
                    refresh_result,
                );
                if state.error.is_none() {
                    if state.source == SnapshotSource::Live {
                        if let Ok(mut last) = self.last_live_refresh.lock() {
                            last.insert(provider_id.clone(), Instant::now());
                        }
                    }
                    if let Ok(mut failures) = self.last_failed_refresh.lock() {
                        failures.remove(&provider_id);
                    }
                } else if let Ok(mut failures) = self.last_failed_refresh.lock() {
                    failures.insert(provider_id.clone(), Instant::now());
                }
            } else {
                self.update_state(&provider_id, |state| state.refreshing = false);
            }
            self.refresh_schedule_changed.send_replace(());

            let run_follow_up = if let Some(worker) = late_worker {
                let completed_generation = if let Ok(mut flight_state) = flight.state.lock() {
                    let completed = flight_state.requested_generation.max(generation);
                    flight_state.completed_generation = completed;
                    flight_state.attempt_generation = None;
                    completed
                } else {
                    generation.saturating_add(1)
                };
                flight.completed_tx.send_replace(completed_generation);

                match worker.await {
                    Ok(_) => crate::app_debug!(
                        &tag,
                        "timed-out refresh worker finished; discarded late result"
                    ),
                    Err(_) => crate::app_debug!(
                        &tag,
                        "timed-out refresh worker stopped; discarded late failure"
                    ),
                }

                if let Ok(mut flight_state) = flight.state.lock() {
                    flight_state.runner_active = false;
                    flight_state.requested_generation = flight_state.completed_generation;
                }
                self.refresh_schedule_changed.send_replace(());
                false
            } else {
                let run_follow_up = if let Ok(mut flight_state) = flight.state.lock() {
                    settle_completed_generation(&mut flight_state, generation)
                } else {
                    false
                };
                flight.completed_tx.send_replace(generation);
                run_follow_up
            };
            if !run_follow_up {
                return;
            }
            force = true;
        }
    }

    #[cfg(test)]
    async fn refresh_enabled(
        self: &Arc<Self>,
        provider_ids: &[String],
        force: bool,
    ) -> UsageViewState {
        self.refresh_enabled_with_progress(provider_ids, force, |_| {})
            .await
    }

    pub async fn refresh_enabled_with_progress<F>(
        self: &Arc<Self>,
        provider_ids: &[String],
        force: bool,
        mut on_progress: F,
    ) -> UsageViewState
    where
        F: FnMut(&UsageViewState) + Send,
    {
        let started = Instant::now();
        crate::app_info!(
            "refresh",
            "batch start ({} providers, force={force})",
            provider_ids.len()
        );
        let (completed_tx, mut completed_rx) = tokio::sync::mpsc::unbounded_channel();
        for provider_id in provider_ids {
            let service = self.clone();
            let provider_id = provider_id.clone();
            let completed_tx = completed_tx.clone();
            tauri::async_runtime::spawn(async move {
                let state = service.refresh(&provider_id, force).await;
                let _ = completed_tx.send(state);
            });
        }
        drop(completed_tx);

        let mut succeeded = 0;
        let mut failed = 0;
        let mut completed = 0;
        while let Some(state) = completed_rx.recv().await {
            completed += 1;
            if state.error.is_none() {
                succeeded += 1;
            } else {
                failed += 1;
            }
            let current = self.state();
            on_progress(&current);
        }
        failed += provider_ids.len().saturating_sub(completed);
        crate::app_info!(
            "refresh",
            "batch end ({}ms, {succeeded} ok / {failed} failed)",
            started.elapsed().as_millis()
        );
        self.state()
    }

    #[cfg(test)]
    async fn refresh_all(self: &Arc<Self>, provider_ids: &[String], force: bool) -> UsageViewState {
        self.refresh_all_with_progress(provider_ids, force, |_| {})
            .await
    }

    pub async fn refresh_all_with_progress<F>(
        self: &Arc<Self>,
        provider_ids: &[String],
        force: bool,
        on_progress: F,
    ) -> UsageViewState
    where
        F: FnMut(&UsageViewState) + Send,
    {
        self.refresh_enabled_with_progress(provider_ids, force, on_progress)
            .await;
        if let Ok(mut completed_at) = self.last_full_refresh_at.write() {
            *completed_at = Some(Utc::now());
        }
        self.state()
    }

    fn provider_state(&self, provider_id: &str) -> ProviderViewState {
        let mut state = self
            .states
            .read()
            .ok()
            .and_then(|states| states.get(provider_id).cloned())
            .unwrap_or_default();
        self.update_snapshot_view(provider_id, &mut state, Utc::now());
        state
    }

    pub(crate) fn codex_reset_subject(
        &self,
        generation: u64,
        expiry: DateTime<Utc>,
    ) -> Option<ResetCreditSubject> {
        let states = self.states.read().ok()?;
        let state = states.get("codex")?;
        if state.reset_credit_generation != Some(generation) {
            return None;
        }
        let metric = state
            .snapshot
            .as_ref()?
            .value_metrics
            .iter()
            .find(|metric| metric.id == "rateLimitResets")?;
        if metric.values.first()?.number > 0.0 && metric.expiries_at.contains(&expiry) {
            state.reset_credit_subject.clone()
        } else {
            None
        }
    }

    fn update_snapshot_view(
        &self,
        provider_id: &str,
        state: &mut ProviderViewState,
        now: DateTime<Utc>,
    ) {
        state.stale = state.snapshot.as_ref().is_some_and(|snapshot| {
            now.signed_duration_since(snapshot.refreshed_at) >= STALE_AFTER
        });
        if let (Some(snapshot), Some(definition)) = (
            state.snapshot.as_mut(),
            self.registry.definition(provider_id),
        ) {
            if let Some(deadline) = state.paused_until {
                state.stale = claude::update_cached_view(snapshot, deadline, now);
                return;
            }
            let usage = &mut snapshot.usage;
            snapshot.quotas.retain(|quota| {
                if quota.resets_at.is_none_or(|reset| reset > now) {
                    return true;
                }
                let Some(policy) = definition
                    .metrics
                    .iter()
                    .find(|metric| metric.expires_quota(&quota.id))
                    .and_then(|metric| metric.quota_reset.as_ref())
                else {
                    return true;
                };
                match policy.usage_period {
                    Some(UsagePeriodSelection::SessionCycle) => {
                        usage.session_cycle = None;
                        if let Some(anchors) = &mut usage.observed_reset_windows {
                            anchors.session = false;
                        }
                    }
                    Some(UsagePeriodSelection::WeeklyCycle) => {
                        usage.weekly_cycle = None;
                        if let Some(anchors) = &mut usage.observed_reset_windows {
                            anchors.weekly = false;
                        }
                        retain_weekly_history(usage, now);
                    }
                    _ => {}
                }
                false
            });
        }
        if provider_id == "antigravity" {
            if let Ok(cycles) = self.antigravity_quota_cycles.lock() {
                state.weekly_quota_history = cycles
                    .iter()
                    .filter_map(|cycle| {
                        let end = cycle.ended_at.unwrap_or(cycle.scheduled_reset_at);
                        (end <= now).then(|| WeeklyQuotaCycle {
                            ended_at: Some(end),
                            ..cycle.clone()
                        })
                    })
                    .collect();
            }
        }
    }

    fn apply_refresh_result(
        &self,
        provider_id: &str,
        uses_snapshot_cache: bool,
        result: Result<ProviderRefresh, ProviderError>,
    ) -> ProviderViewState {
        let account_error = result
            .as_ref()
            .ok()
            .and_then(|refresh| refresh.account.as_ref())
            .is_some_and(|account| {
                self.settings.as_ref().is_some_and(|settings| {
                    settings
                        .activate_account(account.family, account.provider_id, &account.identity)
                        .is_err()
                })
            });
        let persist = uses_snapshot_cache
            && !account_error
            && result
                .as_ref()
                .is_ok_and(|refresh| refresh.paused_until.is_none());
        let cache_error = persist
            && result.as_ref().is_ok_and(|refresh| {
                self.storage
                    .save_snapshot_for_identity(
                        &refresh.snapshot,
                        refresh.cache_identity.as_deref(),
                    )
                    .is_err()
            });
        if account_error {
            crate::app_warn!(
                "config",
                "account settings for {provider_id} could not be updated"
            );
        } else if cache_error {
            crate::app_warn!("cache", "snapshot for {provider_id} could not be persisted");
        } else if persist {
            crate::app_debug!("cache", "snapshot for {provider_id} persisted");
        }
        let result = if account_error {
            Err(ProviderError::new(
                ProviderErrorKind::Storage,
                "The refreshed account state could not be saved.",
            ))
        } else {
            result
        };
        if let Ok(refresh) = &result {
            if let Some(provider) = self.registry.runtime(provider_id) {
                provider.accept_refresh(refresh);
            }
        }
        if provider_id == "antigravity" && result.is_ok() {
            // The provider already committed quota and usage boundaries together.
            // Never advance one ledger by replaying the snapshot here.
            match self.storage.load_antigravity_quota_history() {
                Ok(history) => {
                    if let Ok(mut cycles) = self.antigravity_quota_cycles.lock() {
                        *cycles = history;
                    }
                }
                Err(error) => {
                    crate::app_warn!(
                        "cache",
                        "Antigravity quota history could not be loaded: {error}"
                    );
                }
            }
        }
        self.update_state(provider_id, |state| {
            let result = result.map(|refresh| {
                if provider_id == "codex" {
                    let subject = refresh.reset_credit_subject;
                    if state.reset_credit_subject != subject {
                        state.reset_credit_generation = subject
                            .as_ref()
                            .map(|_| self.reset_credit_generation.fetch_add(1, Ordering::Relaxed));
                        state.reset_credit_subject = subject;
                    }
                }
                (refresh.snapshot, refresh.paused_until)
            });
            if provider_id == "codex" && result.is_err() {
                state.reset_credit_generation = None;
                state.reset_credit_subject = None;
            }
            merge_refresh_result(state, uses_snapshot_cache, result);
            if cache_error {
                state.error = Some(
                    "Usage refreshed, but the last successful snapshot could not be cached.".into(),
                );
                state.error_kind = Some(ProviderErrorKind::Storage);
            }
        });
        self.provider_state(provider_id)
    }

    pub fn subscribe_refresh_schedule(&self) -> tokio::sync::watch::Receiver<()> {
        self.refresh_schedule_changed.subscribe()
    }

    pub fn next_refresh_delay(&self, provider_ids: &[String]) -> Option<Duration> {
        self.next_refresh_delay_at(provider_ids, Utc::now())
    }

    fn next_refresh_delay_at(
        &self,
        provider_ids: &[String],
        now: DateTime<Utc>,
    ) -> Option<Duration> {
        provider_ids
            .iter()
            .filter(|provider_id| {
                self.refresh_flights
                    .get(provider_id.as_str())
                    .and_then(|flight| flight.state.lock().ok())
                    .is_none_or(|flight| {
                        !flight.runner_active || flight.attempt_generation.is_some()
                    })
            })
            .map(|provider_id| {
                self.freshness_remaining(provider_id, now)
                    // Background failures keep the ordinary cadence; the service's
                    // shorter retry guard still applies to explicit non-forced calls.
                    .max(self.failure_retry_remaining(provider_id, REFRESH_INTERVAL))
            })
            .min()
    }

    /// Expiry presentation must wake even while a background refresh is still in flight.
    pub(crate) fn quota_expiry_schedule(
        &self,
        provider_ids: &[String],
        after: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> (Vec<String>, Option<DateTime<Utc>>) {
        let Ok(states) = self.states.read() else {
            return (Vec::new(), None);
        };
        let mut due = Vec::new();
        let mut next = None;
        for id in provider_ids {
            let mut expired = false;
            let (Some(state), Some(definition)) = (states.get(id), self.registry.definition(id))
            else {
                continue;
            };
            for reset in quota_reset_deadlines(definition, state).filter(|reset| *reset > after) {
                if reset <= now {
                    expired = true;
                } else {
                    next = Some(next.map_or(reset, |current: DateTime<Utc>| current.min(reset)));
                }
            }
            if expired {
                due.push(id.clone());
            }
        }
        (due, next)
    }

    fn freshness_remaining(&self, provider_id: &str, now: DateTime<Utc>) -> Duration {
        let states = self.states.read().ok();
        let state = states.as_ref().and_then(|states| states.get(provider_id));
        // An initial 429 has no live timestamp. Quota presentation may expire earlier,
        // but must not shorten the server's wait or cause a zero-delay background loop.
        if let Some(deadline) = state.and_then(|state| state.paused_until) {
            return (deadline - now).to_std().unwrap_or_default();
        }
        let last_refresh = self
            .last_live_refresh
            .lock()
            .ok()
            .and_then(|value| value.get(provider_id).copied());
        let Some(last_refresh) = last_refresh else {
            return Duration::ZERO;
        };
        let elapsed = last_refresh.elapsed();
        let Some(state) = state else {
            return REFRESH_INTERVAL.saturating_sub(elapsed);
        };
        let interval = refresh_interval_for_state(provider_id, state, now);
        let remaining = interval.saturating_sub(elapsed);
        if interval == LOW_CODEX_WEEKLY_REFRESH_INTERVAL && !remaining.is_zero() {
            // A quota that expires before its next accelerated poll cannot
            // schedule that poll; report the same ordinary deadline the gate will use.
            let due_at = now + chrono::Duration::milliseconds(remaining.as_millis() as i64);
            return refresh_interval_for_state(provider_id, state, due_at).saturating_sub(elapsed);
        }
        if let Some(reset) = self
            .registry
            .definition(provider_id)
            .and_then(|definition| quota_reset_deadlines(definition, state).min())
        {
            return remaining.min((reset - now).to_std().unwrap_or_default());
        }
        remaining
    }

    fn is_fresh_this_session(&self, provider_id: &str) -> bool {
        !self.freshness_remaining(provider_id, Utc::now()).is_zero()
    }

    fn is_in_failure_backoff(&self, provider_id: &str) -> bool {
        !self
            .failure_retry_remaining(provider_id, FAILURE_RETRY_BACKOFF)
            .is_zero()
    }

    fn failure_retry_remaining(&self, provider_id: &str, retry_after: Duration) -> Duration {
        self.last_failed_refresh
            .lock()
            .ok()
            .and_then(|value| value.get(provider_id).copied())
            .map(|instant| retry_after.saturating_sub(instant.elapsed()))
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn expire_pause_for_test(&self, provider_id: &str, deadline: DateTime<Utc>) {
        self.update_state(provider_id, |state| {
            *state.paused_until.as_mut().unwrap() = deadline;
        });
    }

    fn update_state(&self, provider_id: &str, update: impl FnOnce(&mut ProviderViewState)) {
        if let Ok(mut states) = self.states.write() {
            update(states.entry(provider_id.to_owned()).or_default());
        }
    }
}

fn quota_reset_deadlines<'a>(
    definition: &'a ProviderDefinition,
    state: &'a ProviderViewState,
) -> impl Iterator<Item = DateTime<Utc>> + 'a {
    state
        .snapshot
        .as_ref()
        .filter(|_| state.source == SnapshotSource::Live || state.paused_until.is_some())
        .into_iter()
        .flat_map(move |snapshot| {
            snapshot.quotas.iter().filter_map(move |quota| {
                quota.resets_at.filter(|reset| {
                    *reset > snapshot.refreshed_at
                        && (state.paused_until.is_some()
                            || definition
                                .metrics
                                .iter()
                                .any(|metric| metric.expires_quota(&quota.id)))
                })
            })
        })
}

fn refresh_interval_for_state(
    provider_id: &str,
    state: &ProviderViewState,
    now: chrono::DateTime<Utc>,
) -> Duration {
    if provider_id != "codex"
        || state.source != SnapshotSource::Live
        || state.stale
        || state.error.is_some()
    {
        return REFRESH_INTERVAL;
    }
    let Some(snapshot) = state.snapshot.as_ref() else {
        return REFRESH_INTERVAL;
    };
    if now.signed_duration_since(snapshot.refreshed_at) >= STALE_AFTER {
        return REFRESH_INTERVAL;
    }
    if snapshot.quotas.iter().any(|quota| {
        quota.id == "weekly"
            && (97.0..100.0).contains(&quota.used_percent)
            && quota.resets_at.is_some_and(|reset| reset > now)
    }) {
        LOW_CODEX_WEEKLY_REFRESH_INTERVAL
    } else {
        REFRESH_INTERVAL
    }
}

struct RefreshFlight {
    state: Mutex<RefreshFlightState>,
    completed_tx: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct RefreshFlightState {
    runner_active: bool,
    attempt_generation: Option<u64>,
    requested_generation: u64,
    completed_generation: u64,
}

fn settle_completed_generation(state: &mut RefreshFlightState, generation: u64) -> bool {
    state.completed_generation = generation;
    state.attempt_generation = None;
    if state.requested_generation > state.completed_generation {
        state.attempt_generation = Some(state.completed_generation.saturating_add(1));
        true
    } else {
        state.runner_active = false;
        false
    }
}

impl RefreshFlight {
    fn new() -> Self {
        let (completed_tx, _) = tokio::sync::watch::channel(0);
        Self {
            state: Mutex::new(RefreshFlightState::default()),
            completed_tx,
        }
    }
}

fn validate_snapshot(
    registry: &ProviderRegistry,
    provider_id: &str,
    snapshot: ProviderSnapshot,
) -> Result<ProviderSnapshot, ProviderError> {
    let Some(definition) = registry.definition(provider_id) else {
        return Err(snapshot_contract_error());
    };
    if snapshot.provider_id != provider_id {
        return Err(snapshot_contract_error());
    }

    let quota_sources = definition
        .metrics
        .iter()
        .filter_map(|metric| match &metric.source {
            MetricSource::Quota { source_id, .. }
            | MetricSource::QuotaOrValue { source_id, .. } => Some(source_id.as_str()),
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    let value_sources = definition
        .metrics
        .iter()
        .filter_map(|metric| match &metric.source {
            MetricSource::Value { source_id } | MetricSource::QuotaOrValue { source_id, .. } => {
                Some(source_id.as_str())
            }
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    let status_sources = definition
        .metrics
        .iter()
        .filter_map(|metric| match &metric.source {
            MetricSource::Status { source_id } => Some(source_id.as_str()),
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    if snapshot
        .quotas
        .iter()
        .any(|quota| !quota_sources.contains(quota.id.as_str()))
        || snapshot
            .value_metrics
            .iter()
            .any(|metric| !value_sources.contains(metric.id.as_str()))
        || snapshot
            .status_metrics
            .iter()
            .any(|metric| !status_sources.contains(metric.id.as_str()))
        || has_duplicate_ids(snapshot.quotas.iter().map(|metric| metric.id.as_str()))
        || has_duplicate_ids(
            snapshot
                .value_metrics
                .iter()
                .map(|metric| metric.id.as_str()),
        )
        || has_duplicate_ids(
            snapshot
                .status_metrics
                .iter()
                .map(|metric| metric.id.as_str()),
        )
        || snapshot.quotas.iter().any(|quota| {
            (quota.format == crate::models::QuotaFormat::Count
                && quota
                    .unit
                    .as_deref()
                    .is_none_or(|unit| unit.trim().is_empty()))
                || (quota.estimated
                    && quota
                        .source_note
                        .as_deref()
                        .is_none_or(|note| note.trim().is_empty()))
        })
        || snapshot
            .status_metrics
            .iter()
            .any(|metric| metric.text.trim().is_empty() || metric.label.trim().is_empty())
    {
        return Err(snapshot_contract_error());
    }
    Ok(snapshot)
}

fn has_duplicate_ids<'a>(mut ids: impl Iterator<Item = &'a str>) -> bool {
    let mut seen = std::collections::HashSet::new();
    ids.any(|id| !seen.insert(id))
}

fn snapshot_contract_error() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Internal,
        "Provider data does not match its registered metric contract.",
    )
}

fn merge_refresh_result(
    state: &mut ProviderViewState,
    uses_snapshot_cache: bool,
    result: Result<(ProviderSnapshot, Option<DateTime<Utc>>), ProviderError>,
) {
    match result {
        Ok((snapshot, paused_until)) => {
            state.snapshot = Some(snapshot);
            state.paused_until = paused_until;
            state.source = if paused_until.is_some() {
                SnapshotSource::Cache
            } else {
                SnapshotSource::Live
            };
            state.error = None;
            state.error_kind = None;
            state.stale = false;
        }
        Err(error) => {
            if !uses_snapshot_cache || error.discards_snapshot() {
                state.paused_until = None;
                state.snapshot = None;
                state.source = SnapshotSource::None;
                state.stale = false;
            }
            state.error_kind = Some(error.kind());
            state.error = Some(error.to_string());
        }
    }
    state.refreshing = false;
}

#[cfg(test)]
mod tests {
    use std::{
        future::{poll_fn, Future},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Condvar, Mutex,
        },
        task::Poll,
        thread,
        time::{Duration, Instant},
    };

    use chrono::{DateTime, Utc};
    use tempfile::tempdir;

    use super::{
        merge_refresh_result, validate_snapshot, ProviderService, PROVIDER_REFRESH_TIMEOUT,
    };
    use crate::{
        models::{
            MetricDefinition, MetricSection, MetricSource, MetricValue, MetricValueKind,
            ProviderDefinition, ProviderErrorKind, ProviderSnapshot, ProviderViewState,
            QuotaFormat, QuotaWindow, SnapshotSource, StatusMetric, StatusTone, UsageHistory,
            ValueMetric, WeeklyQuotaCycle,
        },
        policy::{FAILURE_RETRY_BACKOFF, REFRESH_INTERVAL, STALE_AFTER},
        providers::{
            antigravity::AntigravityProvider, codex::ResetCreditSubject, AccountRefresh,
            ProviderError, ProviderRefresh, ProviderRegistry, UsageProvider,
        },
        settings::SettingsService,
        storage::Storage,
    };

    const TEST_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

    #[test]
    fn production_refresh_timeout_covers_the_longest_bounded_provider_flow() {
        assert!(PROVIDER_REFRESH_TIMEOUT >= Duration::from_secs(110));
    }

    struct SlowProvider {
        id: &'static str,
        calls: Arc<AtomicUsize>,
        active: Arc<AtomicUsize>,
        maximum: Arc<AtomicUsize>,
        delay: Duration,
    }

    struct GatedProvider {
        id: &'static str,
        joins_active_refresh: bool,
        calls: Arc<AtomicUsize>,
        active: Arc<AtomicUsize>,
        maximum: Arc<AtomicUsize>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    struct SequenceProvider {
        id: &'static str,
        calls: Arc<AtomicUsize>,
        failures_before_success: usize,
    }

    struct CredentialProvider {
        id: &'static str,
        credential: Arc<Mutex<Option<String>>>,
        calls: Arc<AtomicUsize>,
        active: Arc<AtomicUsize>,
        maximum: Arc<AtomicUsize>,
        delay: Duration,
    }

    struct AccountSwitchProvider {
        identity: String,
    }

    impl UsageProvider for SlowProvider {
        fn definition(&self) -> ProviderDefinition {
            test_definition(self.id)
        }

        fn has_local_credentials(&self) -> bool {
            true
        }

        fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.maximum.fetch_max(active, Ordering::SeqCst);
            thread::sleep(self.delay);
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(test_snapshot(self.id))
        }
    }

    impl UsageProvider for GatedProvider {
        fn definition(&self) -> ProviderDefinition {
            if self.id == "antigravity" {
                return crate::providers::antigravity::definition();
            }
            test_definition(self.id)
        }

        fn has_local_credentials(&self) -> bool {
            true
        }

        fn joins_active_refresh(&self) -> bool {
            self.joins_active_refresh
        }

        fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.maximum.fetch_max(active, Ordering::SeqCst);

            let (released, signal) = &*self.gate;
            let released = released.lock().unwrap();
            let (released, _) = signal
                .wait_timeout_while(released, Duration::from_secs(2), |released| !*released)
                .unwrap();
            drop(released);

            self.active.fetch_sub(1, Ordering::SeqCst);
            let mut snapshot = test_snapshot(self.id);
            snapshot.plan = Some(format!("live-{call}"));
            Ok(snapshot)
        }
    }

    impl UsageProvider for SequenceProvider {
        fn definition(&self) -> ProviderDefinition {
            test_definition(self.id)
        }

        fn has_local_credentials(&self) -> bool {
            true
        }

        fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call <= self.failures_before_success {
                Err(ProviderError::new(ProviderErrorKind::Network, "offline"))
            } else {
                Ok(test_snapshot(self.id))
            }
        }
    }

    impl UsageProvider for CredentialProvider {
        fn definition(&self) -> ProviderDefinition {
            test_definition(self.id)
        }

        fn has_local_credentials(&self) -> bool {
            self.credential.lock().unwrap().is_some()
        }

        fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.maximum.fetch_max(active, Ordering::SeqCst);
            let credential = self.credential.lock().unwrap().clone();
            self.calls.fetch_add(1, Ordering::SeqCst);
            thread::sleep(self.delay);
            self.active.fetch_sub(1, Ordering::SeqCst);
            let mut snapshot = test_snapshot(self.id);
            snapshot.plan = credential;
            Ok(snapshot)
        }
    }

    impl UsageProvider for AccountSwitchProvider {
        fn definition(&self) -> ProviderDefinition {
            test_definition("codex")
        }

        fn has_local_credentials(&self) -> bool {
            true
        }

        fn supports_account_names(&self) -> bool {
            true
        }

        fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
            Ok(test_snapshot("codex"))
        }

        fn refresh_for_service(&self) -> Result<ProviderRefresh, ProviderError> {
            Ok(ProviderRefresh {
                snapshot: test_snapshot("codex"),
                paused_until: None,
                cache_identity: Some(self.identity.clone()),
                account: Some(AccountRefresh {
                    family: "codex",
                    provider_id: "codex",
                    identity: self.identity.clone(),
                }),
                reset_credit_subject: None,
            })
        }
    }

    fn test_definition(id: &str) -> ProviderDefinition {
        ProviderDefinition {
            id: id.into(),
            display_name: id.into(),
            short_name: "T".into(),
            fallback_enabled: true,
            local_usage_source_note: None,
            links: vec![],
            metrics: vec![MetricDefinition::new(
                format!("{id}.session"),
                "Session",
                MetricSource::Quota {
                    source_id: "session".into(),
                    session_window: false,
                },
                true,
                true,
                MetricSection::AlwaysVisible,
                true,
                Some("S"),
                None,
            )],
        }
    }

    fn test_snapshot(provider_id: &str) -> ProviderSnapshot {
        ProviderSnapshot {
            provider_id: provider_id.into(),
            plan: None,
            quotas: Vec::new(),
            value_metrics: Vec::new(),
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage: UsageHistory::default(),
            warnings: Vec::new(),
            refreshed_at: Utc::now(),
        }
    }

    fn refresh_with_test_timeout(
        service: &Arc<ProviderService>,
        provider_id: &str,
        force: bool,
    ) -> ProviderViewState {
        tauri::async_runtime::block_on(async {
            tokio::time::timeout(TEST_WAIT_TIMEOUT, service.refresh(provider_id, force))
                .await
                .expect("refresh should not deadlock")
        })
    }

    fn wait_until(message: &str, predicate: impl Fn() -> bool) {
        let started = Instant::now();
        while !predicate() {
            assert!(started.elapsed() < TEST_WAIT_TIMEOUT, "{message}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn refresh_runner_is_idle(service: &ProviderService, provider_id: &str) -> bool {
        service
            .refresh_flights
            .get(provider_id)
            .and_then(|flight| flight.state.lock().ok())
            .is_some_and(|state| !state.runner_active)
    }

    #[test]
    fn failed_refresh_preserves_last_successful_snapshot_without_forcing_stale() {
        let snapshot = ProviderSnapshot {
            provider_id: "codex".into(),
            plan: None,
            quotas: Vec::new(),
            value_metrics: Vec::new(),
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage: UsageHistory::default(),
            warnings: Vec::new(),
            refreshed_at: Utc::now(),
        };
        let mut state = ProviderViewState {
            snapshot: Some(snapshot.clone()),
            ..ProviderViewState::default()
        };
        merge_refresh_result(
            &mut state,
            true,
            Err(ProviderError::new(ProviderErrorKind::Network, "offline")),
        );
        assert_eq!(state.snapshot, Some(snapshot));
        assert!(!state.stale);
        assert_eq!(state.error.as_deref(), Some("offline"));
        assert_eq!(state.error_kind, Some(ProviderErrorKind::Network));
    }

    #[test]
    fn a_reset_observation_is_bound_to_the_subject_that_produced_the_live_snapshot() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let registry = Arc::new(
            ProviderRegistry::from_definitions(vec![crate::providers::codex::definition()])
                .unwrap(),
        );
        let service = ProviderService::new(registry, storage);
        let expiry = "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let a = ResetCreditSubject::synthetic("fixture-account-a");
        let b = ResetCreditSubject::synthetic("fixture-account-b");
        let publish = |subject, expiries_at| {
            let mut snapshot = test_snapshot("codex");
            snapshot.value_metrics.push(ValueMetric {
                id: "rateLimitResets".into(),
                label: "Rate Limit Resets".into(),
                values: vec![MetricValue {
                    number: 1.0,
                    kind: MetricValueKind::Count,
                    label: None,
                    estimated: false,
                }],
                expiries_at,
            });
            service.apply_refresh_result(
                "codex",
                false,
                Ok(ProviderRefresh {
                    snapshot,
                    paused_until: None,
                    cache_identity: None,
                    account: None,
                    reset_credit_subject: subject,
                }),
            )
        };
        let mut first = publish(Some(a.clone()), vec![expiry]);
        let old = first.reset_credit_generation.unwrap();
        assert_eq!(service.codex_reset_subject(old, expiry), Some(a.clone()));
        let serialized = serde_json::to_value(&first).unwrap();
        first.reset_credit_subject = None;
        assert_eq!(serialized, serde_json::to_value(&first).unwrap());

        let same = publish(Some(a), vec![]);
        assert_eq!(same.reset_credit_generation, Some(old));
        assert_eq!(service.codex_reset_subject(old, expiry), None);

        let switched = publish(Some(b.clone()), vec![expiry]);
        let new = switched.reset_credit_generation.unwrap();
        assert_ne!(old, new);
        assert_eq!(service.codex_reset_subject(old, expiry), None);
        assert_eq!(service.codex_reset_subject(new, expiry), Some(b));

        let unknown = publish(None, vec![expiry]);
        assert_eq!(unknown.reset_credit_generation, None);
        assert_eq!(service.codex_reset_subject(new, expiry), None);

        let restored = publish(
            Some(ResetCreditSubject::synthetic("fixture-account-b")),
            vec![expiry],
        );
        let restored_generation = restored.reset_credit_generation.unwrap();
        assert_ne!(new, restored_generation);
        let failed = service.apply_refresh_result(
            "codex",
            true,
            Err(ProviderError::new(ProviderErrorKind::Network, "offline")),
        );
        assert_eq!(failed.snapshot, restored.snapshot);
        assert_eq!(
            service.codex_reset_subject(restored_generation, expiry),
            None
        );
    }

    #[test]
    fn antigravity_never_reuses_startup_or_failed_refresh_snapshots() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let provider = Arc::new(AntigravityProvider::new(
            directory.path().join("statusline.json"),
            directory.path().join("tools"),
            storage.clone(),
            Arc::new(
                crate::pricing::PricingStore::new_without_refresh_for_test(
                    directory.path().join("pricing"),
                )
                .unwrap(),
            ),
        ));
        let uses_snapshot_cache = provider.uses_snapshot_cache();
        let fallback = Arc::new(SequenceProvider {
            id: "fallback",
            calls: Default::default(),
            failures_before_success: 0,
        });
        let registry = Arc::new(ProviderRegistry::new(vec![provider, fallback]).unwrap());

        let mut old = test_snapshot("antigravity");
        old.quotas.push(QuotaWindow {
            id: "geminiPro".into(),
            label: "Session".into(),
            used_percent: 10.0,
            resets_at: None,
            period_seconds: 18_000,
            format: QuotaFormat::Percent,
            used_value: None,
            limit_value: None,
            unit: None,
            estimated: false,
            source_note: None,
        });
        storage.save_snapshot(&old).unwrap();
        let service = ProviderService::new(registry, storage.clone());
        let startup = service.state().providers.remove("antigravity").unwrap();
        assert!(startup.snapshot.is_none());
        assert_eq!(startup.source, SnapshotSource::None);

        let mut current = old.clone();
        current.quotas[0].used_percent = 20.0;
        let live = service.apply_refresh_result(
            "antigravity",
            uses_snapshot_cache,
            Ok(ProviderRefresh {
                snapshot: current.clone(),
                paused_until: None,
                cache_identity: None,
                account: None,
                reset_credit_subject: None,
            }),
        );
        assert_eq!(live.snapshot, Some(current));
        assert_eq!(live.source, SnapshotSource::Live);
        assert_eq!(
            storage.load_snapshot("antigravity").unwrap(),
            Some(old.clone())
        );

        let failed = service.apply_refresh_result(
            "antigravity",
            uses_snapshot_cache,
            Err(ProviderError::new(
                ProviderErrorKind::LocalData,
                "both quota sources unavailable",
            )),
        );
        assert!(failed.snapshot.is_none());
        assert_eq!(failed.source, SnapshotSource::None);
        assert_eq!(
            failed.error.as_deref(),
            Some("both quota sources unavailable")
        );
        assert_eq!(failed.error_kind, Some(ProviderErrorKind::LocalData));
        assert_eq!(storage.load_snapshot("antigravity").unwrap(), Some(old));
    }

    fn quota_observation(id: &str, hours: u64, used: f64, reset: DateTime<Utc>) -> QuotaWindow {
        QuotaWindow {
            id: id.into(),
            label: id.into(),
            used_percent: used,
            resets_at: Some(reset),
            period_seconds: hours * 3600,
            format: QuotaFormat::Percent,
            used_value: None,
            limit_value: None,
            unit: None,
            estimated: false,
            source_note: None,
        }
    }

    #[test]
    fn antigravity_weekly_quota_history_survives_early_reset_failure_and_restart() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("tokenledger-omp.db");
        let registry = Arc::new(
            ProviderRegistry::from_definitions(vec![
                crate::providers::antigravity::definition(),
                test_definition("fallback"),
            ])
            .unwrap(),
        );
        let service = ProviderService::new(
            registry.clone(),
            Arc::new(Storage::open(&database).unwrap()),
        );
        let beginning = "2026-01-01T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let observe = |at, gemini_reset, used, claude_reset| {
            let mut snapshot = test_snapshot("antigravity");
            snapshot.refreshed_at = at;
            snapshot.quotas = vec![
                quota_observation("geminiWeekly", 168, used, gemini_reset),
                quota_observation("claudeWeekly", 168, 20.0, claude_reset),
            ];
            service.apply_refresh_result(
                "antigravity",
                false,
                Ok(ProviderRefresh {
                    snapshot,
                    paused_until: None,
                    cache_identity: None,
                    account: None,
                    reset_credit_subject: None,
                }),
            );
        };
        let week = chrono::Duration::weeks(1);
        let days = chrono::Duration::days;
        let claude_reset = beginning + week;
        observe(beginning + days(1), claude_reset, 25.0, claude_reset);
        let jittered_reset = claude_reset + chrono::Duration::minutes(3);
        observe(beginning + days(3), jittered_reset, 75.0, claude_reset);
        let split = beginning + days(4);
        let next_reset = split + week;
        // A provider refresh commits the two ledgers before handing the
        // service its snapshot. The service must use that committed history.
        service
            .storage
            .save_antigravity_quota_history(&[
                WeeklyQuotaCycle {
                    quota_id: "geminiWeekly".into(),
                    started_at: split,
                    scheduled_reset_at: next_reset,
                    ended_at: None,
                    last_observed_at: split,
                    last_observed_used_percent: 10.0,
                },
                WeeklyQuotaCycle {
                    quota_id: "claudeWeekly".into(),
                    started_at: beginning,
                    scheduled_reset_at: claude_reset,
                    ended_at: None,
                    last_observed_at: split,
                    last_observed_used_percent: 20.0,
                },
                WeeklyQuotaCycle {
                    quota_id: "geminiWeekly".into(),
                    started_at: beginning,
                    scheduled_reset_at: jittered_reset,
                    ended_at: Some(split),
                    last_observed_at: beginning + days(3),
                    last_observed_used_percent: 75.0,
                },
            ])
            .unwrap();
        observe(split, next_reset, 10.0, claude_reset);
        // A still-future replay cannot overwrite historical observations. It is
        // still a fresh quota report, since the source and account are not attested.
        let late_report = split + chrono::Duration::minutes(1);
        observe(late_report, jittered_reset, 95.0, claude_reset);
        let active = service
            .state_at(late_report)
            .providers
            .remove("antigravity")
            .unwrap();
        assert_eq!(active.snapshot.unwrap().quotas[0].used_percent, 95.0);
        assert_eq!(active.weekly_quota_history.len(), 1);
        let first = &active.weekly_quota_history[0];
        assert_eq!(first.started_at, beginning);
        assert_eq!(first.scheduled_reset_at, jittered_reset);
        assert_eq!(first.ended_at, Some(split));
        assert_eq!(first.last_observed_at, beginning + days(3));
        assert_eq!(first.last_observed_used_percent, 75.0);

        let failed = service.apply_refresh_result(
            "antigravity",
            false,
            Err(ProviderError::new(
                ProviderErrorKind::LocalData,
                "quota unavailable",
            )),
        );
        assert!(failed.snapshot.is_none());
        let after_failure = service.state_at(late_report);
        let after_failure = &after_failure.providers["antigravity"];
        assert_eq!(
            after_failure.weekly_quota_history.as_slice(),
            std::slice::from_ref(first)
        );
        assert_eq!(
            serde_json::to_value(after_failure).unwrap()["weeklyQuotaHistory"][0],
            serde_json::json!({
                "quotaId": "geminiWeekly",
                "startedAt": beginning,
                "scheduledResetAt": jittered_reset,
                "endedAt": split,
                "lastObservedAt": beginning + days(3),
                "lastObservedUsedPercent": 75.0,
            })
        );
        drop(service);

        let reopened = ProviderService::new(registry, Arc::new(Storage::open(&database).unwrap()));
        let startup = reopened.state_at(late_report);
        assert!(startup.providers["antigravity"].snapshot.is_none());
        assert_eq!(
            startup.providers["antigravity"]
                .weekly_quota_history
                .as_slice(),
            std::slice::from_ref(first)
        );
        let after_reset = reopened.state_at(next_reset);
        let history = &after_reset.providers["antigravity"].weekly_quota_history;
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].started_at, split);
        assert_eq!(history[0].ended_at, Some(next_reset));
        assert_eq!(history[0].last_observed_used_percent, 10.0);
        assert!(history.contains(first));
        assert!(history
            .iter()
            .any(|cycle| cycle.quota_id == "claudeWeekly" && cycle.ended_at == Some(claude_reset)));
    }

    #[test]
    fn antigravity_quota_expiry_removes_only_due_buckets_and_bypasses_ordinary_freshness() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let registry = Arc::new(
            ProviderRegistry::from_definitions(vec![
                crate::providers::antigravity::definition(),
                test_definition("fallback"),
            ])
            .unwrap(),
        );
        let service = ProviderService::new(registry, storage);
        let now = Utc::now();
        let session_reset = now + chrono::Duration::seconds(30);
        let week_reset = now + chrono::Duration::seconds(60);
        let mut snapshot = test_snapshot("antigravity");
        snapshot.refreshed_at = now;
        snapshot.quotas = vec![
            quota_observation("geminiPro", 5, 25.0, session_reset),
            quota_observation("geminiWeekly", 168, 50.0, week_reset),
            quota_observation("claude", 5, 75.0, session_reset),
        ];
        snapshot.quotas[2].resets_at = None;
        let period = crate::models::UsagePeriod {
            tokens: 125,
            estimated_cost_usd: Some(5.0),
            estimated_limit_usd: Some(10.0),
            reference_limit_usd: None,
            quota_used_percent: Some(50.0),
            subscription_estimate: None,
            cost_estimated: true,
            estimate_complete: true,
            model_breakdown: None,
            unknown_models: Vec::new(),
        };
        snapshot.usage.observed_reset_windows = Some(crate::models::ObservedResetWindows {
            session: true,
            weekly: true,
        });
        snapshot.usage.session_cycle = Some(period.clone());
        snapshot.usage.weekly_cycle = Some(period.clone());
        snapshot
            .usage
            .weekly_cycles
            .push(crate::models::ResetCycleUsage {
                started_at: week_reset - chrono::Duration::weeks(1),
                ended_at: None,
                scheduled_reset_at: week_reset,
                usage: period,
                model_usage: None,
            });
        service.update_state("antigravity", |state| {
            state.snapshot = Some(snapshot);
            state.source = SnapshotSource::Live;
        });
        service
            .last_live_refresh
            .lock()
            .unwrap()
            .insert("antigravity".into(), Instant::now());
        let ids = ["antigravity".into()];
        assert_eq!(
            service.next_refresh_delay_at(&ids, now),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            service.next_refresh_delay_at(&ids, session_reset),
            Some(Duration::ZERO)
        );
        assert_eq!(
            service.quota_expiry_schedule(&ids, now, session_reset),
            (ids.to_vec(), Some(week_reset))
        );
        assert_eq!(
            service.quota_expiry_schedule(&ids, session_reset, session_reset),
            (Vec::new(), Some(week_reset))
        );

        let view = service.state_at(session_reset);
        let snapshot = view.providers["antigravity"].snapshot.as_ref().unwrap();
        assert_eq!(snapshot.quotas[0].id, "geminiWeekly");
        assert_eq!(snapshot.quotas[1].id, "claude");
        assert_eq!(snapshot.quotas.len(), 2);
        assert!(snapshot.usage.session_cycle.is_none());
        assert_eq!(snapshot.usage.weekly_cycle.as_ref().unwrap().tokens, 125);
        assert_eq!(
            snapshot.usage.observed_reset_windows,
            Some(crate::models::ObservedResetWindows {
                session: false,
                weekly: true
            })
        );
        let view = service.state_at(week_reset);
        let snapshot = view.providers["antigravity"].snapshot.as_ref().unwrap();
        assert_eq!(snapshot.quotas.len(), 1);
        assert_eq!(snapshot.quotas[0].id, "claude");
        assert!(snapshot.usage.weekly_cycle.is_none());
        assert!(!snapshot.usage.observed_reset_windows.unwrap().weekly);
        let closed = &snapshot.usage.weekly_cycles[0];
        assert_eq!(closed.ended_at, Some(week_reset));
        assert_eq!(closed.usage.estimated_limit_usd, Some(10.0));
        assert_eq!(closed.usage.quota_used_percent, Some(50.0));
        assert!(service.freshness_remaining("antigravity", now) < REFRESH_INTERVAL);
    }

    #[test]
    fn concurrent_antigravity_expiry_requests_share_one_non_forced_refresh() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let registry = Arc::new(
            ProviderRegistry::new(vec![
                Arc::new(GatedProvider {
                    id: "antigravity",
                    joins_active_refresh: false,
                    calls: calls.clone(),
                    active: Default::default(),
                    maximum: Default::default(),
                    gate: gate.clone(),
                }) as Arc<dyn UsageProvider>,
                Arc::new(SequenceProvider {
                    id: "fallback",
                    calls: Default::default(),
                    failures_before_success: 0,
                }),
            ])
            .unwrap(),
        );
        let service = Arc::new(ProviderService::new(registry, storage));
        let now = Utc::now();
        let mut snapshot = test_snapshot("antigravity");
        snapshot.refreshed_at = now - chrono::Duration::seconds(5);
        snapshot.quotas = vec![
            quota_observation("geminiPro", 5, 25.0, now),
            quota_observation("claude", 5, 50.0, now),
        ];
        service.update_state("antigravity", |state| {
            state.snapshot = Some(snapshot);
            state.source = SnapshotSource::Live;
        });
        service
            .last_live_refresh
            .lock()
            .unwrap()
            .insert("antigravity".into(), Instant::now());

        use std::future::{poll_fn, Future};

        let (first, second) = tauri::async_runtime::block_on(async {
            tokio::time::timeout(TEST_WAIT_TIMEOUT, async {
                let mut first = std::pin::pin!(service.refresh("antigravity", false));
                let mut second = std::pin::pin!(service.refresh("antigravity", false));
                poll_fn(|cx| {
                    assert!(first.as_mut().poll(cx).is_pending());
                    assert!(second.as_mut().poll(cx).is_pending());
                    assert!(service
                        .provider_state("antigravity")
                        .snapshot
                        .unwrap()
                        .quotas
                        .is_empty());
                    *gate.0.lock().unwrap() = true;
                    gate.1.notify_all();
                    std::task::Poll::Ready(())
                })
                .await;
                (first.await, second.await)
            })
            .await
            .unwrap()
        });
        assert_eq!(first.snapshot.unwrap().plan.as_deref(), Some("live-1"));
        assert_eq!(second.snapshot.unwrap().plan.as_deref(), Some("live-1"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            refresh_with_test_timeout(&service, "antigravity", false)
                .snapshot
                .unwrap()
                .plan
                .as_deref(),
            Some("live-1")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cached_snapshot_staleness_is_based_on_snapshot_age() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let provider = Arc::new(SlowProvider {
            id: "cached",
            calls: Arc::new(AtomicUsize::new(0)),
            active: Arc::new(AtomicUsize::new(0)),
            maximum: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        }) as Arc<dyn UsageProvider>;
        let registry = Arc::new(ProviderRegistry::new(vec![provider]).unwrap());

        storage.save_snapshot(&test_snapshot("cached")).unwrap();
        let fresh_service = ProviderService::new(registry.clone(), storage.clone());
        let fresh = fresh_service.state();
        let fresh = fresh.providers.get("cached").unwrap();
        assert_eq!(fresh.source, SnapshotSource::Cache);
        assert!(!fresh.stale);

        let mut old_snapshot = test_snapshot("cached");
        old_snapshot.refreshed_at = Utc::now() - STALE_AFTER - chrono::Duration::seconds(1);
        storage.save_snapshot(&old_snapshot).unwrap();
        let old_service = ProviderService::new(registry, storage);
        let old = old_service.state();
        assert!(old.providers.get("cached").unwrap().stale);
    }

    #[test]
    fn successful_refresh_switches_account_name_and_cache_without_a_restart() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let provider = Arc::new(AccountSwitchProvider {
            identity: "bbbbbbbb22222222".into(),
        }) as Arc<dyn UsageProvider>;
        let registry = Arc::new(ProviderRegistry::new(vec![provider]).unwrap());
        let (settings, _) =
            SettingsService::new_deferred(storage.clone(), registry.clone()).unwrap();
        let settings = Arc::new(settings);
        settings
            .activate_account("codex", "codex", "aaaaaaaa11111111")
            .unwrap();
        let mut renamed = settings.get();
        renamed.provider_names.insert("codex".into(), "GPT".into());
        settings
            .update_from_view(
                renamed,
                settings.settings_revision(),
                settings.account_revision(),
            )
            .unwrap();

        let service = Arc::new(ProviderService::new_with_settings(
            registry,
            storage.clone(),
            settings.clone(),
        ));
        let state = refresh_with_test_timeout(&service, "codex", true);

        assert!(state.error.is_none());
        assert!(!settings.get().provider_names.contains_key("codex"));
        assert!(storage
            .load_snapshot_for_identity(
                "codex",
                crate::providers::CacheIdentity::Resolved("bbbbbbbb22222222"),
            )
            .unwrap()
            .is_some());
        assert!(storage
            .load_snapshot_for_identity(
                "codex",
                crate::providers::CacheIdentity::Resolved("aaaaaaaa11111111"),
            )
            .unwrap()
            .is_none());
    }

    #[test]
    fn snapshot_contract_rejects_wrong_provider_and_unknown_sources() {
        let provider = SlowProvider {
            id: "contract",
            calls: Arc::new(AtomicUsize::new(0)),
            active: Arc::new(AtomicUsize::new(0)),
            maximum: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        };
        let registry = ProviderRegistry::from_definitions(vec![provider.definition()]).unwrap();
        let snapshot = provider.refresh().unwrap();

        let mut wrong_provider = snapshot.clone();
        wrong_provider.provider_id = "other".into();
        assert!(validate_snapshot(&registry, "contract", wrong_provider).is_err());

        let mut unknown_source = snapshot;
        unknown_source.quotas.push(crate::models::QuotaWindow {
            id: "unknown".into(),
            label: "Unknown".into(),
            used_percent: 0.0,
            resets_at: None,
            period_seconds: 1,
            format: crate::models::QuotaFormat::Percent,
            used_value: None,
            limit_value: None,
            unit: None,
            estimated: false,
            source_note: None,
        });
        assert!(validate_snapshot(&registry, "contract", unknown_source).is_err());
    }

    #[test]
    fn snapshot_contract_validates_dynamic_metric_metadata_and_unique_ids() {
        let definition = ProviderDefinition {
            id: "dynamic".into(),
            display_name: "Dynamic".into(),
            short_name: "D".into(),
            fallback_enabled: true,
            local_usage_source_note: None,
            links: Vec::new(),
            metrics: vec![
                MetricDefinition::quota(
                    "dynamic.searches",
                    "Web Searches",
                    "searches",
                    false,
                    true,
                    MetricSection::AlwaysVisible,
                    true,
                    "S",
                ),
                MetricDefinition::status(
                    "dynamic.extra",
                    "Extra Usage",
                    "extra",
                    true,
                    MetricSection::OnDemand,
                    false,
                    "E",
                ),
            ],
        };
        let registry = ProviderRegistry::from_definitions(vec![definition]).unwrap();
        let mut snapshot = test_snapshot("dynamic");
        snapshot.quotas.push(QuotaWindow {
            id: "searches".into(),
            label: "Web Searches".into(),
            used_percent: 25.0,
            resets_at: None,
            period_seconds: 86_400,
            format: QuotaFormat::Count,
            used_value: Some(25.0),
            limit_value: Some(100.0),
            unit: Some("searches".into()),
            estimated: false,
            source_note: None,
        });
        snapshot.status_metrics.push(StatusMetric {
            id: "extra".into(),
            label: "Extra Usage".into(),
            text: "2500 cap".into(),
            tone: StatusTone::Positive,
            subtitle: None,
        });

        assert!(validate_snapshot(&registry, "dynamic", snapshot.clone()).is_ok());

        let mut missing_unit = snapshot.clone();
        missing_unit.quotas[0].unit = Some(" ".into());
        assert!(validate_snapshot(&registry, "dynamic", missing_unit).is_err());

        let mut missing_estimate_source = snapshot.clone();
        missing_estimate_source.quotas[0].estimated = true;
        assert!(validate_snapshot(&registry, "dynamic", missing_estimate_source).is_err());

        let mut duplicate_quota = snapshot.clone();
        duplicate_quota
            .quotas
            .push(duplicate_quota.quotas[0].clone());
        assert!(validate_snapshot(&registry, "dynamic", duplicate_quota).is_err());

        let mut unknown_status = snapshot;
        unknown_status.status_metrics[0].id = "unknown".into();
        assert!(validate_snapshot(&registry, "dynamic", unknown_status).is_err());
    }

    #[test]
    fn enabled_providers_refresh_in_parallel() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let providers = ["claude", "antigravity"]
            .into_iter()
            .map(|id| {
                Arc::new(SlowProvider {
                    id,
                    calls: calls.clone(),
                    active: active.clone(),
                    maximum: maximum.clone(),
                    delay: Duration::from_millis(75),
                }) as Arc<dyn UsageProvider>
            })
            .collect();
        let registry = Arc::new(ProviderRegistry::new(providers).unwrap());
        let service = Arc::new(ProviderService::new(registry, storage));

        tauri::async_runtime::block_on(
            service.refresh_enabled(&["claude".into(), "antigravity".into()], true),
        );

        assert_eq!(maximum.load(Ordering::SeqCst), 2);
        assert!(service.state().last_full_refresh_at.is_none());

        let completed = tauri::async_runtime::block_on(
            service.refresh_all(&["claude".into(), "antigravity".into()], true),
        );
        assert!(completed.last_full_refresh_at.is_some());
    }

    #[test]
    fn timed_out_refresh_quarantines_the_late_worker_and_releases_waiters() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let mut cached = test_snapshot("slow");
        cached.plan = Some("cached".into());
        storage.save_snapshot(&cached).unwrap();

        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let provider = Arc::new(GatedProvider {
            id: "slow",
            joins_active_refresh: false,
            calls: calls.clone(),
            active: active.clone(),
            maximum: maximum.clone(),
            gate: gate.clone(),
        }) as Arc<dyn UsageProvider>;
        let registry = Arc::new(ProviderRegistry::new(vec![provider]).unwrap());
        let service = Arc::new(ProviderService::with_refresh_timeout(
            registry,
            storage.clone(),
            Duration::from_millis(250),
        ));

        let (timed_out, queued) =
            tauri::async_runtime::block_on(async {
                let first_service = service.clone();
                let first = tauri::async_runtime::spawn(async move {
                    first_service.refresh("slow", true).await
                });
                tokio::time::timeout(TEST_WAIT_TIMEOUT, async {
                    while active.load(Ordering::SeqCst) == 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("first refresh should start");
                let queued_service = service.clone();
                let queued = tauri::async_runtime::spawn(async move {
                    queued_service.refresh("slow", true).await
                });
                tokio::time::timeout(TEST_WAIT_TIMEOUT, async {
                    loop {
                        let queued = service
                            .refresh_flights
                            .get("slow")
                            .and_then(|flight| flight.state.lock().ok())
                            .is_some_and(|state| state.requested_generation >= 2);
                        if queued && active.load(Ordering::SeqCst) == 1 {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("forced follow-up should be queued before timeout");

                tokio::time::timeout(Duration::from_secs(1), async {
                    (first.await.unwrap(), queued.await.unwrap())
                })
                .await
                .expect("timeout should release active and queued waiters")
            });

        for state in [&timed_out, &queued] {
            assert_eq!(state.error.as_deref(), Some("Provider refresh timed out."));
            assert_eq!(state.error_kind, Some(ProviderErrorKind::Network));
            assert!(!state.stale);
            assert_eq!(
                state
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.plan.as_deref()),
                Some("cached")
            );
        }
        {
            let flight_state = service.refresh_flights["slow"].state.lock().unwrap();
            assert!(flight_state.runner_active);
            assert_eq!(flight_state.attempt_generation, None);
            assert_eq!(flight_state.completed_generation, 2);
            assert_eq!(flight_state.requested_generation, 2);
        }

        let quarantined = tauri::async_runtime::block_on(async {
            let tasks = (0..32)
                .map(|_| {
                    let service = service.clone();
                    tauri::async_runtime::spawn(async move { service.refresh("slow", true).await })
                })
                .collect::<Vec<_>>();
            tokio::time::timeout(Duration::from_secs(1), async {
                let mut states = Vec::with_capacity(tasks.len());
                for task in tasks {
                    states.push(task.await.unwrap());
                }
                states
            })
            .await
            .expect("quarantined refresh calls should return immediately")
        });
        assert!(quarantined
            .iter()
            .all(|state| state.error == timed_out.error));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(maximum.load(Ordering::SeqCst), 1);
        assert_eq!(active.load(Ordering::SeqCst), 1);
        assert!(!refresh_runner_is_idle(&service, "slow"));

        let (released, signal) = &*gate;
        *released.lock().unwrap() = true;
        signal.notify_all();

        wait_until("timed-out refresh worker should drain", || {
            active.load(Ordering::SeqCst) == 0 && refresh_runner_is_idle(&service, "slow")
        });
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert!(refresh_runner_is_idle(&service, "slow"));
        assert_eq!(
            service
                .state()
                .providers
                .get("slow")
                .and_then(|state| state.snapshot.as_ref())
                .and_then(|snapshot| snapshot.plan.as_deref()),
            Some("cached")
        );
        assert_eq!(
            storage
                .load_snapshot("slow")
                .unwrap()
                .and_then(|snapshot| snapshot.plan),
            Some("cached".into())
        );

        let refreshed = refresh_with_test_timeout(&service, "slow", true);
        assert!(refreshed.error.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(maximum.load(Ordering::SeqCst), 1);
        assert_eq!(
            refreshed
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.plan.as_deref()),
            Some("live-2")
        );
    }

    #[test]
    fn cancelled_refresh_keeps_single_flight_until_blocking_worker_finishes() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(SlowProvider {
            id: "cancelled",
            calls: calls.clone(),
            active: active.clone(),
            maximum: maximum.clone(),
            delay: Duration::from_millis(180),
        }) as Arc<dyn UsageProvider>;
        let registry = Arc::new(ProviderRegistry::new(vec![provider]).unwrap());
        let service = Arc::new(ProviderService::with_refresh_timeout(
            registry,
            storage,
            Duration::from_secs(1),
        ));

        let first_service = service.clone();
        let first =
            tauri::async_runtime::spawn(
                async move { first_service.refresh("cancelled", true).await },
            );
        wait_until("cancelled refresh worker should start", || {
            active.load(Ordering::SeqCst) != 0
        });
        assert_eq!(active.load(Ordering::SeqCst), 1);

        first.abort();
        let _ = tauri::async_runtime::block_on(first);
        assert!(service
            .state()
            .providers
            .get("cancelled")
            .is_some_and(|state| state.refreshing));

        let retry = refresh_with_test_timeout(&service, "cancelled", true);
        assert!(!retry.refreshing);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(maximum.load(Ordering::SeqCst), 1);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert!(retry.error.is_none());
    }

    #[test]
    fn concurrent_forced_waiters_coalesce_according_to_provider_policy() {
        check_forced_waiters(false, 2);
        check_forced_waiters(true, 1);
    }

    fn check_forced_waiters(joins_active_refresh: bool, expected_calls: usize) {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let provider = Arc::new(GatedProvider {
            joins_active_refresh,
            id: "lifecycle",
            calls: calls.clone(),
            active: active.clone(),
            maximum: maximum.clone(),
            gate: gate.clone(),
        }) as Arc<dyn UsageProvider>;
        let registry = Arc::new(ProviderRegistry::new(vec![provider]).unwrap());
        let service = Arc::new(ProviderService::new(registry, storage));

        tauri::async_runtime::block_on(async {
            tokio::time::timeout(TEST_WAIT_TIMEOUT, async {
                let mut first = std::pin::pin!(service.refresh("lifecycle", false));
                let mut second = std::pin::pin!(service.refresh("lifecycle", true));
                let mut third = std::pin::pin!(service.refresh("lifecycle", true));
                poll_fn(|context| {
                    assert!(first.as_mut().poll(context).is_pending());
                    assert!(second.as_mut().poll(context).is_pending());
                    assert!(third.as_mut().poll(context).is_pending());
                    Poll::Ready(())
                })
                .await;
                let (released, signal) = &*gate;
                *released.lock().unwrap() = true;
                signal.notify_all();
                assert!(first.await.error.is_none());
                assert!(second.await.error.is_none());
                assert!(third.await.error.is_none());
            })
            .await
            .expect("coalesced refreshes should not deadlock");
        });

        assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
        assert_eq!(maximum.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn forced_refresh_after_credential_change_returns_authoritative_snapshot() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let credential = Arc::new(Mutex::new(Some("old".to_owned())));
        let calls = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(CredentialProvider {
            id: "credential",
            credential: credential.clone(),
            calls: calls.clone(),
            active: active.clone(),
            maximum: maximum.clone(),
            delay: Duration::from_millis(60),
        }) as Arc<dyn UsageProvider>;
        let registry = Arc::new(ProviderRegistry::new(vec![provider]).unwrap());
        let service = Arc::new(ProviderService::new(registry, storage));

        tauri::async_runtime::block_on(async {
            tokio::time::timeout(TEST_WAIT_TIMEOUT, async {
                let old_service = service.clone();
                let old_refresh = tauri::async_runtime::spawn(async move {
                    old_service.refresh("credential", true).await
                });
                tokio::time::timeout(TEST_WAIT_TIMEOUT, async {
                    while calls.load(Ordering::SeqCst) < 1 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("old-credential refresh should start");
                *credential.lock().unwrap() = Some("saved".to_owned());
                let saved = service.refresh("credential", true).await;
                assert_eq!(
                    saved.snapshot.and_then(|snapshot| snapshot.plan),
                    Some("saved".to_owned())
                );
                assert!(old_refresh.await.unwrap().error.is_none());

                let saved_service = service.clone();
                let saved_refresh = tauri::async_runtime::spawn(async move {
                    saved_service.refresh("credential", true).await
                });
                tokio::time::timeout(TEST_WAIT_TIMEOUT, async {
                    while calls.load(Ordering::SeqCst) < 3 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("saved-credential refresh should start");
                *credential.lock().unwrap() = None;
                let deleted = service.refresh("credential", true).await;
                assert_eq!(deleted.snapshot.and_then(|snapshot| snapshot.plan), None);
                assert!(saved_refresh.await.unwrap().error.is_none());
            })
            .await
            .expect("credential refreshes should not deadlock");
        });

        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(maximum.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn progress_reports_every_provider_completion() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let providers = [
            ("slow", Duration::from_millis(160)),
            ("fast", Duration::ZERO),
        ]
        .into_iter()
        .map(|(id, delay)| {
            Arc::new(SlowProvider {
                id,
                calls: calls.clone(),
                active: active.clone(),
                maximum: maximum.clone(),
                delay,
            }) as Arc<dyn UsageProvider>
        })
        .collect();
        let registry = Arc::new(ProviderRegistry::new(providers).unwrap());
        let service = Arc::new(ProviderService::with_refresh_timeout(
            registry,
            storage.clone(),
            Duration::from_millis(40),
        ));
        let observations = Arc::new(Mutex::new(Vec::new()));
        let observed = observations.clone();

        let final_state = tauri::async_runtime::block_on(service.refresh_enabled_with_progress(
            &["slow".into(), "fast".into()],
            true,
            move |state| {
                observed.lock().unwrap().push(state.clone());
            },
        ));

        let observations = observations.lock().unwrap();
        assert_eq!(observations.len(), 2);
        let completed = observations.last().unwrap();
        assert!(completed
            .providers
            .get("fast")
            .and_then(|state| state.snapshot.as_ref())
            .is_some());
        assert_eq!(
            completed
                .providers
                .get("slow")
                .and_then(|state| state.error.as_deref()),
            Some("Provider refresh timed out.")
        );
        assert!(storage.load_snapshot("fast").unwrap().is_some());
        assert_eq!(
            final_state
                .providers
                .get("slow")
                .and_then(|state| state.error.as_deref()),
            Some("Provider refresh timed out.")
        );
        drop(observations);

        wait_until("timed-out progress worker should drain", || {
            active.load(Ordering::SeqCst) == 0 && refresh_runner_is_idle(&service, "slow")
        });
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn failed_provider_is_backed_off_but_force_and_expiry_retry() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(SequenceProvider {
            id: "failing",
            calls: calls.clone(),
            failures_before_success: usize::MAX,
        }) as Arc<dyn UsageProvider>;
        let registry = Arc::new(ProviderRegistry::new(vec![provider]).unwrap());
        let service = Arc::new(ProviderService::new(registry, storage));

        tauri::async_runtime::block_on(service.refresh("failing", false));
        tauri::async_runtime::block_on(service.refresh("failing", false));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tauri::async_runtime::block_on(service.refresh("failing", true));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        service.last_failed_refresh.lock().unwrap().insert(
            "failing".into(),
            std::time::Instant::now()
                .checked_sub(FAILURE_RETRY_BACKOFF)
                .unwrap(),
        );
        tauri::async_runtime::block_on(service.refresh("failing", false));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn successful_retry_clears_failure_backoff() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(SequenceProvider {
            id: "recovering",
            calls,
            failures_before_success: 1,
        }) as Arc<dyn UsageProvider>;
        let registry = Arc::new(ProviderRegistry::new(vec![provider]).unwrap());
        let service = Arc::new(ProviderService::new(registry, storage));

        tauri::async_runtime::block_on(service.refresh("recovering", false));
        assert!(service
            .last_failed_refresh
            .lock()
            .unwrap()
            .contains_key("recovering"));

        let recovered = tauri::async_runtime::block_on(service.refresh("recovering", true));
        assert!(recovered.error.is_none());
        assert!(!service
            .last_failed_refresh
            .lock()
            .unwrap()
            .contains_key("recovering"));
    }
    fn weekly_quota_state(used_percent: f64, now: chrono::DateTime<Utc>) -> ProviderViewState {
        let mut snapshot = test_snapshot("codex");
        snapshot.refreshed_at = now;
        snapshot.quotas.push(QuotaWindow {
            id: "weekly".into(),
            label: "Weekly".into(),
            used_percent,
            resets_at: Some(now + chrono::Duration::days(1)),
            period_seconds: 604_800,
            format: QuotaFormat::Percent,
            used_value: None,
            limit_value: None,
            unit: None,
            estimated: false,
            source_note: None,
        });
        ProviderViewState {
            snapshot: Some(snapshot),
            source: SnapshotSource::Live,
            ..ProviderViewState::default()
        }
    }

    struct WeeklyQuotaProvider {
        used_percent: Arc<Mutex<f64>>,
        calls: Arc<AtomicUsize>,
    }

    impl UsageProvider for WeeklyQuotaProvider {
        fn definition(&self) -> ProviderDefinition {
            crate::providers::codex::definition()
        }

        fn has_local_credentials(&self) -> bool {
            true
        }

        fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(
                weekly_quota_state(*self.used_percent.lock().unwrap(), Utc::now())
                    .snapshot
                    .unwrap(),
            )
        }
    }

    #[test]
    fn workspace_credit_limit_is_accepted_but_cannot_schedule_or_accelerate_a_refresh() {
        let now = Utc::now();
        let registry =
            ProviderRegistry::from_definitions(vec![crate::providers::codex::definition()])
                .unwrap();
        let mut state = weekly_quota_state(98.0, now);
        let snapshot = state.snapshot.as_mut().unwrap();
        let credit = &mut snapshot.quotas[0];
        credit.id = "creditLimit".into();
        credit.label = "Credit Limit".into();
        credit.period_seconds = 0;
        credit.unit = Some("credits".into());
        credit.used_value = Some(98.125);
        credit.limit_value = Some(100.0);
        credit.used_percent = 98.125;
        let validated = validate_snapshot(&registry, "codex", snapshot.clone()).unwrap();
        assert_eq!(validated.quotas[0].used_value, Some(98.125));
        assert_eq!(
            super::refresh_interval_for_state("codex", &state, now),
            REFRESH_INTERVAL
        );
        assert_eq!(
            super::quota_reset_deadlines(registry.definition("codex").unwrap(), &state).next(),
            None
        );
    }

    #[test]
    fn adaptive_refresh_requires_a_current_healthy_main_codex_weekly_quota() {
        use crate::policy::{LOW_CODEX_WEEKLY_REFRESH_INTERVAL, REFRESH_INTERVAL};

        let now = Utc::now();
        for (used_percent, interval) in [
            (0.0, REFRESH_INTERVAL),
            (96.999, REFRESH_INTERVAL),
            (97.0, LOW_CODEX_WEEKLY_REFRESH_INTERVAL),
            (99.999, LOW_CODEX_WEEKLY_REFRESH_INTERVAL),
            (100.0, REFRESH_INTERVAL),
            (101.0, REFRESH_INTERVAL),
            (f64::NAN, REFRESH_INTERVAL),
        ] {
            assert_eq!(
                super::refresh_interval_for_state(
                    "codex",
                    &weekly_quota_state(used_percent, now),
                    now
                ),
                interval
            );
        }
        let healthy = weekly_quota_state(99.0, now);
        assert_eq!(
            super::refresh_interval_for_state("claude", &healthy, now),
            REFRESH_INTERVAL
        );
        for quota_id in ["session", "spark", "sparkWeekly"] {
            let mut state = healthy.clone();
            state.snapshot.as_mut().unwrap().quotas[0].id = quota_id.into();
            assert_eq!(
                super::refresh_interval_for_state("codex", &state, now),
                REFRESH_INTERVAL
            );
        }
        let mut rejected_states = vec![ProviderViewState::default()];
        let mut cached = healthy.clone();
        cached.source = SnapshotSource::Cache;
        rejected_states.push(cached);
        let mut failed = healthy.clone();
        failed.error = Some("offline".into());
        rejected_states.push(failed);
        let mut stale = healthy.clone();
        stale.stale = true;
        rejected_states.push(stale);
        let mut aged = healthy.clone();
        aged.snapshot.as_mut().unwrap().refreshed_at = now - STALE_AFTER;
        rejected_states.push(aged);
        let mut expired = healthy.clone();
        expired.snapshot.as_mut().unwrap().quotas[0].resets_at = Some(now);
        rejected_states.push(expired);
        let mut unknown_reset = healthy;
        unknown_reset.snapshot.as_mut().unwrap().quotas[0].resets_at = None;
        rejected_states.push(unknown_reset);
        for state in rejected_states {
            assert_eq!(
                super::refresh_interval_for_state("codex", &state, now),
                REFRESH_INTERVAL
            );
        }
    }

    #[test]
    fn manual_refresh_reschedules_low_quota_without_resetting_other_provider_deadlines() {
        let directory = tempdir().unwrap();
        let storage = Arc::new(Storage::open(&directory.path().join("refresh.db")).unwrap());
        let used_percent = Arc::new(Mutex::new(50.0));
        let codex_calls = Arc::new(AtomicUsize::new(0));
        let other_calls = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(
            ProviderRegistry::new(vec![
                Arc::new(WeeklyQuotaProvider {
                    used_percent: used_percent.clone(),
                    calls: codex_calls.clone(),
                }) as Arc<dyn UsageProvider>,
                Arc::new(SlowProvider {
                    id: "claude",
                    calls: other_calls.clone(),
                    active: Arc::new(AtomicUsize::new(0)),
                    maximum: Arc::new(AtomicUsize::new(0)),
                    delay: Duration::ZERO,
                }) as Arc<dyn UsageProvider>,
            ])
            .unwrap(),
        );
        let (settings, _) =
            SettingsService::new_deferred(storage.clone(), registry.clone()).unwrap();
        let settings = Arc::new(settings);
        let service = Arc::new(ProviderService::new_with_settings(
            registry,
            storage,
            settings.clone(),
        ));
        let provider_ids = vec!["codex".into(), "claude".into()];
        tauri::async_runtime::block_on(service.refresh_all(&provider_ids, true));
        assert!(service.next_refresh_delay(&provider_ids).unwrap() > Duration::from_secs(299));

        let mut schedule_changed = service.subscribe_refresh_schedule();
        let sleeping_delay = service.next_refresh_delay(&provider_ids).unwrap();
        let (sleeping_tx, sleeping_rx) = tokio::sync::oneshot::channel();
        let sleeper = tauri::async_runtime::spawn(async move {
            sleeping_tx.send(()).unwrap();
            tokio::time::timeout(sleeping_delay, schedule_changed.changed()).await
        });
        tauri::async_runtime::block_on(sleeping_rx).unwrap();
        *used_percent.lock().unwrap() = 97.0;
        refresh_with_test_timeout(&service, "codex", true);
        tauri::async_runtime::block_on(async {
            tokio::time::timeout(Duration::from_secs(1), sleeper)
                .await
                .expect("manual completion must wake the existing 300s sleep")
                .unwrap()
                .unwrap()
                .unwrap();
        });
        let delay = service.next_refresh_delay(&provider_ids).unwrap();
        assert!(delay > Duration::from_secs(14) && delay <= Duration::from_secs(15));
        let deadline = service.state().next_refresh_at.unwrap();
        tauri::async_runtime::block_on(service.refresh_all(&provider_ids, false));
        assert_eq!(codex_calls.load(Ordering::SeqCst), 2);
        assert_eq!(other_calls.load(Ordering::SeqCst), 1);
        assert!(
            (service.state().next_refresh_at.unwrap() - deadline)
                .num_milliseconds()
                .abs()
                < 100
        );

        service.update_state("codex", |state| {
            state.snapshot.as_mut().unwrap().quotas[0].resets_at =
                Some(Utc::now() + chrono::Duration::seconds(5));
        });
        assert!(service.next_refresh_delay(&provider_ids).unwrap() > Duration::from_secs(299));
        service.update_state("codex", |state| {
            state.snapshot.as_mut().unwrap().quotas[0].resets_at =
                Some(Utc::now() + chrono::Duration::days(1));
        });

        service.last_live_refresh.lock().unwrap().insert(
            "codex".into(),
            Instant::now().checked_sub(Duration::from_secs(20)).unwrap(),
        );
        assert_eq!(
            service.next_refresh_delay(&provider_ids),
            Some(Duration::ZERO)
        );
        tauri::async_runtime::block_on(service.refresh_all(&provider_ids, false));
        assert_eq!(codex_calls.load(Ordering::SeqCst), 3);
        assert_eq!(other_calls.load(Ordering::SeqCst), 1);

        let mut disabled = settings.get();
        disabled
            .providers
            .iter_mut()
            .find(|provider| provider.id == "codex")
            .unwrap()
            .enabled = false;
        settings
            .update_from_view(
                disabled,
                settings.settings_revision(),
                settings.account_revision(),
            )
            .unwrap();
        assert!((service.state().next_refresh_at.unwrap() - Utc::now()).num_seconds() >= 298);

        for used in [100.0, 0.0] {
            *used_percent.lock().unwrap() = used;
            refresh_with_test_timeout(&service, "codex", true);
            assert!(
                service.next_refresh_delay(&["codex".into()]).unwrap() > Duration::from_secs(299)
            );
        }

        *used_percent.lock().unwrap() = 99.0;
        refresh_with_test_timeout(&service, "codex", true);
        service.update_state("codex", |state| state.error = Some("offline".into()));
        service.last_live_refresh.lock().unwrap().insert(
            "codex".into(),
            Instant::now()
                .checked_sub(Duration::from_secs(290))
                .unwrap(),
        );
        service
            .last_failed_refresh
            .lock()
            .unwrap()
            .insert("codex".into(), Instant::now());
        let delay = service.next_refresh_delay(&["codex".into()]).unwrap();
        assert!(delay > Duration::from_secs(299) && delay <= crate::policy::REFRESH_INTERVAL);
        let calls = codex_calls.load(Ordering::SeqCst);
        refresh_with_test_timeout(&service, "codex", false);
        assert_eq!(codex_calls.load(Ordering::SeqCst), calls);

        service.last_live_refresh.lock().unwrap().insert(
            "codex".into(),
            Instant::now()
                .checked_sub(Duration::from_secs(301))
                .unwrap(),
        );
        service.last_failed_refresh.lock().unwrap().insert(
            "codex".into(),
            Instant::now().checked_sub(Duration::from_secs(61)).unwrap(),
        );
        assert!(!service.is_in_failure_backoff("codex"));
        assert!(service.next_refresh_delay(&["codex".into()]).unwrap() > Duration::from_secs(238));
        refresh_with_test_timeout(&service, "codex", false);
        assert_eq!(codex_calls.load(Ordering::SeqCst), calls + 1);

        let mut disabled = settings.get();
        for provider in &mut disabled.providers {
            provider.enabled = false;
        }
        settings
            .update_from_view(
                disabled,
                settings.settings_revision(),
                settings.account_revision(),
            )
            .unwrap();
        assert_eq!(service.state().next_refresh_at, None);
    }
}
