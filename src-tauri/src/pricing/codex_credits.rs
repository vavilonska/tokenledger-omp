//! Codex purchased-credit rate card; currently listed rates verified 2026-12-20:
//! https://learn.chatgpt.com/docs/pricing#token-rates
//! https://learn.chatgpt.com/docs/agent-configuration/speed
//! Kept separate from API catalogs, promotions, Batch/Flex and API Fast rates.
//! Fast uses 2x purchased credits/PAYG, not the 2.5x included-subscription multiplier.
//! Ultrafast uses 6x purchased credits/PAYG on Astra and Sol 6.1, not included quota's 8x.
use chrono::{DateTime, NaiveDate, Utc};

use super::{ModelPricing, RequestSpeed, TokenBreakdown};

pub const CREDITS_PER_USD: f64 = 25.0;
pub(super) const LUNA_TERRA_PRICE_CUT: NaiveDate = NaiveDate::from_ymd_opt(2026, 7, 30).unwrap();
pub(super) const SOL_PROMOTION_START: NaiveDate = NaiveDate::from_ymd_opt(2026, 8, 21).unwrap();
const SOL_PROMOTION_GUARANTEED_END: NaiveDate = NaiveDate::from_ymd_opt(2026, 11, 21).unwrap();
const SOL_LIST_VERIFIED: NaiveDate = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();

/// Returns USD equivalent at the user's anchor (2,500 credits = $100).
/// Only published credit rates are supported. Spark/unlisted models remain unknown.
pub fn equivalent_usd(pricing: &ModelPricing, model: &str, tokens: TokenBreakdown) -> Option<f64> {
    equivalent_usd_at(pricing, model, tokens, None)
}

