use std::{collections::HashMap, sync::Mutex};

use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::Value;

use super::{auth::CodexAuthState, client::CodexClient, CodexError, ResetCreditSubject};

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ResetClaimOutcome {
    Success,
    NothingToReset,
    NoCredit,
    Failed,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ResetClaimExpiry {
    Legacy(DateTime<Utc>),
    Presented {
        expiry: DateTime<Utc>,
        subject: ResetCreditSubject,
    },
}

// Index by the upstream idempotency ID to reject reuse with a different binding.
type MatchedCreditIds = HashMap<String, (ResetClaimExpiry, String)>;

pub struct CodexResetClaimService {
    client: CodexClient,
    matched_credit_ids: Mutex<MatchedCreditIds>,
}

impl CodexResetClaimService {
    pub fn new() -> Result<Self, CodexError> {
        Ok(Self {
            client: CodexClient::new()?,
            matched_credit_ids: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn claim(
        &self,
        expiry: ResetClaimExpiry,
        redeem_request_id: &str,
    ) -> ResetClaimOutcome {
        self.claim_with_candidates(expiry, redeem_request_id, CodexAuthState::load_candidates)
    }

    fn claim_with_candidates(
        &self,
        expiry: ResetClaimExpiry,
        redeem_request_id: &str,
        load_candidates: impl FnOnce() -> Result<Vec<CodexAuthState>, CodexError>,
    ) -> ResetClaimOutcome {
        let redeem_request_id = redeem_request_id.trim();
        if redeem_request_id.is_empty() || redeem_request_id.len() > 128 {
            return ResetClaimOutcome::Failed;
        }
        let cached_credit_id = {
            let Ok(cache) = self.matched_credit_ids.lock() else {
                return ResetClaimOutcome::Failed;
            };
            match bound_credit_id(&cache, redeem_request_id, &expiry) {
                Ok(id) => id.map(str::to_owned),
                Err(outcome) => return outcome,
            }
        };
        let mut candidates = match load_candidates() {
            Ok(candidates) => candidates,
            Err(_) => {
                crate::app_error!("provider:codex", "reset claim has no usable credentials");
                return ResetClaimOutcome::Failed;
            }
        };
        if let ResetClaimExpiry::Presented { subject, .. } = &expiry {
            // Filter once so both the list and every consume attempt use the authorized account.
            candidates.retain(|candidate| {
                ResetCreditSubject::from_auth(candidate).as_ref() == Some(subject)
            });
        }

        let (credit_id, preferred_index) = if let Some(credit_id) = cached_credit_id {
            (credit_id, None)
        } else {
            let mut matched = None;
            for (index, candidate) in candidates.iter().enumerate() {
                let response = match self
                    .client
                    .fetch_reset_credits(&candidate.access_token, candidate.account_id.as_deref())
                {
                    Ok(response) => response,
                    Err(_) => {
                        crate::app_error!("provider:codex", "reset claim list request failed");
                        return ResetClaimOutcome::Failed;
                    }
                };
                if matches!(
                    response.status,
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ) {
                    continue;
                }
                if !response.status.is_success() || !response.body.is_object() {
                    crate::app_error!(
                        "provider:codex",
                        "reset claim list request returned HTTP {}",
                        response.status.as_u16()
                    );
                    return ResetClaimOutcome::Failed;
                }
                let Some(credit_id) = credit_id_for_expiry(&response.body, &expiry) else {
                    return ResetClaimOutcome::NoCredit;
                };
                matched = Some((credit_id, index));
                break;
            }
            let Some((credit_id, index)) = matched else {
                return ResetClaimOutcome::Failed;
            };
            let Ok(mut cache) = self.matched_credit_ids.lock() else {
                return ResetClaimOutcome::Failed;
            };
            match bound_credit_id(&cache, redeem_request_id, &expiry) {
                Ok(Some(id)) => (id.to_owned(), None),
                Ok(None) => {
                    if cache.len() >= 256 {
                        cache.clear();
                    }
                    cache.insert(redeem_request_id.to_owned(), (expiry, credit_id.clone()));
                    (credit_id, Some(index))
                }
                Err(outcome) => return outcome,
            }
        };

        let indexes = preferred_index
            .into_iter()
            .chain((0..candidates.len()).filter(|index| Some(*index) != preferred_index));
        for index in indexes {
            let candidate = &candidates[index];
            let response = match self.client.consume_reset_credit(
                &candidate.access_token,
                candidate.account_id.as_deref(),
                &credit_id,
                redeem_request_id,
            ) {
                Ok(response) => response,
                Err(_) => {
                    crate::app_error!("provider:codex", "reset claim consume request failed");
                    return ResetClaimOutcome::Failed;
                }
            };
            if matches!(
                response.status,
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ) {
                continue;
            }
            let outcome = outcome_from_consume(response.status, &response.body);
            if outcome == ResetClaimOutcome::Failed {
                crate::app_error!(
                    "provider:codex",
                    "reset claim consume returned an unsupported response (HTTP {})",
                    response.status.as_u16()
                );
            }
            return outcome;
        }
        ResetClaimOutcome::Failed
    }
}

fn bound_credit_id<'a>(
    cache: &'a MatchedCreditIds,
    redeem_request_id: &str,
    expiry: &ResetClaimExpiry,
) -> Result<Option<&'a str>, ResetClaimOutcome> {
    match cache.get(redeem_request_id) {
        Some((bound_expiry, id)) if bound_expiry == expiry => Ok(Some(id)),
        Some(_) => Err(ResetClaimOutcome::Failed),
        None => Ok(None),
    }
}

fn credit_id_for_expiry(body: &Value, expiry: &ResetClaimExpiry) -> Option<String> {
    body.get("credits")?.as_array()?.iter().find_map(|credit| {
        if credit
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| status != "available")
        {
            return None;
        }
        let value = credit.get("expires_at")?;
        let matches = match expiry {
            ResetClaimExpiry::Legacy(expiry) => {
                parse_expiry(value)?
                    .signed_duration_since(*expiry)
                    .num_milliseconds()
                    .abs()
                    < 1_000
            }
            ResetClaimExpiry::Presented { expiry, .. } => {
                super::mapper::parse_expiry(Some(value))? == *expiry
            }
        };
        if !matches {
            return None;
        }
        credit.get("id")?.as_str().map(str::to_owned)
    })
}

fn parse_expiry(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(text) = value.as_str() {
        return DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|date| date.to_utc());
    }
    let seconds = value.as_f64().filter(|value| value.is_finite())?;
    DateTime::from_timestamp_millis((seconds * 1_000.0).round() as i64)
}

