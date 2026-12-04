use std::collections::HashMap;

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};

use crate::pricing::{ModelPricing, TokenBreakdown};

#[derive(Debug, Clone, PartialEq)]
pub struct CursorCsvRow {
    pub date: DateTime<Utc>,
    pub model: String,
    pub total_tokens: u64,
    pub total_conflict: bool,
    pub estimated_cost_usd: Option<f64>,
    pub cache_usage: Option<(u64, u64)>,
}

pub fn parse_usage_csv(csv: &str, pricing: &ModelPricing) -> Vec<CursorCsvRow> {
    records(csv)
        .into_iter()
        .filter_map(|record| {
            let date = parse_date(record.get("Date")?.trim())?;
            let input = parse_integer(record.get("Input (w/o Cache Write)"));
            let cache_write = parse_integer(record.get("Input (w/ Cache Write)"));
            let cache_read = parse_integer(record.get("Cache Read"));
            let tokens = TokenBreakdown {
                input: input.unwrap_or_default(),
                cache_write_5m: cache_write.unwrap_or_default(),
                cache_read: cache_read.unwrap_or_default(),
                output: parse_integer(record.get("Output Tokens")).unwrap_or_default(),
                ..TokenBreakdown::default()
            };
            let bucket_total = [
                tokens.input,
                tokens.cache_write_5m,
                tokens.cache_read,
                tokens.output,
            ]
            .into_iter()
            .try_fold(0_u64, u64::checked_add);
            // Cursor's total covers all four token columns; "Cost" is dashboard spend,
            // not the API-equivalent estimate we show here.
            let total_field = record
                .get("Total Tokens")
                .filter(|value| !value.trim().is_empty());
            let reported_total = parse_integer(total_field);
            let total_conflict = total_field.is_some()
                && (reported_total.is_none() || reported_total != bucket_total);
            let total_tokens = reported_total.or(bucket_total).unwrap_or(u64::MAX);
            if total_tokens == 0 && !total_conflict {
                return None;
            }
            let model = record
                .get("Model")
                .map_or("", String::as_str)
                .trim()
                .to_owned();
            let estimated_cost_usd = if !total_conflict {
                pricing.estimated_cost_at(&model, tokens, false, date)
            } else {
                None
            };
            Some(CursorCsvRow {
                cache_usage: input.zip(cache_read).zip(cache_write).map(
                    |((input, read), write)| {
                        (read, input.saturating_add(read).saturating_add(write))
                    },
                ),
                date,
                model,
                total_tokens,
                total_conflict,
                estimated_cost_usd,
            })
        })
        .collect()
}

fn records(csv: &str) -> Vec<HashMap<String, String>> {
    let rows = parse_rows(csv);
    let Some(headers) = rows.first() else {
        return Vec::new();
    };
    rows.iter()
        .skip(1)
        .filter(|row| row.iter().any(|field| !field.is_empty()))
        .map(|row| {
            headers
                .iter()
                .enumerate()
                .filter(|(_, header)| !header.is_empty())
                .map(|(index, header)| {
                    (header.clone(), row.get(index).cloned().unwrap_or_default())
                })
                .collect()
        })
        .collect()
}

fn parse_rows(csv: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = csv.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '"' if in_quotes && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' if in_quotes => in_quotes = false,
            '"' if field.is_empty() => in_quotes = true,
            ',' if !in_quotes => {
                row.push(std::mem::take(&mut field));
            }
            '\n' if !in_quotes => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            '\r' if !in_quotes && chars.peek() == Some(&'\n') => {}
            other => field.push(other),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

fn parse_date(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|date| date.to_utc())
        .or_else(|| {
            let naive = NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S").ok()?;
            Local
                .from_local_datetime(&naive)
                .single()
                .or_else(|| Local.from_local_datetime(&naive).earliest())
                .map(|date| date.to_utc())
        })
}

