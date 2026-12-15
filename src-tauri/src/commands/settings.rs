use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use tauri::{AppHandle, Manager, State};
use tauri_plugin_global_shortcut::GlobalShortcutExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

use crate::{
    apply_shortcut_change, autostart_is_enabled, child_process,
    desktop_integration::DesktopIntegration,
    models::{AppSettings, SettingsViewState, WindowMode},
    notifications::{finish_refresh, permission as notification_permission},
    pacing::NotificationEvaluator,
    providers::{detect_local_credentials, ProviderRegistry},
    service::ProviderService,
    set_autostart,
    settings::{CredentialDetectionPlan, SettingsService},
    tray_presentation,
    window::{emit_main, PanelResizeSession},
};

#[derive(Clone, Copy)]
enum SettingsSaveMode {
    Normal { launch_at_login_changed: bool },
    ResetAll,
}

fn persist_with_desktop_changes(
    previous: &AppSettings,
    mut settings: AppSettings,
    mode: SettingsSaveMode,
    current_autostart: Result<bool, ()>,
    mut write_autostart: impl FnMut(bool) -> Result<(), String>,
    mut apply_window: impl FnMut(WindowMode, bool) -> Result<(), String>,
    persist: impl FnOnce(AppSettings) -> Result<AppSettings, String>,
) -> Result<AppSettings, String> {
    // A saved preference is not evidence of an OS entry. Only an observed
    // state followed by a successful write can supply a rollback target.
    let restore_autostart = match mode {
        SettingsSaveMode::Normal {
            launch_at_login_changed: false,
        } => {
            settings.launch_at_login = current_autostart.unwrap_or(previous.launch_at_login);
            None
        }
        SettingsSaveMode::Normal {
            launch_at_login_changed: true,
        }
        | SettingsSaveMode::ResetAll => {
            let observed = current_autostart
                .map_err(|()| "Launch at login status could not be read.".to_owned())?;
            if settings.launch_at_login == observed {
                None
            } else {
                write_autostart(settings.launch_at_login)?;
                Some(observed)
            }
        }
    };

    let window_mode_changed = settings.window_mode != previous.window_mode;
    let window_result = if window_mode_changed {
        apply_window(settings.window_mode, true)
    } else {
        Ok(())
    };
    let result = window_result.and_then(|()| {
        let persisted = persist(settings);
        if persisted.is_err() && window_mode_changed {
            let _ = apply_window(previous.window_mode, false);
        }
        persisted
    });
    if let Err(error) = result {
        if let Some(observed) = restore_autostart {
            if let Err(rollback_error) = write_autostart(observed) {
                return Err(format!("{error} {rollback_error}"));
            }
        }
        return Err(error);
    }
    result
}

