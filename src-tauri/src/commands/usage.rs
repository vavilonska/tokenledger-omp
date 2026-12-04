use std::sync::{atomic::AtomicU64, Arc};

use tauri::{AppHandle, Manager, State};

use crate::{
    commands::settings::emit_settings_if_account_changed,
    notifications::finish_refresh,
    pacing::NotificationEvaluator,
    providers::codex::reset_claim::{CodexResetClaimService, ResetClaimExpiry, ResetClaimOutcome},
    service::{ProviderService, UsageViewState},
    settings::SettingsService,
};

#[tauri::command]
pub async fn claim_codex_reset_credit(
    app: AppHandle,
    expires_at: chrono::DateTime<chrono::Utc>,
    redeem_request_id: String,
) -> Result<ResetClaimOutcome, String> {
    claim_reset_credit(
        &app,
        ResetClaimExpiry::Legacy(expires_at),
        redeem_request_id,
    )
    .await
}

#[tauri::command]
pub async fn detail_claim_codex_reset_credit(
    app: AppHandle,
    presentation_id: u64,
    expires_at: chrono::DateTime<chrono::Utc>,
    redeem_request_id: String,
) -> Result<ResetClaimOutcome, String> {
    let subject =
        crate::detail_popover::authorize_reset_claim(&app, presentation_id, expires_at).await?;
    claim_reset_credit(
        &app,
        ResetClaimExpiry::Presented {
            expiry: expires_at,
            subject,
        },
        redeem_request_id,
    )
    .await
}

async fn claim_reset_credit(
    app: &AppHandle,
    expiry: ResetClaimExpiry,
    redeem_request_id: String,
) -> Result<ResetClaimOutcome, String> {
    let settings = app.state::<Arc<SettingsService>>();
    if !settings
        .enabled_provider_ids()
        .iter()
        .any(|id| id == "codex")
    {
        return Err("Codex is not enabled.".to_owned());
    }
    let claims = Arc::clone(app.state::<Arc<CodexResetClaimService>>().inner());
    let outcome =
        tauri::async_runtime::spawn_blocking(move || claims.claim(expiry, &redeem_request_id))
            .await
            .map_err(|_| "The reset claim could not be completed.".to_owned())?;

    if outcome != ResetClaimOutcome::Failed {
        let service = app.state::<Arc<ProviderService>>();
        let notifications = app.state::<Arc<NotificationEvaluator>>();
        let observed_account_revision = AtomicU64::new(settings.account_revision());
        service.inner().refresh("codex", true).await;
        let state = service.state();
        emit_settings_if_account_changed(app, &settings, &observed_account_revision);
        crate::window::emit_main(app, "usage-state", &state);
        finish_refresh(app, &state, &settings, &notifications);
    }
    Ok(outcome)
}

#[tauri::command]
pub async fn refresh_usage(
    app: AppHandle,
    service: State<'_, Arc<ProviderService>>,
    settings: State<'_, Arc<SettingsService>>,
    notifications: State<'_, Arc<NotificationEvaluator>>,
) -> Result<UsageViewState, ()> {
    let progress_app = app.clone();
    let progress_settings = settings.inner().clone();
    let observed_account_revision = Arc::new(AtomicU64::new(settings.account_revision()));
    let progress_account_revision = observed_account_revision.clone();
    let state = service
        .refresh_all_with_progress(&settings.enabled_provider_ids(), true, move |state| {
            emit_settings_if_account_changed(
                &progress_app,
                &progress_settings,
                &progress_account_revision,
            );
            crate::window::emit_main(&progress_app, "usage-state", state);
        })
        .await;
    emit_settings_if_account_changed(&app, &settings, &observed_account_revision);
    crate::window::emit_main(&app, "usage-state", &state);
    finish_refresh(&app, &state, &settings, &notifications);
    Ok(state)
}

#[tauri::command]
pub async fn refresh_provider_usage(
    app: AppHandle,
    service: State<'_, Arc<ProviderService>>,
    settings: State<'_, Arc<SettingsService>>,
    notifications: State<'_, Arc<NotificationEvaluator>>,
    provider_id: String,
    force: Option<bool>,
) -> Result<UsageViewState, String> {
    if !settings.enabled_provider_ids().contains(&provider_id) {
        return Err("Provider is not enabled.".to_owned());
    }

    let observed_account_revision = AtomicU64::new(settings.account_revision());
    service.refresh(&provider_id, force.unwrap_or(true)).await;
    let state = service.state();
    emit_settings_if_account_changed(&app, &settings, &observed_account_revision);
    crate::window::emit_main(&app, "usage-state", &state);
    finish_refresh(&app, &state, &settings, &notifications);
    Ok(state)
}