fn parse_integer(value: Option<&String>) -> Option<u64> {
    value
        .map(|value| value.replace(',', ""))
        .and_then(|value| value.trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::pricing::{test_bundled_pricing, ModelRates, PricingCatalog, PricingSupplement};

    use super::*;

    fn pricing() -> ModelPricing {
        ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("composer-1".into(), ModelRates::new(2.0, 10.0))]),
                retrieved_at: None,
            },
            PricingCatalog::default(),
        )
    }

    #[test]
    fn parser_handles_quoted_commas_quotes_newlines_and_partial_last_row() {
        let csv = "Date,Model,Note\n2026-01-01T00:00:00Z,composer-1,\"a, b \"\"quoted\"\" c\"\n2026-01-02T00:00:00Z,composer-1,\"line one\nline two\"";
        let records = records(csv);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["Note"], "a, b \"quoted\" c");
        assert_eq!(records[1]["Note"], "line one\nline two");
    }

    #[test]
    fn cursor_columns_are_priced_without_long_context_uplift() {
        let csv = "Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens\n2026-01-01T00:00:00Z,composer-1,0,300,000,0,1000000";
        // Quoted thousands are the valid CSV representation of a comma-bearing number.
        let csv = csv.replace(",300,000,", ",\"300,000\",");
        let rows = parse_usage_csv(&csv, &pricing());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].total_tokens, 1_300_000);
        assert_eq!(rows[0].cache_usage, Some((0, 300_000)));
        assert!((rows[0].estimated_cost_usd.unwrap() - 10.6).abs() < 0.000_001);
    }

    #[test]
    fn explicit_long_context_model_tier_is_not_inferred_from_prompt_size() {
        let csv =
            "Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens\n\
2026-08-12T00:00:00Z,claude-4-sonnet,0,300000,0,0\n\
2026-08-12T00:01:00Z,claude-4-sonnet-1m,0,300000,0,0\n\
2026-08-12T00:02:00Z,claude-4-sonnet-1m-thinking,0,100000,0,0";
        let rows = parse_usage_csv(csv, &test_bundled_pricing());
        for (row, expected) in rows.iter().zip([0.9, 1.8, 0.6]) {
            assert!(
                (row.estimated_cost_usd.unwrap() - expected).abs() < 1e-12,
                "{}",
                row.model
            );
        }
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn csv_cache_write_column_without_ttl_keeps_the_short_bucket() {
        let csv =
            "Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens\n\
2026-08-12T00:00:00Z,gpt-6.1-sol,1000000,0,0,0";
        let row = parse_usage_csv(csv, &test_bundled_pricing()).pop().unwrap();
        assert_eq!(row.total_tokens, 1_000_000);
        assert_eq!(row.cache_usage, Some((0, 1_000_000)));
        assert_eq!(row.estimated_cost_usd, Some(2.5));
    }

    #[test]
    fn router_model_labels_use_the_routed_models_rates() {
        let csv =
            "Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens\n\
2026-08-12T00:00:00Z,Opus 5 (Auto Balanced),0,1000000,0,1000000\n\
2026-08-12T00:01:00Z,Kimi K3 (Auto Intelligence),0,1000000,0,1000000\n\
2026-08-12T00:02:00Z,Grok 4.6 Fast (Auto Balanced),0,1000000,0,1000000";

        let rows = parse_usage_csv(csv, &test_bundled_pricing());

        assert_eq!(rows.len(), 3);
        for (row, expected) in rows.iter().zip([30.0, 18.0, 16.0]) {
            assert_eq!(row.estimated_cost_usd, Some(expected), "{}", row.model);
        }
    }

    #[test]
    fn unknown_pricing_keeps_tokens_and_marks_cost_missing() {
        let csv =
            "Date,Model,Input (w/o Cache Write),Output Tokens\n2026-01-01 00:00:00,unknown,100,0";
        let row = parse_usage_csv(csv, &pricing()).pop().unwrap();
        assert_eq!(row.total_tokens, 100);
        assert!(row.estimated_cost_usd.is_none());
    }
}
