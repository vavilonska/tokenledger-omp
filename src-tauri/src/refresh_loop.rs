use std::sync::{atomic::AtomicU64, Arc};

use chrono::Utc;
use tauri::AppHandle;

use crate::{
    commands::settings::emit_settings_if_account_changed, notifications::finish_refresh,
    pacing::NotificationEvaluator, policy::REFRESH_INTERVAL, service::ProviderService,
    settings::SettingsService, tray_presentation, window::emit_main,
};

pub fn spawn(
    app: AppHandle,
    service: Arc<ProviderService>,
    settings: Arc<SettingsService>,
    notifications: Arc<NotificationEvaluator>,
) {
    // A normal batch can be waiting on a different provider when a quota expires.
    watch_quota_expiry(
        app.clone(),
        service.clone(),
        settings.clone(),
        notifications.clone(),
    );
    tauri::async_runtime::spawn(async move {
        let mut schedule_changed = service.subscribe_refresh_schedule();
        loop {
            schedule_changed.borrow_and_update();
            let provider_ids = settings.enabled_provider_ids();
            let delay = service
                .next_refresh_delay(&provider_ids)
                .unwrap_or(REFRESH_INTERVAL);
            if !delay.is_zero() {
                let _ = tokio::time::timeout(delay, schedule_changed.changed()).await;
                continue;
            }
            if !provider_ids.is_empty() {
                let progress_app = app.clone();
                let progress_settings = settings.clone();
                let observed_account_revision =
                    Arc::new(AtomicU64::new(settings.account_revision()));
                let progress_account_revision = observed_account_revision.clone();
                let state = service
                    .refresh_all_with_progress(&provider_ids, false, move |state| {
                        emit_settings_if_account_changed(
                            &progress_app,
                            &progress_settings,
                            &progress_account_revision,
                        );
                        emit_main(&progress_app, "usage-state", state);
                    })
                    .await;
                emit_settings_if_account_changed(&app, &settings, &observed_account_revision);
                emit_main(&app, "usage-state", &state);
                finish_refresh(&app, &state, &settings, &notifications);
            }
        }
    });
}

fn watch_quota_expiry(
    app: AppHandle,
    service: Arc<ProviderService>,
    settings: Arc<SettingsService>,
    notifications: Arc<NotificationEvaluator>,
) {
    let mut schedule_changed = service.subscribe_refresh_schedule();
    let mut checked_at = Utc::now();
    tauri::async_runtime::spawn(async move {
        loop {
            schedule_changed.borrow_and_update();
            let now = Utc::now();
            let (due, next) =
                service.quota_expiry_schedule(&settings.enabled_provider_ids(), checked_at, now);
            checked_at = now;

            if !due.is_empty() {
                // Remove expired percentages from the desktop surfaces before awaiting I/O.
                let state = service.state();
                tray_presentation::update(&app, &state, &settings.get(), settings.registry());
                emit_main(&app, "usage-state", &state);

                for provider_id in due {
                    let (app, service, settings, notifications) = (
                        app.clone(),
                        service.clone(),
                        settings.clone(),
                        notifications.clone(),
                    );
                    tauri::async_runtime::spawn(async move {
                        let observed_account_revision = AtomicU64::new(settings.account_revision());
                        // Join an existing backend/frontend refresh rather than queueing
                        // a forced follow-up for the same deadline.
                        service.refresh(&provider_id, false).await;
                        let state = service.state();
                        emit_settings_if_account_changed(
                            &app,
                            &settings,
                            &observed_account_revision,
                        );
                        emit_main(&app, "usage-state", &state);
                        finish_refresh(&app, &state, &settings, &notifications);
                    });
                }
            }

            if let Some(deadline) = next {
                let delay = (deadline - Utc::now()).to_std().unwrap_or_default();
                let _ = tokio::time::timeout(delay, schedule_changed.changed()).await;
            } else if schedule_changed.changed().await.is_err() {
                return;
            }
        }
    });
}
