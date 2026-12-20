use std::{collections::HashMap, sync::Mutex};

use super::{ModelRates, PricingCatalog, PricingSupplement, RequestSpeed, TokenBreakdown};

pub struct ModelPricing {
    pub codex_credit_mode: bool,
    pub supplement: PricingSupplement,
    pub primary: PricingCatalog,
    pub secondary: PricingCatalog,
    memo: Mutex<HashMap<String, Option<ModelRates>>>,
    aliases: Mutex<HashMap<String, Option<usize>>>,
    pub(crate) archive_key: std::sync::OnceLock<String>,
}

impl ModelPricing {
    pub fn new(
        supplement: PricingSupplement,
        primary: PricingCatalog,
        secondary: PricingCatalog,
    ) -> Self {
        Self {
            codex_credit_mode: false,
            supplement,
            primary,
            secondary,
            memo: Mutex::new(HashMap::new()),
            aliases: Mutex::new(HashMap::new()),
            archive_key: std::sync::OnceLock::new(),
        }
    }

    /// The rate card is immutable for a refresh. Reuse the matched rule,
    /// including negative matches, without cloning the model per request.
    pub(crate) fn canonical<'a>(&'a self, model: &'a str) -> &'a str {
        let mut memo = self.aliases.lock().unwrap_or_else(|err| err.into_inner());
        let index = match memo.get(model) {
            Some(index) => *index,
            None => {
                let index = self
                    .supplement
                    .alias_rules
                    .iter()
                    .position(|rule| rule.pattern.is_match(model));
                memo.insert(model.to_owned(), index);
                index
            }
        };
        index.map_or(model, |i| self.supplement.alias_rules[i].canonical.as_str())
    }

    pub fn resolve(&self, model: &str) -> Option<ModelRates> {
        if let Some(cached) = self
            .memo
            .lock()
            .ok()
            .and_then(|memo| memo.get(model).copied())
        {
            return cached;
        }
        let resolved = self.resolve_uncached(model);
        if let Ok(mut memo) = self.memo.lock() {
            memo.insert(model.to_owned(), resolved);
        }
        resolved
    }