fn outcome_from_consume(status: StatusCode, body: &Value) -> ResetClaimOutcome {
    if !status.is_success() {
        return ResetClaimOutcome::Failed;
    }
    match body.get("code").and_then(Value::as_str) {
        Some("reset" | "already_redeemed") => ResetClaimOutcome::Success,
        Some("nothing_to_reset") => ResetClaimOutcome::NothingToReset,
        Some("no_credit") => ResetClaimOutcome::NoCredit,
        _ => ResetClaimOutcome::Failed,
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeZone, Utc};
    use reqwest::StatusCode;
    use serde_json::{json, Value};

    use super::{
        bound_credit_id, credit_id_for_expiry, outcome_from_consume, CodexAuthState,
        CodexResetClaimService, MatchedCreditIds, ResetClaimExpiry, ResetClaimOutcome,
        ResetCreditSubject,
    };
    use crate::providers::codex::client::test_support::{header, TestServer};

    fn fixture_expiry() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 20, 12, 0, 0).unwrap()
    }

    fn presented(expiry: DateTime<Utc>, identity: &str) -> ResetClaimExpiry {
        ResetClaimExpiry::Presented {
            expiry,
            subject: ResetCreditSubject::synthetic(identity),
        }
    }

    fn credits(credit_id: &str) -> Value {
        json!({"credits": [{"id": credit_id, "expires_at": fixture_expiry().timestamp()}]})
    }

    fn test_service(server: &TestServer) -> CodexResetClaimService {
        CodexResetClaimService {
            client: server.client(),
            matched_credit_ids: Default::default(),
        }
    }

    fn claim_as(
        service: &CodexResetClaimService,
        subject: &str,
        redeem_request_id: &str,
        candidates: Vec<CodexAuthState>,
    ) -> ResetClaimOutcome {
        service.claim_with_candidates(
            presented(fixture_expiry(), subject),
            redeem_request_id,
            || Ok(candidates),
        )
    }

    fn request_body(request: &str) -> Value {
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn matches_only_an_available_credit_at_the_selected_expiry() {
        let expiry = fixture_expiry();
        let body = json!({"credits": [
            {"id": "consumed", "status": "consumed", "expires_at": expiry.timestamp()},
            {"id": "chosen", "expires_at": "2026-07-20T12:00:00.500Z"},
            {"id": "later", "status": "available", "expires_at": expiry.timestamp() + 60}
        ]});

        assert_eq!(
            credit_id_for_expiry(&body, &ResetClaimExpiry::Legacy(expiry)).as_deref(),
            Some("chosen")
        );
    }

    #[test]
    fn presented_expiry_never_matches_a_nearby_credit() {
        let selected = fixture_expiry();
        let expiry = presented(selected, "account-a");
        let nearby = json!({"id": "nearby", "expires_at": "2026-07-20T12:00:00.500Z"});
        assert_eq!(
            credit_id_for_expiry(&json!({"credits": [nearby.clone()]}), &expiry),
            None
        );
        let body = json!({"credits": [
            nearby,
            {"id": "presented", "expires_at": selected.timestamp()}
        ]});
        assert_eq!(
            credit_id_for_expiry(&body, &expiry).as_deref(),
            Some("presented")
        );
    }

    #[test]
    fn retries_cannot_reuse_another_expiry_or_matching_modes_credit() {
        let expiry = fixture_expiry();
        let later = expiry + chrono::TimeDelta::minutes(1);
        let cache = MatchedCreditIds::from([
            (
                "legacy".to_owned(),
                (ResetClaimExpiry::Legacy(expiry), "legacy-credit".to_owned()),
            ),
            (
                "detail".to_owned(),
                (presented(expiry, "account-a"), "selected-credit".to_owned()),
            ),
        ]);
        assert_eq!(
            bound_credit_id(&cache, "detail", &presented(expiry, "account-a")),
            Ok(Some("selected-credit"))
        );
        assert_eq!(
            bound_credit_id(&cache, "detail", &presented(later, "account-a")),
            Err(ResetClaimOutcome::Failed)
        );
        assert_eq!(
            bound_credit_id(&cache, "legacy", &presented(expiry, "account-a")),
            Err(ResetClaimOutcome::Failed)
        );
    }

    #[test]
    fn presented_claim_only_lists_and_consumes_for_the_displayed_account() {
        let server = TestServer::start(|request| {
            if request.starts_with("GET ") {
                let credit_id = if header(request, "ChatGPT-Account-Id") == Some("account-a") {
                    "credit-a"
                } else {
                    "credit-b"
                };
                (StatusCode::OK, credits(credit_id))
            } else {
                (StatusCode::OK, json!({"code": "reset"}))
            }
        });
        let service = test_service(&server);
        let a = CodexAuthState::synthetic("access-a", Some("account-a"));
        let b = CodexAuthState::synthetic("access-b", Some("account-b"));
        let unknown = CodexAuthState::synthetic("unresolved", None);

        assert_eq!(
            claim_as(
                &service,
                "account-a",
                "without-a",
                vec![b.clone(), unknown.clone()]
            ),
            ResetClaimOutcome::Failed
        );
        assert_eq!(
            claim_as(&service, "account-a", "with-a", vec![b, unknown, a]),
            ResetClaimOutcome::Success
        );

        let requests = server.finish();
        let [list, consume] = requests.as_slice() else {
            panic!("expected exactly one list and one consume");
        };
        assert!(list.starts_with("GET /reset-credits "));
        assert!(consume.starts_with("POST /reset-credits/consume "));
        for request in [list, consume] {
            assert_eq!(header(request, "Authorization"), Some("Bearer access-a"));
            assert_eq!(header(request, "ChatGPT-Account-Id"), Some("account-a"));
        }
        assert_eq!(request_body(consume)["credit_id"], "credit-a");
    }

    #[test]
    fn unauthorized_presented_list_or_consume_does_not_try_another_account() {
        for list_is_unauthorized in [true, false] {
            let server = TestServer::start(move |request| {
                let is_list = request.starts_with("GET ");
                if header(request, "ChatGPT-Account-Id") == Some("account-a")
                    && is_list == list_is_unauthorized
                {
                    (StatusCode::UNAUTHORIZED, json!({}))
                } else if is_list {
                    (StatusCode::OK, credits("available"))
                } else {
                    (StatusCode::OK, json!({"code": "reset"}))
                }
            });
            let service = test_service(&server);
            let a = CodexAuthState::synthetic("access-a", Some("account-a"));
            let b = CodexAuthState::synthetic("access-b", Some("account-b"));

            assert_eq!(
                claim_as(&service, "account-a", "unauthorized", vec![a, b]),
                ResetClaimOutcome::Failed
            );
            let requests = server.finish();
            assert_eq!(requests.len(), if list_is_unauthorized { 1 } else { 2 });
            assert!(requests
                .iter()
                .all(|request| { header(request, "Authorization") == Some("Bearer access-a") }));
        }
    }

    #[test]
    fn a_cached_credit_retries_only_with_the_original_subject() {
        let mut first_consume = true;
        let server = TestServer::start(move |request| {
            if request.starts_with("GET ") {
                (StatusCode::OK, credits("credit-to-retry"))
            } else if std::mem::take(&mut first_consume) {
                (StatusCode::BAD_GATEWAY, json!({}))
            } else {
                (StatusCode::OK, json!({"code": "already_redeemed"}))
            }
        });
        let service = test_service(&server);
        let a = CodexAuthState::synthetic("access-a", Some("account-a"));
        let b = CodexAuthState::synthetic("access-b", Some("account-b"));
        let rotated_a = CodexAuthState::synthetic("new-access-a", Some("account-a"));
        let redeem = "retry-same-id";

        assert_eq!(
            claim_as(&service, "account-a", redeem, vec![a]),
            ResetClaimOutcome::Failed
        );
        assert_eq!(
            claim_as(&service, "account-b", redeem, vec![b.clone()]),
            ResetClaimOutcome::Failed
        );
        assert_eq!(
            claim_as(&service, "account-a", redeem, vec![b.clone()]),
            ResetClaimOutcome::Failed
        );
        assert_eq!(
            claim_as(&service, "account-a", redeem, vec![b, rotated_a]),
            ResetClaimOutcome::Success
        );

        let requests = server.finish();
        let [list, first_consume, retry] = requests.as_slice() else {
            panic!("expected one list and exactly two consume attempts");
        };
        assert!(list.starts_with("GET /reset-credits "));
        for (request, bearer) in [
            (first_consume, "Bearer access-a"),
            (retry, "Bearer new-access-a"),
        ] {
            assert!(request.starts_with("POST /reset-credits/consume "));
            assert_eq!(header(request, "Authorization"), Some(bearer));
            assert_eq!(header(request, "ChatGPT-Account-Id"), Some("account-a"));
            assert_eq!(
                request_body(request),
                json!({"credit_id": "credit-to-retry", "redeem_request_id": redeem})
            );
        }
    }

    #[test]
    fn maps_idempotent_consume_codes_and_rejects_unknown_responses() {
        for code in ["reset", "already_redeemed"] {
            assert_eq!(
                outcome_from_consume(StatusCode::OK, &json!({"code": code})),
                ResetClaimOutcome::Success
            );
        }
        assert_eq!(
            outcome_from_consume(StatusCode::OK, &json!({"code": "nothing_to_reset"})),
            ResetClaimOutcome::NothingToReset
        );
        assert_eq!(
            outcome_from_consume(StatusCode::OK, &json!({"code": "no_credit"})),
            ResetClaimOutcome::NoCredit
        );
        assert_eq!(
            outcome_from_consume(StatusCode::BAD_GATEWAY, &json!({"code": "reset"})),
            ResetClaimOutcome::Failed
        );
    }
}
