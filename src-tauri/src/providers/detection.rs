use std::{collections::HashMap, sync::Arc, time::Duration};

use super::ProviderRegistry;

const CREDENTIAL_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialProbeStatus {
    Detected,
    Absent,
    Unknown,
}

pub type CredentialProbeResults = HashMap<String, CredentialProbeStatus>;

/// Probes local provider credentials without blocking Tauri's setup thread.
///
/// Each provider owns its credential sources and the probe remains local-only. The probes run on
/// separate blocking workers because some providers may consult the operating-system credential store.
pub async fn detect_local_credentials(
    registry: Arc<ProviderRegistry>,
    provider_ids: &[String],
) -> CredentialProbeResults {
    detect_local_credentials_with_timeout(registry, provider_ids, CREDENTIAL_PROBE_TIMEOUT).await
}

async fn detect_local_credentials_with_timeout(
    registry: Arc<ProviderRegistry>,
    provider_ids: &[String],
    timeout: Duration,
) -> CredentialProbeResults {
    let mut probes = Vec::with_capacity(provider_ids.len());
    for provider_id in provider_ids {
        let Some(runtime) = registry.runtime(provider_id) else {
            continue;
        };
        let provider_id = provider_id.clone();
        let probe_provider_id = provider_id.clone();
        let probe = tauri::async_runtime::spawn(async move {
            let worker =
                tauri::async_runtime::spawn_blocking(move || runtime.has_local_credentials());
            match tokio::time::timeout(timeout, worker).await {
                Ok(Ok(true)) => CredentialProbeStatus::Detected,
                Ok(Ok(false)) => CredentialProbeStatus::Absent,
                Ok(Err(_)) => {
                    crate::app_warn!(
                        "providers",
                        "credential probe worker for {probe_provider_id} stopped unexpectedly"
                    );
                    CredentialProbeStatus::Unknown
                }
                Err(_) => {
                    crate::app_warn!(
                        "providers",
                        "credential probe for {probe_provider_id} reached its time limit"
                    );
                    CredentialProbeStatus::Unknown
                }
            }
        });
        probes.push((provider_id, probe));
    }

    let mut results = HashMap::with_capacity(probes.len());
    for (provider_id, probe) in probes {
        let status = probe.await.unwrap_or_else(|_| {
            crate::app_warn!(
                "providers",
                "credential probe task for {provider_id} stopped unexpectedly"
            );
            CredentialProbeStatus::Unknown
        });
        results.insert(provider_id, status);
    }
    results
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use crate::{
        models::{
            MetricDefinition, MetricSection, MetricSource, ProviderDefinition, ProviderSnapshot,
        },
        providers::{ProviderError, UsageProvider},
    };

    use super::{
        detect_local_credentials, detect_local_credentials_with_timeout, CredentialProbeStatus,
        ProviderRegistry,
    };

    struct ProbeProvider {
        definition: ProviderDefinition,
        detected: bool,
        barrier: Arc<Barrier>,
    }

    impl UsageProvider for ProbeProvider {
        fn definition(&self) -> ProviderDefinition {
            self.definition.clone()
        }

        fn has_local_credentials(&self) -> bool {
            self.barrier.wait();
            self.detected
        }

        fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
            unreachable!()
        }
    }

    fn provider(id: &str, detected: bool, barrier: Arc<Barrier>) -> Arc<dyn UsageProvider> {
        Arc::new(ProbeProvider {
            definition: ProviderDefinition {
                id: id.into(),
                display_name: id.into(),
                short_name: id.into(),
                fallback_enabled: true,
                local_usage_source_note: None,
                links: vec![],
                metrics: vec![MetricDefinition::new(
                    format!("{id}.session"),
                    "Session",
                    MetricSource::Quota {
                        source_id: "session".into(),
                        session_window: true,
                    },
                    true,
                    true,
                    MetricSection::AlwaysVisible,
                    true,
                    Some("S"),
                    None,
                )],
            },
            detected,
            barrier,
        })
    }

    #[cfg(windows)]
    #[test]
    fn antigravity_detects_local_logs_and_refreshes_default_windows_in_an_isolated_profile() {
        use crate::{
            pricing::PricingStore, providers::antigravity::AntigravityProvider,
            service::ProviderService, storage::Storage,
        };
        use chrono::{Duration as Span, Utc};
        use std::{env, fs, path::PathBuf};

        // Run the actual discovery and refresh paths without changing the environment of
        // parallel tests or requiring an installed CLI. The profile contains only fixtures.
        const CHILD: &str = "TOKENLEDGER_TEST_LOCAL_OBSERVATIONS";
        let Some(root) = env::var_os(CHILD) else {
            let home = tempfile::tempdir().unwrap();
            let logs = home.path().join(".gemini/antigravity-cli/brain/00000000-0000-0000-0000-000000000001/.system_generated/logs");
            fs::create_dir_all(&logs).unwrap();
            let at = Utc::now() - Span::minutes(1);
            let record = serde_json::json!({
                "type":"PLANNER_RESPONSE", "status":"DONE", "step_index":3, "created_at":at,
                "model":"gemini-4-neon", "input_tokens":80, "cache_read_tokens":12,
                "output_tokens":8, "content":"fixture-body-never-export"
            });
            fs::write(logs.join("transcript.jsonl"), record.to_string()).unwrap();
            let pi = home.path().join(".pi/agent/sessions");
            fs::create_dir_all(&pi).unwrap();
            let request = serde_json::json!({
                "type":"message","id":"fixture-request-never-export","timestamp":at,
                "message":{"role":"assistant","provider":"google-antigravity","model":"gemini-4-carbon",
                    "usage":{"input":10,"cacheRead":0,"cacheWrite":0,"output":1,"totalTokens":11}}
            });
            fs::write(pi.join("session.jsonl"), request.to_string()).unwrap();
            let (_, module) = module_path!().split_once("::").unwrap();
            let name = format!("{module}::antigravity_detects_local_logs_and_refreshes_default_windows_in_an_isolated_profile");
            let output = crate::child_process::background_command(
                &env::current_exe().unwrap().to_string_lossy(),
            )
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("LOCALAPPDATA", home.path())
            .env("ANTIGRAVITY_CLI_PATH", home.path().join("missing/agy.exe"))
            .env_remove("ANTIGRAVITY_STATUSLINE_SNAPSHOT_PATH")
            .env_remove("PI_CODING_AGENT_SESSION_DIR")
            .env_remove("PI_CODING_AGENT_DIR")
            .output()
            .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("running 1 test"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };
        assert_eq!(env::home_dir().unwrap(), PathBuf::from(root));
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::open(&temp.path().join("usage.db")).unwrap());
        let statusline = temp.path().join("statusline.json");
        let runtime = AntigravityProvider::new(
            statusline.clone(),
            temp.path().join("tools"),
            storage.clone(),
            Arc::new(
                PricingStore::new_without_refresh_for_test(temp.path().join("pricing")).unwrap(),
            ),
        );
        let registry = Arc::new(
            ProviderRegistry::new(vec![
                Arc::new(runtime),
                provider("fallback", false, Arc::new(Barrier::new(1))),
            ])
            .unwrap(),
        );
        let detected = tauri::async_runtime::block_on(detect_local_credentials(
            registry.clone(),
            &["antigravity".into()],
        ));
        assert_eq!(detected["antigravity"], CredentialProbeStatus::Detected);
        let now = Utc::now();
        let report = serde_json::json!({"quota":{
            "gemini-5h":{"remaining_fraction":0.5,"reset_time":now + Span::hours(3)},
            "gemini-weekly":{"remaining_fraction":0.75,"reset_time":now + Span::days(6)}
        }});
        fs::write(&statusline, report.to_string()).unwrap();
        let service = Arc::new(ProviderService::new(registry, storage));
        for _ in 0..2 {
            let state = tauri::async_runtime::block_on(service.refresh("antigravity", true));
            assert!(state.error.is_none(), "{:?}", state.error);
            let public = serde_json::to_string(&state).unwrap();
            assert!(!public.contains("never-export") && !public.contains(".gemini"));
            let history = state.snapshot.unwrap().usage;
            for (period, share) in [
                (history.session_cycle.unwrap(), 0.5),
                (history.weekly_cycle.unwrap(), 0.25),
            ] {
                assert_eq!(period.tokens, 111);
                assert!(period.estimate_complete);
                let cost = period.estimated_cost_usd.unwrap();
                assert!(
                    cost > 0.0
                        && (period.estimated_limit_usd.unwrap() * share - cost).abs() < 1e-12
                );
            }
        }
    }

    #[test]
    fn credential_probes_run_concurrently_and_return_only_hits() {
        let barrier = Arc::new(Barrier::new(2));
        let registry = Arc::new(
            ProviderRegistry::new(vec![
                provider("first", true, barrier.clone()),
                provider("second", false, barrier),
            ])
            .unwrap(),
        );
        let ids = vec!["first".to_owned(), "second".to_owned()];

        let detected = tauri::async_runtime::block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                detect_local_credentials(registry, &ids),
            )
            .await
            .expect("credential probes should overlap")
        });

        assert_eq!(
            detected.get("first"),
            Some(&CredentialProbeStatus::Detected)
        );
        assert_eq!(detected.get("second"), Some(&CredentialProbeStatus::Absent));
    }

    struct SlowProvider {
        definition: ProviderDefinition,
    }

    impl UsageProvider for SlowProvider {
        fn definition(&self) -> ProviderDefinition {
            self.definition.clone()
        }

        fn has_local_credentials(&self) -> bool {
            std::thread::sleep(std::time::Duration::from_millis(100));
            true
        }

        fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
            unreachable!()
        }
    }

    #[test]
    fn stalled_credential_probe_does_not_hold_up_detection() {
        let definition = provider("slow", false, Arc::new(Barrier::new(1))).definition();
        let registry =
            Arc::new(ProviderRegistry::new(vec![Arc::new(SlowProvider { definition })]).unwrap());
        let ids = vec!["slow".to_owned()];

        let detected = tauri::async_runtime::block_on(detect_local_credentials_with_timeout(
            registry,
            &ids,
            std::time::Duration::from_millis(10),
        ));

        assert_eq!(detected.get("slow"), Some(&CredentialProbeStatus::Unknown));
    }

    struct PanickingProvider {
        definition: ProviderDefinition,
    }

    impl UsageProvider for PanickingProvider {
        fn definition(&self) -> ProviderDefinition {
            self.definition.clone()
        }

        fn has_local_credentials(&self) -> bool {
            panic!("probe failed")
        }

        fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
            unreachable!()
        }
    }

    #[test]
    fn failed_credential_probe_is_unknown_instead_of_absent() {
        let definition = provider("failed", false, Arc::new(Barrier::new(1))).definition();
        let registry = Arc::new(
            ProviderRegistry::new(vec![Arc::new(PanickingProvider { definition })]).unwrap(),
        );
        let ids = vec!["failed".to_owned()];

        let detected = tauri::async_runtime::block_on(detect_local_credentials_with_timeout(
            registry,
            &ids,
            std::time::Duration::from_secs(1),
        ));

        assert_eq!(
            detected.get("failed"),
            Some(&CredentialProbeStatus::Unknown)
        );
    }
}