#[tauri::command]
pub fn get_app_settings(
    app: AppHandle,
    settings: State<'_, Arc<SettingsService>>,
) -> SettingsViewState {
    settings_view_state(&app, &settings)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn save_app_settings(
    app: AppHandle,
    service: State<'_, Arc<ProviderService>>,
    settings_service: State<'_, Arc<SettingsService>>,
    notifications: State<'_, Arc<NotificationEvaluator>>,
    settings: AppSettings,
    expected_settings_revision: u64,
    expected_account_revision: u64,
    launch_at_login_changed: bool,
) -> Result<SettingsViewState, String> {
    let (state, _, _) = save_app_settings_inner(
        app,
        service.inner().clone(),
        settings_service.inner().clone(),
        notifications.inner().clone(),
        settings,
        expected_settings_revision,
        expected_account_revision,
        SettingsSaveMode::Normal {
            launch_at_login_changed,
        },
    )
    .await?;
    Ok(state)
}

#[allow(clippy::too_many_arguments)]
async fn save_app_settings_inner(
    app: AppHandle,
    service: Arc<ProviderService>,
    settings_service: Arc<SettingsService>,
    notifications: Arc<NotificationEvaluator>,
    settings: AppSettings,
    expected_settings_revision: u64,
    expected_account_revision: u64,
    mode: SettingsSaveMode,
) -> Result<(SettingsViewState, Vec<String>, CredentialDetectionPlan), String> {
    let command_guard = settings_service.lock_command_mutation().await;
    let previous = settings_service.get();
    let next_shortcut = settings.global_shortcut.clone();
    apply_shortcut_change(
        &app,
        previous.global_shortcut.as_deref(),
        settings.global_shortcut.as_deref(),
    )?;
    let result = persist_with_desktop_changes(
        &previous,
        settings,
        mode,
        autostart_is_enabled(&app),
        |enabled| set_autostart(&app, enabled),
        |mode, center| {
            let window = app
                .get_webview_window(crate::window::MAIN_WINDOW)
                .ok_or_else(|| "TokenLedger OMP window is unavailable.".to_owned())?;
            crate::window::apply_window_mode(&window, mode, center)
        },
        |settings| {
            let persisted = match mode {
                SettingsSaveMode::Normal { .. } => settings_service.update_from_view(
                    settings,
                    expected_settings_revision,
                    expected_account_revision,
                ),
                SettingsSaveMode::ResetAll => settings_service.reset_all_from_view(
                    settings,
                    expected_settings_revision,
                    expected_account_revision,
                ),
            };
            if persisted.is_err() {
                crate::app_error!("config", "settings could not be persisted");
            }
            persisted
        },
    );
    let updated = match result {
        Ok(settings) => settings,
        Err(error) => {
            let _ = apply_shortcut_change(
                &app,
                next_shortcut.as_deref(),
                previous.global_shortcut.as_deref(),
            );
            return Err(error);
        }
    };
    if previous.log_level != updated.log_level {
        crate::logging::set_level(updated.log_level);
        crate::app_info!(
            "config",
            "log level changed to {}",
            updated.log_level.log_label()
        );
    }
    if previous.theme != updated.theme {
        if let Some(window) = app.get_webview_window(crate::window::MAIN_WINDOW) {
            if crate::window::apply_panel_surface(&window, updated.theme).is_err() {
                crate::app_warn!("window", "panel surface theme could not be applied");
            }
        }
    }
    if previous.language != updated.language {
        crate::update_tray_language(&app, updated.language);
    }
    crate::app_debug!("config", "application settings persisted");
    tray_presentation::update(
        &app,
        &service.state(),
        &updated,
        settings_service.registry(),
    );
    emit_main(
        &app,
        "settings-state",
        settings_view_state(&app, &settings_service),
    );

    let newly_enabled = newly_enabled_provider_ids(&previous, &updated);
    let credential_detection_plan = settings_service.reset_detection_plan();
    drop(command_guard);
    if matches!(mode, SettingsSaveMode::Normal { .. }) && !newly_enabled.is_empty() {
        let progress_app = app.clone();
        service
            .refresh_enabled_with_progress(&newly_enabled, true, move |state| {
                emit_main(&progress_app, "usage-state", state);
            })
            .await;
        let state = service.state();
        emit_main(&app, "usage-state", &state);
        finish_refresh(&app, &state, &settings_service, &notifications);
    }
    Ok((
        settings_view_state(&app, &settings_service),
        newly_enabled,
        credential_detection_plan,
    ))
}

#[tauri::command]
pub async fn reset_customization(
    app: AppHandle,
    registry: State<'_, Arc<ProviderRegistry>>,
    service: State<'_, Arc<ProviderService>>,
    settings: State<'_, Arc<SettingsService>>,
    notifications: State<'_, Arc<NotificationEvaluator>>,
    expected_settings_revision: u64,
    expected_account_revision: u64,
) -> Result<SettingsViewState, String> {
    crate::app_info!("config", "reset all customization requested");
    let command_guard = settings.lock_command_mutation().await;
    let previous = settings.get();
    let mut next = previous.clone();
    let detected_before_reset = next
        .providers
        .iter()
        .filter(|provider| provider.detected)
        .map(|provider| provider.id.clone())
        .collect::<HashSet<_>>();
    next.providers = settings.default_settings(&detected_before_reset).providers;
    next.detection_notice_dismissed = false;
    let next =
        settings.update_from_view(next, expected_settings_revision, expected_account_revision)?;
    let newly_enabled = newly_enabled_provider_ids(&previous, &next);
    let credential_detection_plan = settings.reset_detection_plan();
    tray_presentation::update(&app, &service.state(), &next, settings.registry());
    let state = settings_view_state(&app, &settings);
    emit_main(&app, "settings-state", &state);
    drop(command_guard);
    spawn_provider_reseed(
        app,
        registry.inner().clone(),
        service.inner().clone(),
        settings.inner().clone(),
        notifications.inner().clone(),
        credential_detection_plan,
        newly_enabled,
    );
    Ok(state)
}

#[tauri::command]
pub async fn reset_all_settings(
    app: AppHandle,
    registry: State<'_, Arc<ProviderRegistry>>,
    service: State<'_, Arc<ProviderService>>,
    settings: State<'_, Arc<SettingsService>>,
    notifications: State<'_, Arc<NotificationEvaluator>>,
    expected_settings_revision: u64,
    expected_account_revision: u64,
) -> Result<SettingsViewState, String> {
    crate::app_info!("config", "reset all settings requested");
    let panel = app.state::<Arc<PanelResizeSession>>().inner().clone();
    let panel_reset = panel.begin_automatic_reset()?;
    let defaults = settings.reset_defaults();

    let result = save_app_settings_inner(
        app.clone(),
        service.inner().clone(),
        settings.inner().clone(),
        notifications.inner().clone(),
        defaults,
        expected_settings_revision,
        expected_account_revision,
        SettingsSaveMode::ResetAll,
    )
    .await;
    let (state, newly_enabled, credential_detection_plan) = match result {
        Ok(result) => result,
        Err(error) => {
            if let Err(rollback_error) = panel.rollback_automatic_reset(panel_reset) {
                crate::app_error!(
                    "config",
                    "panel state could not be restored after reset failure"
                );
                return Err(format!("{error} {rollback_error}"));
            }
            return Err(error);
        }
    };

    spawn_provider_reseed(
        app,
        registry.inner().clone(),
        service.inner().clone(),
        settings.inner().clone(),
        notifications.inner().clone(),
        credential_detection_plan,
        newly_enabled,
    );
    Ok(state)
}

fn spawn_provider_reseed(
    app: AppHandle,
    registry: Arc<ProviderRegistry>,
    service: Arc<ProviderService>,
    settings: Arc<SettingsService>,
    notifications: Arc<NotificationEvaluator>,
    plan: CredentialDetectionPlan,
    mut refresh_provider_ids: Vec<String>,
) {
    tauri::async_runtime::spawn(async move {
        let detected = detect_local_credentials(registry, plan.provider_ids()).await;
        let command_guard = settings.lock_command_mutation().await;
        let outcome = match settings.apply_credential_detection(&plan, &detected) {
            Ok(outcome) => Some(outcome),
            Err(_) => {
                crate::app_warn!(
                    "config",
                    "provider detection after reset could not be saved"
                );
                None
            }
        };
        if let Some(outcome) = outcome {
            tray_presentation::update(
                &app,
                &service.state(),
                &outcome.settings,
                settings.registry(),
            );
            emit_main(&app, "settings-state", settings_view_state(&app, &settings));
            for provider_id in outcome.newly_enabled_provider_ids {
                if !refresh_provider_ids.contains(&provider_id) {
                    refresh_provider_ids.push(provider_id);
                }
            }
        }
        drop(command_guard);
        let enabled = settings
            .enabled_provider_ids()
            .into_iter()
            .collect::<HashSet<_>>();
        refresh_provider_ids.retain(|provider_id| enabled.contains(provider_id));
        if refresh_provider_ids.is_empty() {
            return;
        }
        let progress_app = app.clone();
        let usage_state = service
            .refresh_enabled_with_progress(&refresh_provider_ids, true, move |state| {
                emit_main(&progress_app, "usage-state", state);
            })
            .await;
        emit_main(&app, "usage-state", &usage_state);
        finish_refresh(&app, &usage_state, &settings, &notifications);
        emit_main(&app, "settings-state", settings_view_state(&app, &settings));
    });
}

fn newly_enabled_provider_ids(previous: &AppSettings, next: &AppSettings) -> Vec<String> {
    next.providers
        .iter()
        .filter(|provider| {
            provider.enabled
                && !previous
                    .providers
                    .iter()
                    .any(|old| old.id == provider.id && old.enabled)
        })
        .map(|provider| provider.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{newly_enabled_provider_ids, persist_with_desktop_changes, SettingsSaveMode};
    use crate::models::{AppSettings, LogLevel, ProviderLayout, WindowMode};

    const UNRELATED: SettingsSaveMode = SettingsSaveMode::Normal {
        launch_at_login_changed: false,
    };
    const TOGGLE: SettingsSaveMode = SettingsSaveMode::Normal {
        launch_at_login_changed: true,
    };

    #[test]
    fn unrelated_saves_follow_external_autostart_changes_without_writing() {
        for current in [false, true] {
            let previous = AppSettings {
                launch_at_login: !current,
                ..AppSettings::default()
            };
            // The form can still show the old value or already reflect the missing entry.
            for requested in [false, true] {
                let settings = AppSettings {
                    launch_at_login: requested,
                    log_level: LogLevel::Debug,
                    ..AppSettings::default()
                };
                let saved = persist_with_desktop_changes(
                    &previous,
                    settings,
                    UNRELATED,
                    Ok(current),
                    |_| panic!("unrelated save tried to change autostart"),
                    |_, _| unreachable!(),
                    Ok,
                )
                .unwrap();
                assert_eq!(saved.launch_at_login, current);
                assert_eq!(saved.log_level, LogLevel::Debug);
            }
        }
    }

    #[test]
    fn unreadable_autostart_keeps_the_saved_preference_on_unrelated_saves() {
        let previous = AppSettings {
            launch_at_login: true,
            ..AppSettings::default()
        };
        let saved = persist_with_desktop_changes(
            &previous,
            AppSettings::default(),
            UNRELATED,
            Err(()),
            |_| panic!("unrelated save tried to change autostart"),
            |_, _| unreachable!(),
            Ok,
        )
        .unwrap();
        assert!(saved.launch_at_login);
    }

    #[test]
    fn unreadable_startup_never_invents_a_write_or_rollback_on_persistence_failure() {
        for (mode, requested) in [
            (SettingsSaveMode::ResetAll, false),
            (TOGGLE, false),
            (TOGGLE, true),
            (UNRELATED, false),
        ] {
            for saved in [true, false] {
                let previous = AppSettings {
                    launch_at_login: saved,
                    ..AppSettings::default()
                };
                let mut writes = Vec::new();
                let mut persisted = None;
                let result = persist_with_desktop_changes(
                    &previous,
                    AppSettings {
                        launch_at_login: requested,
                        ..AppSettings::default()
                    },
                    mode,
                    Err(()),
                    |enabled| {
                        writes.push(enabled);
                        Ok(())
                    },
                    |_, _| unreachable!(),
                    |settings| {
                        persisted = Some(settings.launch_at_login);
                        Err("revision conflict".to_owned())
                    },
                );
                assert!(writes.is_empty());
                if matches!(
                    mode,
                    SettingsSaveMode::Normal {
                        launch_at_login_changed: false
                    }
                ) {
                    assert_eq!(persisted, Some(saved));
                    assert_eq!(result.unwrap_err(), "revision conflict");
                } else {
                    assert_eq!(persisted, None);
                    assert_eq!(
                        result.unwrap_err(),
                        "Launch at login status could not be read."
                    );
                }
            }
        }
    }

    #[test]
    fn reset_skips_a_missing_startup_entry_and_disables_an_active_one() {
        for current in [false, true] {
            let previous = AppSettings {
                launch_at_login: !current,
                ..AppSettings::default()
            };
            let mut writes = Vec::new();
            let saved = persist_with_desktop_changes(
                &previous,
                AppSettings::default(),
                SettingsSaveMode::ResetAll,
                Ok(current),
                |enabled| {
                    writes.push(enabled);
                    Ok(())
                },
                |_, _| unreachable!(),
                Ok,
            )
            .unwrap();
            assert!(!saved.launch_at_login);
            assert_eq!(writes, if current { vec![false] } else { vec![] });
        }
    }

    #[test]
    fn explicit_toggles_only_write_when_the_system_differs() {
        for requested in [false, true] {
            for current in [false, true] {
                let previous = AppSettings {
                    launch_at_login: !current,
                    ..AppSettings::default()
                };
                let mut writes = Vec::new();
                let saved = persist_with_desktop_changes(
                    &previous,
                    AppSettings {
                        launch_at_login: requested,
                        ..AppSettings::default()
                    },
                    TOGGLE,
                    Ok(current),
                    |enabled| {
                        writes.push(enabled);
                        Ok(())
                    },
                    |_, _| unreachable!(),
                    Ok,
                )
                .unwrap();
                assert_eq!(saved.launch_at_login, requested);
                if requested == current {
                    assert!(writes.is_empty());
                } else {
                    assert_eq!(writes, [requested]);
                }
            }
        }
    }

    #[test]
    fn autostart_failure_stops_before_window_changes_or_persistence() {
        let result = persist_with_desktop_changes(
            &AppSettings::default(),
            AppSettings {
                launch_at_login: true,
                window_mode: WindowMode::Floating,
                ..AppSettings::default()
            },
            TOGGLE,
            Ok(false),
            |_| Err("autostart unavailable".to_owned()),
            |_, _| panic!("window changed after autostart failed"),
            |_| panic!("saved after autostart failed"),
        );
        assert_eq!(result.unwrap_err(), "autostart unavailable");
    }

    #[test]
    fn window_and_persistence_failures_restore_observed_autostart_not_the_database() {
        for (mode, current) in [(TOGGLE, false), (SettingsSaveMode::ResetAll, true)] {
            for window_fails in [false, true] {
                let previous = AppSettings {
                    launch_at_login: !current,
                    window_mode: WindowMode::Floating,
                    ..AppSettings::default()
                };
                let mut writes = Vec::new();
                let mut window_changes = Vec::new();
                let result = persist_with_desktop_changes(
                    &previous,
                    AppSettings {
                        launch_at_login: !current,
                        ..AppSettings::default()
                    },
                    mode,
                    Ok(current),
                    |enabled| {
                        writes.push(enabled);
                        Ok(())
                    },
                    |window, center| {
                        window_changes.push((window, center));
                        if window_fails {
                            Err("window unavailable".to_owned())
                        } else {
                            Ok(())
                        }
                    },
                    |_| {
                        assert!(!window_fails);
                        Err("revision conflict".to_owned())
                    },
                );
                assert_eq!(writes, [!current, current]);
                if window_fails {
                    assert_eq!(result.unwrap_err(), "window unavailable");
                    assert_eq!(window_changes, [(WindowMode::Popup, true)]);
                } else {
                    assert_eq!(result.unwrap_err(), "revision conflict");
                    assert_eq!(
                        window_changes,
                        [(WindowMode::Popup, true), (WindowMode::Floating, false)]
                    );
                }
            }
        }
    }

    fn provider(id: &str, enabled: bool) -> ProviderLayout {
        ProviderLayout {
            id: id.to_owned(),
            enabled,
            detected: true,
            expanded: false,
            metrics: Vec::new(),
        }
    }

    #[test]
    fn newly_enabled_providers_exclude_unchanged_and_disabled_entries() {
        let previous = AppSettings {
            providers: vec![provider("codex", true), provider("cursor", false)],
            ..AppSettings::default()
        };
        let next = AppSettings {
            providers: vec![
                provider("codex", true),
                provider("cursor", true),
                provider("claude", true),
                provider("disabled", false),
            ],
            ..AppSettings::default()
        };

        assert_eq!(
            newly_enabled_provider_ids(&previous, &next),
            vec!["cursor".to_owned(), "claude".to_owned()]
        );
    }
}

#[tauri::command]
pub async fn reset_provider_customization(
    app: AppHandle,
    service: State<'_, Arc<ProviderService>>,
    settings: State<'_, Arc<SettingsService>>,
    provider_id: String,
    expected_settings_revision: u64,
    expected_account_revision: u64,
) -> Result<SettingsViewState, String> {
    crate::app_info!("config", "provider customization reset for {provider_id}");
    let command_guard = settings.lock_command_mutation().await;
    let updated = settings.reset_provider(
        &provider_id,
        expected_settings_revision,
        expected_account_revision,
    )?;
    tray_presentation::update(&app, &service.state(), &updated, settings.registry());
    let state = settings_view_state(&app, &settings);
    emit_main(&app, "settings-state", &state);
    drop(command_guard);
    Ok(state)
}

#[tauri::command]
pub fn request_notification_permission(
    app: AppHandle,
    settings: State<'_, Arc<SettingsService>>,
) -> SettingsViewState {
    crate::app_info!("notifications", "notification permission requested");
    let error = app
        .notification()
        .request_permission()
        .err()
        .map(|_| "Notification permission could not be requested.".to_owned());
    if error.is_some() {
        crate::app_error!("notifications", "notification permission request failed");
    }
    settings.view_state(
        notification_permission(&app),
        error,
        app.state::<DesktopIntegration>().tray_available(),
        app.state::<DesktopIntegration>().platform_summary(),
    )
}

#[tauri::command]
pub fn open_notification_settings() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let result = child_process::background_command("explorer.exe")
        .arg("ms-settings:notifications")
        .spawn();
    #[cfg(target_os = "macos")]
    let result = child_process::background_command("open")
        .arg("x-apple.systempreferences:com.apple.Notifications-Settings.extension")
        .spawn();
    #[cfg(target_os = "linux")]
    let result = [
        ("gnome-control-center", "notifications"),
        ("systemsettings", "kcm_notifications"),
        ("systemsettings5", "kcm_notifications"),
    ]
    .into_iter()
    .find_map(|(program, argument)| {
        child_process::background_command(program)
            .arg(argument)
            .spawn()
            .ok()
    })
    .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "settings unavailable"));

    result
        .map(|_| ())
        .map_err(|_| "Notification settings could not be opened on this system.".to_owned())
}