pub(super) fn equivalent_usd_at(
    pricing: &ModelPricing,
    model: &str,
    tokens: TokenBreakdown,
    timestamp: Option<DateTime<Utc>>,
) -> Option<f64> {
    let canonical = pricing.canonical(model);
    let (base, speed) = if let Some(base) = canonical.strip_suffix("-ultrafast") {
        (
            base,
            if tokens.speed == RequestSpeed::Standard {
                RequestSpeed::Ultrafast
            } else {
                tokens.speed
            },
        )
    } else if let Some(base) = canonical.strip_suffix("-fast") {
        (
            base,
            if tokens.speed == RequestSpeed::Ultrafast {
                RequestSpeed::Ultrafast
            } else {
                RequestSpeed::Fast
            },
        )
    } else {
        (canonical, tokens.speed)
    };
    static DATED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"-\d{4}-?\d{2}-?\d{2}$").expect("valid date regex")
    });
    let base = DATED.replace(base, "");
    if canonical.ends_with("-ultrafast")
        && !matches!(
            base.as_ref(),
            "gpt-6-astra" | "gpt-6.1-sol" | "gpt-6.2-astra" | "gpt-6.2-sol"
        )
    {
        return None;
    }
    let (input, cached, output, fast_multiplier) = match base.as_ref() {
        "gpt-6.3-astra" | "gpt-6.2-astra" => (200.0, 10.0, 1000.0, 2.0),
        "gpt-6-astra" => (250.0, 25.0, 1250.0, 2.0),
        "gpt-6.2-sol" | "gpt-6.1-sol" => (50.0, 2.5, 250.0, 2.0),
        "gpt-6.1-terra" => (25.0, 1.25, 125.0, 2.0),
        "gpt-6-sol" => (50.0, 5.0, 250.0, 2.0),
        "gpt-6-luna" => (2.5, 0.25, 12.5, 2.0),
        "gpt-5.6-sol" => match timestamp.map(|time| time.date_naive()) {
            Some(date) if (SOL_PROMOTION_START..=SOL_PROMOTION_GUARANTEED_END).contains(&date) => {
                (100.0, 10.0, 500.0, 2.0)
            }
            // The purchased-credit card does not publish the actual cutoff.
            Some(date) if date > SOL_PROMOTION_GUARANTEED_END && date < SOL_LIST_VERIFIED => {
                return None;
            }
            _ => (125.0, 12.5, 750.0, 2.0),
        },
        // The July announcement does not establish pre-cut purchased-credit token rates.
        "gpt-5.6-terra" | "gpt-5.6-luna"
            if timestamp.is_some_and(|time| time.date_naive() < LUNA_TERRA_PRICE_CUT) =>
        {
            return None;
        }
        "gpt-5.6-terra" => (50.0, 5.0, 300.0, 2.0),
        "gpt-5.6-luna" => (5.0, 0.5, 30.0, 2.0),
        "gpt-5.6-cyber" => (312.5, 31.25, 1875.0, 2.0),
        // Promotional rate available at least through 2026-12-31 per learn.chatgpt.com/docs/pricing#token-rates.
        "gpt-6-rosalind" => (250.0, 25.0, 1250.0, 1.0),
        "gpt-rosalind-research" => (125.0, 12.5, 625.0, 1.0),
        // Historical rows retained after removal from the current published card.
        "gpt-5.5" => (125.0, 12.5, 750.0, 2.0),
        "gpt-5.4" => (62.5, 6.25, 375.0, 2.0),
        "gpt-5.4-mini" => (18.75, 1.875, 113.0, 2.0),
        _ => return None,
    };
    let multiplier = match speed {
        RequestSpeed::Standard => 1.0,
        RequestSpeed::Fast => fast_multiplier,
        RequestSpeed::Ultrafast => match base.as_ref() {
            "gpt-6-astra" | "gpt-6.1-sol" | "gpt-6.2-astra" | "gpt-6.2-sol" => 6.0,
            _ => return None,
        },
    };
    // Cache-write tokens are ordinary input on this card, without a separate write premium.
    // Do not silently apply API-only long-context or discount rules to this card.
    Some(
        ((tokens.input as f64
            + tokens.cache_write_5m as f64
            + tokens.cache_write_1h as f64
            + tokens.cache_write_12h as f64)
            * input
            + tokens.cache_read as f64 * cached
            + tokens.output as f64 * output)
            / 1_000_000.0
            / CREDITS_PER_USD
            * multiplier,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::test_bundled_pricing;

    #[test]
    fn purchased_credit_fast_does_not_use_included_subscription_multiplier() {
        let pricing = test_bundled_pricing();
        let tokens = TokenBreakdown {
            input: 1_000_000,
            speed: RequestSpeed::Fast,
            ..Default::default()
        };
        for (model, expected) in [
            ("gpt-6-astra", 20.0),
            ("gpt-6.1-sol", 4.0),
            ("gpt-6.1-terra", 2.0),
            ("gpt-6-sol", 4.0),
            ("gpt-6-luna", 0.2),
            ("gpt-5.6-sol", 10.0),
            ("gpt-5.5", 10.0),
        ] {
            assert_eq!(
                equivalent_usd(&pricing, model, tokens),
                Some(expected),
                "{model}"
            );
        }
        assert_eq!(
            pricing.estimated_cost_dollars("gpt-5.5", tokens, false),
            None
        );
    }

    #[test]
    fn new_models_and_daybreak_alias_use_the_published_credit_card() {
        let pricing = test_bundled_pricing();
        let tokens = TokenBreakdown {
            input: 1_000_000,
            cache_read: 1_000_000,
            output: 1_000_000,
            ..Default::default()
        };
        assert_eq!(
            equivalent_usd(&pricing, "gpt-6-sol-high", tokens),
            Some(12.2)
        );
        assert_eq!(
            equivalent_usd(&pricing, "gpt-6-luna-high", tokens),
            Some(0.61)
        );
        assert_eq!(
            equivalent_usd(&pricing, "gpt-daybreak-red-latest", tokens),
            Some(88.75)
        );
        assert_eq!(
            equivalent_usd(&pricing, "gpt-rosalind-research", tokens),
            Some(30.5)
        );
        assert_eq!(
            equivalent_usd(&pricing, "gpt-6-rosalind", tokens),
            Some(61.0)
        );
        assert_eq!(
            equivalent_usd(&pricing, "gpt-5.5-rosalind-research", tokens),
            Some(30.5)
        );
        assert_eq!(
            equivalent_usd(&pricing, "gpt-5.5-rosalind-discovery", tokens),
            Some(30.5)
        );
        assert_eq!(
            equivalent_usd(&pricing, "gpt-6.3-astra", tokens),
            Some(48.4)
        );
        assert_eq!(
            equivalent_usd(
                &pricing,
                "gpt-6.3-astra",
                TokenBreakdown {
                    speed: RequestSpeed::Fast,
                    ..tokens
                }
            ),
            Some(96.8)
        );
        assert_eq!(
            equivalent_usd(
                &pricing,
                "gpt-6.3-astra",
                TokenBreakdown {
                    speed: RequestSpeed::Ultrafast,
                    ..tokens
                }
            ),
            None
        );
    }

    #[test]
    fn card_prices_all_writes_as_input_without_api_premiums_or_long_context() {
        let pricing = test_bundled_pricing();
        let tokens = TokenBreakdown {
            input: 300_000,
            cache_read: 100_000,
            cache_write_5m: 100_000,
            cache_write_1h: 100_000,
            cache_write_12h: 100_000,
            output: 20_000,
            ..Default::default()
        };
        assert_eq!(equivalent_usd(&pricing, "gpt-6-astra", tokens), Some(7.1));
        assert_eq!(
            equivalent_usd(&pricing, "gpt-6-astra-ultra-fast", tokens),
            Some(14.2)
        );
        let input_only = TokenBreakdown {
            input: 600_000,
            cache_write_5m: 0,
            cache_write_1h: 0,
            cache_write_12h: 0,
            ..tokens
        };
        for speed in [
            RequestSpeed::Standard,
            RequestSpeed::Fast,
            RequestSpeed::Ultrafast,
        ] {
            assert_eq!(
                equivalent_usd(&pricing, "gpt-6-astra", TokenBreakdown { speed, ..tokens }),
                equivalent_usd(
                    &pricing,
                    "gpt-6-astra",
                    TokenBreakdown {
                        speed,
                        ..input_only
                    }
                ),
            );
        }
        assert!(equivalent_usd(&pricing, "gpt-5.3-codex-spark", tokens).is_none());
        assert!(equivalent_usd(&pricing, "gpt-6-astra-unknown", tokens).is_none());
    }
}
