//! On Windows tray-icon can build successfully while Explorer is unavailable.
//! Only a successful shell update confirms registration.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use tauri::{AppHandle, Manager};

use crate::{
    desktop_integration::DesktopIntegration,
    service::ProviderService,
    settings::SettingsService,
    tray_presentation::{try_update, TRAY_ID},
};

#[derive(Default)]
pub struct Monitor {
    confirmed: AtomicBool,
    retry_pending: AtomicBool,
}

impl Monitor {
    fn confirm(&self, app: &AppHandle) {
        if !self.confirmed.swap(true, Ordering::Relaxed) {
            let located = app
                .tray_by_id(TRAY_ID)
                .is_some_and(|tray| matches!(tray.rect(), Ok(Some(_))));
            crate::app_info!(
                "lifecycle",
                "Windows tray update confirmed (icon rectangle available={located})"
            );
        }
    }

    fn begin_retry(&self) -> bool {
        !self.retry_pending.swap(true, Ordering::AcqRel)
    }
}

pub fn observe(app: &AppHandle, updated: bool) {
    let monitor = app.state::<Monitor>();
    if updated {
        monitor.confirm(app);
        return;
    }
    if !app.state::<DesktopIntegration>().tray_available() || !monitor.begin_retry() {
        return;
    }
    // Let Explorer finish starting or send TaskbarCreated before re-registering.
    crate::app_warn!("tray", "Windows did not accept the tray update; retrying");
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let handle = app.clone();
        if app.run_on_main_thread(move || retry(&handle)).is_err() {
            app.state::<Monitor>()
                .retry_pending
                .store(false, Ordering::Release);
            crate::app_warn!("tray", "could not schedule Windows tray recovery");
        }
    });
}

fn retry(app: &AppHandle) {
    let monitor = app.state::<Monitor>();
    if app.state::<DesktopIntegration>().tray_available() {
        let service = app.state::<Arc<ProviderService>>();
        let settings = app.state::<Arc<SettingsService>>();
        let preferences = settings.get();
        let update = || try_update(app, &service.state(), &preferences, settings.registry());
        let reinstall = || {
            drop(app.remove_tray_by_id(TRAY_ID));
            crate::install_tray(app, preferences.language).is_ok()
        };
        if recover(update, reinstall) {
            monitor.confirm(app);
            crate::app_info!("tray", "Windows tray recovered");
        } else {
            crate::apply_tray_fallback(app);
        }
    }
    monitor.retry_pending.store(false, Ordering::Release);
}

fn recover(mut update: impl FnMut() -> bool, reinstall: impl FnOnce() -> bool) -> bool {
    update() || (reinstall() && update())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_refresh_failures_schedule_one_retry() {
        let monitor = Monitor::default();
        assert!(monitor.begin_retry());
        assert!(!monitor.begin_retry());
    }

    #[test]
    fn an_explorer_restart_can_recover_without_a_second_icon() {
        assert!(recover(|| true, || panic!("already registered")));
    }

    #[test]
    fn a_replacement_icon_needs_a_successful_shell_update() {
        let mut results = [false, true].into_iter();
        assert!(recover(|| results.next().unwrap(), || true));
        assert!(!recover(|| false, || true));
        assert!(!recover(|| false, || false));
    }
}