    /// Apply time-limited rates to the request timestamp, including when replaying retained usage.
    pub fn estimated_cost_at(
        &self,
        model: &str,
        tokens: TokenBreakdown,
        apply_long_context_rates: bool,
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> Option<f64> {
        let cost = self.estimated_cost(model, tokens, apply_long_context_rates, Some(timestamp))?;
        // Midnight Pacific on 2027-03-01 is 08:00 UTC.
        const GPT_62_ULTRAFAST_LIST_START: i64 = 1_803_888_000;
        if timestamp.timestamp() < GPT_62_ULTRAFAST_LIST_START
            && (tokens.speed == RequestSpeed::Ultrafast || model.contains("-ultrafast"))
        {
            let canonical = self.canonical(model);
            let base = canonical
                .strip_suffix("-ultrafast")
                .or_else(|| canonical.strip_suffix("-fast"))
                .unwrap_or(canonical);
            let ultrafast = tokens.speed == RequestSpeed::Ultrafast
                || (tokens.speed == RequestSpeed::Standard && canonical.ends_with("-ultrafast"));
            if ultrafast && matches!(base, "gpt-6.2-astra" | "gpt-6.2-sol") {
                return Some(cost * (3.0 / 6.0));
            }
        }
        Some(cost)
    }

    #[cfg(test)]
    pub fn estimated_cost_dollars(
        &self,
        model: &str,
        tokens: TokenBreakdown,
        apply_long_context_rates: bool,
    ) -> Option<f64> {
        self.estimated_cost(model, tokens, apply_long_context_rates, None)
    }

    fn estimated_cost(
        &self,
        model: &str,
        tokens: TokenBreakdown,
        apply_long_context_rates: bool,
        timestamp: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Option<f64> {
        if self.codex_credit_mode {
            return super::codex_credits::equivalent_usd_at(self, model, tokens, timestamp);
        }
        let canonical = self.canonical(model);
        if canonical.ends_with("-ultrafast") {
            self.resolve(canonical)?;
        }
        // A tier is a request speed, not an additional premium on a speed slug.
        // Explicit nonstandard speed overrides a suffix; Standard keeps slug pricing.
        let rate_model = if tokens.speed == RequestSpeed::Ultrafast {
            canonical
                .strip_suffix("-ultrafast")
                .or_else(|| canonical.strip_suffix("-fast"))
                .unwrap_or(canonical)
        } else if tokens.speed == RequestSpeed::Fast {
            canonical.strip_suffix("-ultrafast").unwrap_or(canonical)
        } else {
            canonical
        };
        let mut rates = self.resolve(if rate_model == canonical {
            model
        } else {
            rate_model
        })?;
        if let Some(timestamp) = timestamp {
            rates = Self::api_rates_at(rate_model, rates, timestamp);
        }
        if rates.fast_multiplier == 1.0
            && !rate_model.ends_with("-fast")
            && !rate_model.ends_with("-ultrafast")
        {
            rates.fast_multiplier = self.supplement.fast_multiplier(rate_model).unwrap_or(1.0);
        }
        rates.cost_dollars(tokens, apply_long_context_rates)
    }

    pub(crate) fn api_rates_at(
        model: &str,
        mut rates: ModelRates,
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> ModelRates {
        use super::codex_credits::{LUNA_TERRA_PRICE_CUT, SOL_PROMOTION_START};

        // Google publishes a calendar date without a time zone. Use the request's UTC day.
        const GEMINI_STANDARD_START: chrono::NaiveDate =
            chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        if matches!(model, "gemini-4-carbon" | "gemini-4-argon")
            && timestamp.date_naive() < GEMINI_STANDARD_START
        {
            return rates.scaled(0.5);
        }
        const GEMINI_FLASH_STANDARD_START: chrono::NaiveDate =
            chrono::NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        if matches!(model, "gemini-3.8-flash" | "gemini-3.6-flash")
            && timestamp.date_naive() < GEMINI_FLASH_STANDARD_START
        {
            return rates.scaled(0.5);
        }
        let base = model.strip_suffix("-fast").unwrap_or(model);
        if !matches!(base, "gpt-5.6-sol" | "gpt-5.6-luna" | "gpt-5.6-terra") {
            return rates;
        }
        // OpenAI publishes calendar dates; estimate by the UTC day.
        let date = timestamp.date_naive();
        const SOL_LIST_RESUMES: chrono::NaiveDate =
            chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let (input_factor, output_factor) = match base {
            // https://developers.openai.com/api/docs/changelog
            "gpt-5.6-sol" if (SOL_PROMOTION_START..SOL_LIST_RESUMES).contains(&date) => {
                (4.0 / 5.0, 20.0 / 30.0)
            }
            // https://openai.com/index/advancing-the-price-performance-frontier-with-gpt-5-6/
            "gpt-5.6-luna" if date < LUNA_TERRA_PRICE_CUT => (5.0, 5.0),
            "gpt-5.6-terra" if date < LUNA_TERRA_PRICE_CUT => (1.25, 1.25),
            _ => return rates,
        };
        rates.input_per_million *= input_factor;
        rates.cache_read_per_million *= input_factor;
        rates.cache_write_per_million *= input_factor;
        rates.output_per_million *= output_factor;
        for rate in [
            &mut rates.input_above_200k_per_million,
            &mut rates.cache_read_above_200k_per_million,
            &mut rates.cache_write_above_200k_per_million,
        ]
        .into_iter()
        .flatten()
        {
            *rate *= input_factor;
        }
        if let Some(rate) = &mut rates.output_above_200k_per_million {
            *rate *= output_factor;
        }
        rates
    }

    /// Returns the stable display family used for provider exports that contain one slug per model
    /// variant. Alias rules are the same source of truth used for pricing; fast variants fold into
    /// their base family without guessing at otherwise unknown names.
    pub fn display_family(&self, model: &str) -> String {
        let canonical = self.canonical(model);
        canonical
            .strip_suffix("-ultrafast")
            .or_else(|| canonical.strip_suffix("-fast"))
            .filter(|base| !base.is_empty() && self.resolve(canonical).is_some())
            .unwrap_or(canonical)
            .to_owned()
    }

    fn resolve_uncached(&self, model: &str) -> Option<ModelRates> {
        if let Some(canonical) = self.supplement.canonical_name(model) {
            if canonical != model {
                return self.lookup(canonical).or_else(|| self.lookup(model));
            }
        }
        self.lookup(model)
    }

    fn lookup(&self, name: &str) -> Option<ModelRates> {
        if let Some(base) = name.strip_suffix("-ultrafast") {
            // Only explicitly configured bases support this tier. Never fuzzy-match
            // an unknown Ultrafast suffix onto a standard catalog entry.
            let rates = self.supplement.pricing.get(base)?;
            return Some(rates.scaled(rates.ultrafast_multiplier?));
        }
        if let Some(rates) = self.supplement.pricing.get(name) {
            return Some(*rates);
        }
        // A supplement's explicit Fast price coverage limit must not be bypassed
        // by an exact Fast entry from an older disk catalog.
        if name.strip_suffix("-fast").is_some_and(|base| {
            self.supplement
                .pricing
                .get(base)
                .is_some_and(|rates| rates.fast_max_priced_prompt_tokens.is_some())
        }) {
            if let Some(rates) = self.fast_variant(name) {
                return Some(rates);
            }
        }
        if let Some((_, rates)) = self.primary.find_exact(name) {
            return Some(rates);
        }
        if let Some(rates) = self.fast_variant(name) {
            return Some(rates);
        }
        if name.ends_with("-fast") {
            return self.secondary.find_exact(name).map(|(_, rates)| rates);
        }
        if let Some((_, rates)) = self.primary.find_fuzzy(name) {
            return Some(rates);
        }
        self.secondary.find_exact(name).map(|(_, rates)| rates)
    }

    fn fast_variant(&self, name: &str) -> Option<ModelRates> {
        let base = name.strip_suffix("-fast")?;
        if base.is_empty() {
            return None;
        }
        let (key, rates) = self.base_entry(base)?;
        let multiplier = if rates.fast_multiplier != 1.0 {
            rates.fast_multiplier
        } else {
            self.supplement
                .fast_multiplier(key)
                .or_else(|| self.supplement.fast_multiplier(base))?
        };
        let mut fast = rates.scaled(multiplier);
        fast.max_priced_prompt_tokens = match (
            rates.max_priced_prompt_tokens,
            rates.fast_max_priced_prompt_tokens,
        ) {
            (Some(base), Some(speed)) => Some(base.min(speed)),
            (base, speed) => base.or(speed),
        };
        Some(fast)
    }

    fn base_entry<'a>(&'a self, base: &'a str) -> Option<(&'a str, ModelRates)> {
        if let Some(rates) = self.supplement.pricing.get(base) {
            return Some((base, *rates));
        }
        self.primary
            .find_exact(base)
            .or_else(|| self.primary.find_fuzzy(base))
            .or_else(|| self.secondary.find_exact(base))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::ModelPricing;
    use crate::pricing::{
        ModelRates, PricingCatalog, PricingSupplement, RequestSpeed, TokenBreakdown,
    };

    fn rates(input: f64, output: f64) -> ModelRates {
        ModelRates::new(input, output)
    }

    fn pricing(
        supplement: Option<&str>,
        primary: &[(&str, ModelRates)],
        secondary: &[(&str, ModelRates)],
    ) -> ModelPricing {
        ModelPricing::new(
            supplement
                .map(|json| PricingSupplement::decode(json.as_bytes()).unwrap())
                .unwrap_or_default(),
            PricingCatalog {
                entries: primary
                    .iter()
                    .map(|(name, rates)| ((*name).to_owned(), *rates))
                    .collect::<HashMap<_, _>>(),
                retrieved_at: None,
            },
            PricingCatalog {
                entries: secondary
                    .iter()
                    .map(|(name, rates)| ((*name).to_owned(), *rates))
                    .collect::<HashMap<_, _>>(),
                retrieved_at: None,
            },
        )
    }

    #[test]
    fn supplement_alias_and_precedence_follow_contract() {
        let supplement = r#"{
          "pricing":{"auto":{"input_per_million":1.25,"output_per_million":6}},
          "alias_rules":[{"pattern":"^claude-4\\.5-sonnet(?:-thinking)?$","canonical":"claude-sonnet-4-5"}]
        }"#;
        let model_pricing = pricing(
            Some(supplement),
            &[
                ("auto", rates(99.0, 99.0)),
                ("claude-sonnet-4-5", rates(3.0, 15.0)),
            ],
            &[],
        );
        assert_eq!(
            model_pricing.resolve("auto").unwrap().input_per_million,
            1.25
        );
        assert_eq!(
            model_pricing
                .resolve("claude-4.5-sonnet-thinking")
                .unwrap()
                .input_per_million,
            3.0
        );
    }

    #[test]
    fn alias_miss_falls_back_to_raw_name() {
        let supplement =
            r#"{"pricing":{},"alias_rules":[{"pattern":"^gpt-x$","canonical":"missing"}]}"#;
        let model_pricing = pricing(Some(supplement), &[("gpt-x", rates(1.0, 2.0))], &[]);
        assert_eq!(
            model_pricing.resolve("gpt-x").unwrap().input_per_million,
            1.0
        );
    }

    #[test]
    fn fast_variant_requires_a_multiplier_or_secondary_exact_rate() {
        let no_multiplier = pricing(None, &[("gpt-9", rates(1.0, 2.0))], &[]);
        assert!(no_multiplier.resolve("gpt-9-fast").is_none());

        let supplement = r#"{"pricing":{},"fast_multipliers":{"gpt-5.5":2.5},"alias_rules":[]}"#;
        let with_multiplier = pricing(
            Some(supplement),
            &[("gpt-5.5-20260423", rates(5.0, 30.0))],
            &[],
        );
        assert_eq!(
            with_multiplier
                .resolve("gpt-5.5-fast")
                .unwrap()
                .input_per_million,
            12.5
        );

        let secondary = pricing(
            None,
            &[("gpt-9", rates(1.0, 2.0))],
            &[("gpt-9-fast", rates(2.5, 5.0))],
        );
        assert_eq!(
            secondary.resolve("gpt-9-fast").unwrap().input_per_million,
            2.5
        );
    }

    #[test]
    fn fast_price_limits_override_stale_exact_entries_without_changing_other_precedence() {
        for (coverage, expected) in [
            ("", 99.0),
            (",\"fast_max_priced_prompt_tokens\":272000", 4.0),
        ] {
            let supplement = format!(
                "{{\"pricing\":{{\"gpt-9\":{{\"input_per_million\":2,\"output_per_million\":10{coverage}}}}},\"fast_multipliers\":{{\"gpt-9\":2}}}}"
            );
            let pricing = pricing(Some(&supplement), &[("gpt-9-fast", rates(99.0, 99.0))], &[]);
            assert_eq!(
                pricing.resolve("gpt-9-fast").unwrap().input_per_million,
                expected
            );
            let tokens = TokenBreakdown {
                input: 272_001,
                ..Default::default()
            };
            let cost = pricing.estimated_cost_dollars("gpt-9-fast", tokens, false);
            assert_eq!(cost.is_none(), !coverage.is_empty());
        }
    }

    #[test]
    fn unknown_model_cost_is_none() {
        let model_pricing = pricing(None, &[], &[]);
        assert!(model_pricing
            .estimated_cost_dollars(
                "mystery",
                TokenBreakdown {
                    input: 100,
                    ..TokenBreakdown::default()
                },
                true,
            )
            .is_none());
    }

    #[test]
    fn secondary_catalog_is_exact_only() {
        let model_pricing = pricing(
            None,
            &[],
            &[("provider/secondary-model-20260715", rates(1.0, 2.0))],
        );
        assert!(model_pricing
            .resolve("provider/secondary-model-20260715")
            .is_some());
        assert!(model_pricing.resolve("secondary-model").is_none());
    }

    #[test]
    fn historical_opus_fast_alias_survives_catalog_retirement() {
        let pricing = ModelPricing::new(
            PricingSupplement::decode(include_bytes!("../../resources/pricing_supplement.json"))
                .unwrap(),
            PricingCatalog::default(),
            PricingCatalog::default(),
        );
        let cost = pricing
            .estimated_cost_dollars(
                "claude-4.6-opus-max-thinking-fast",
                TokenBreakdown {
                    input: 1_000_000,
                    cache_write_5m: 1_000_000,
                    cache_write_1h: 1_000_000,
                    cache_write_12h: 0,
                    cache_read: 1_000_000,
                    output: 1_000_000,
                    speed: RequestSpeed::Fast,
                },
                true,
            )
            .unwrap();
        // Historical Fast rates include the premium once, across the full context window.
        assert!((cost - 280.5).abs() < 1e-9);
    }

    #[test]
    fn sol_6_1_log_aliases_keep_the_new_cache_discount_and_fast_prices() {
        let pricing = crate::pricing::test_bundled_pricing();
        let tokens = TokenBreakdown {
            input: 100_000,
            cache_write_5m: 120_000,
            cache_read: 52_000,
            output: 10_000,
            ..Default::default()
        };
        for model in [
            "gpt-6.1-sol",
            "openai/gpt-6.1-sol-high",
            "openai-codex/gpt-6.1-sol-max",
            "gpt-6.1-sol-20260930-ultra",
        ] {
            let cost = pricing.estimated_cost_dollars(model, tokens, true).unwrap();
            assert!((cost - 0.6052).abs() < 1e-9, "{model}: {cost}");
            assert_eq!(pricing.display_family(model), "gpt-6.1-sol");
        }
        for model in [
            "gpt-6.1-sol-fast",
            "openai-codex/gpt-6.1-sol-high-fast",
            "openai/gpt-6.1-sol-fast-max",
        ] {
            let cost = pricing
                .estimated_cost_dollars(
                    model,
                    TokenBreakdown {
                        speed: RequestSpeed::Fast,
                        ..tokens
                    },
                    true,
                )
                .unwrap();
            assert!((cost - 1.2104).abs() < 1e-9, "{model}: {cost}");
        }
        assert_eq!(
            pricing.resolve("gpt-6-sol").unwrap().cache_read_per_million,
            0.2
        );
    }

    #[test]
    fn sol_6_1_combined_prompt_boundary_reprices_the_whole_request() {
        let pricing = crate::pricing::test_bundled_pricing();
        let tokens = TokenBreakdown {
            input: 100_000,
            cache_write_5m: 120_000,
            cache_read: 52_001,
            output: 10_000,
            ..Default::default()
        };
        for (long_context, fast, expected) in [
            (false, false, 0.6052001),
            (true, false, 1.1604002),
            (true, true, 2.3208004),
        ] {
            let cost = pricing
                .estimated_cost_dollars(
                    "gpt-6.1-sol",
                    TokenBreakdown {
                        speed: if fast {
                            RequestSpeed::Fast
                        } else {
                            RequestSpeed::Standard
                        },
                        ..tokens
                    },
                    long_context,
                )
                .unwrap();
            assert!(
                (cost - expected).abs() < 1e-9,
                "{long_context}/{fast}: {cost}"
            );
        }
    }

    #[test]
    fn sol_6_1_credit_mode_prices_writes_as_input_without_api_premiums() {
        let mut pricing = crate::pricing::test_bundled_pricing();
        pricing.codex_credit_mode = true;
        let tokens = TokenBreakdown {
            input: 1_000_000,
            cache_read: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            cache_write_12h: 1_000_000,
            output: 1_000_000,
            ..Default::default()
        };
        assert_eq!(
            pricing.estimated_cost_dollars("openai-codex/gpt-6.1-sol-high", tokens, true),
            Some(18.1)
        );
        assert_eq!(
            pricing.estimated_cost_dollars(
                "gpt-6.1-sol-ultra-fast",
                TokenBreakdown {
                    speed: RequestSpeed::Fast,
                    ..tokens
                },
                true
            ),
            Some(36.2)
        );
        let ultrafast = pricing
            .estimated_cost_dollars("gpt-6.1-sol-ultrafast", tokens, true)
            .unwrap();
        assert!((ultrafast - 108.6).abs() < 1e-9);
        assert!(pricing
            .estimated_cost_dollars("gpt-6.1-sol-none", tokens, true)
            .is_none());
    }

    #[test]
    fn terra_6_1_aliases_and_prompt_boundary_keep_api_fast_and_retention_rates() {
        let pricing = crate::pricing::test_bundled_pricing();
        let tokens = TokenBreakdown {
            input: 100_000,
            cache_write_5m: 100_000,
            cache_write_12h: 20_000,
            cache_read: 52_000,
            output: 10_000,
            ..Default::default()
        };
        for model in [
            "gpt-6.1-terra",
            "openai/gpt-6.1-terra-none",
            "openai-codex/gpt-6.1-terra-high",
            "gpt-6.1-terra-20261028-max",
            "gpt-6.1-terra-2026-10-28-xhigh",
        ] {
            let cost = pricing.estimated_cost_dollars(model, tokens, true).unwrap();
            assert!((cost - 0.3276).abs() < 1e-9, "{model}: {cost}");
            assert_eq!(pricing.display_family(model), "gpt-6.1-terra");
        }
        let above_boundary = TokenBreakdown {
            cache_read: 52_001,
            ..tokens
        };
        for (model, speed, long_context, expected) in [
            ("gpt-6.1-terra", RequestSpeed::Standard, false, 0.32760005),
            ("gpt-6.1-terra", RequestSpeed::Standard, true, 0.6302001),
            ("gpt-6.1-terra", RequestSpeed::Fast, true, 1.2604002),
            (
                "openai-codex/gpt-6.1-terra-high-fast",
                RequestSpeed::Fast,
                true,
                1.2604002,
            ),
            (
                "openai/gpt-6.1-terra-2026-10-28-fast-max",
                RequestSpeed::Standard,
                true,
                1.2604002,
            ),
        ] {
            let cost = pricing
                .estimated_cost_dollars(
                    model,
                    TokenBreakdown {
                        speed,
                        ..above_boundary
                    },
                    long_context,
                )
                .unwrap();
            assert!((cost - expected).abs() < 1e-9, "{model}: {cost}");
        }
    }

    #[test]
    fn terra_6_1_credits_are_independent_and_unpublished_ultrafast_stays_unknown() {
        let mut pricing = crate::pricing::test_bundled_pricing();
        let tokens = TokenBreakdown {
            input: 1_000_000,
            cache_read: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            cache_write_12h: 1_000_000,
            output: 1_000_000,
            ..Default::default()
        };
        for credit_mode in [false, true] {
            pricing.codex_credit_mode = credit_mode;
            for model in [
                "gpt-6.1-terra-ultra",
                "gpt-6.1-terra-ultrafast",
                "openai-codex/gpt-6.1-terra-high-ultrafast",
                "openai/gpt-6.1-terra-ultrafast-none",
            ] {
                assert_eq!(pricing.estimated_cost_dollars(model, tokens, true), None);
            }
            assert_eq!(
                pricing.estimated_cost_dollars(
                    "gpt-6.1-terra",
                    TokenBreakdown {
                        speed: RequestSpeed::Ultrafast,
                        ..tokens
                    },
                    true,
                ),
                None
            );
        }
        assert_eq!(
            pricing.estimated_cost_dollars("openai-codex/gpt-6.1-terra-max", tokens, true),
            Some(9.05)
        );
        assert_eq!(
            pricing.estimated_cost_dollars("gpt-6.1-terra-none-fast", tokens, true),
            Some(18.1)
        );
    }
}