#[tauri::command]
pub fn get_log_path() -> String {
    crate::logging::log_path().to_string_lossy().into_owned()
}

#[tauri::command]
pub fn open_log_folder(app: AppHandle) -> Result<(), String> {
    let path = crate::logging::log_path();
    let result = if path.is_file() {
        app.opener().reveal_item_in_dir(&path)
    } else if let Some(parent) = path.parent() {
        app.opener()
            .open_path(parent.to_string_lossy(), None::<&str>)
    } else {
        return Err("The TokenLedger OMP log folder is unavailable.".to_owned());
    };
    result
        .inspect(|_| crate::app_debug!("config", "log folder opened"))
        .map_err(|_| {
            crate::app_warn!("config", "log folder could not be opened");
            "The TokenLedger OMP log folder could not be opened.".to_owned()
        })
}

pub(crate) fn settings_view_state(app: &AppHandle, service: &SettingsService) -> SettingsViewState {
    let (autostart, mut integration_error) = match autostart_is_enabled(app) {
        Ok(enabled) => (Some(enabled), None),
        Err(_) => (
            None,
            Some("Launch at login status could not be read.".to_owned()),
        ),
    };
    if let Some(shortcut) = service.get().global_shortcut {
        if !app.global_shortcut().is_registered(shortcut.as_str()) {
            integration_error =
                Some("The saved global shortcut is currently unavailable.".to_owned());
        }
    }
    let mut state = service.view_state(
        notification_permission(app),
        integration_error,
        app.state::<DesktopIntegration>().tray_available(),
        app.state::<DesktopIntegration>().platform_summary(),
    );
    if let Some(enabled) = autostart {
        state.settings.launch_at_login = enabled;
    }
    state
}

pub(crate) fn emit_settings_if_account_changed(
    app: &AppHandle,
    service: &SettingsService,
    observed_revision: &AtomicU64,
) {
    let revision = service.account_revision();
    if observed_revision.swap(revision, Ordering::SeqCst) != revision {
        emit_main(app, "settings-state", settings_view_state(app, service));
    }
}
