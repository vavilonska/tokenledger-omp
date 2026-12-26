use serde_json::Value;

pub(super) fn parse(line: &str) -> serde_json::Result<Value> {
    if line.contains("token_count") || line.contains("service_tier") || line.contains("\\u") {
        crate::providers::log_usage::parse_usage_json(line)
    } else {
        serde_json::from_str(line)
    }
}

// A missing legacy counter means zero; an invalid counter means unknown. A
// valid alias still proves its count, but cannot erase contradictory evidence.
#[derive(Default)]
struct Counter {
    observed: Option<u64>,
    invalid: bool,
    disputed: bool,
}

impl Counter {
    fn read(&mut self, object: &Value, names: &[&str]) {
        for field in names.iter().filter_map(|name| object.get(*name)) {
            match field.as_u64() {
                Some(value) if self.observed.is_none_or(|old| value == old) => {
                    self.observed = Some(value)
                }
                Some(_) => {
                    self.disputed = true;
                    self.invalid = true;
                }
                None => self.invalid = true,
            }
        }
    }

    fn present(&self) -> bool {
        self.observed.is_some() || self.invalid
    }

    fn count(&self) -> Option<u64> {
        if self.disputed {
            None
        } else {
            self.observed.or((!self.invalid).then_some(0))
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RawUsage {
    pub input: Option<u64>,
    pub cached: Option<u64>,
    pub cache_write_30m: Option<u64>,
    pub cache_write_12h: Option<u64>,
    pub complete: bool,
    pub malformed: bool,
    pub output: Option<u64>,
    pub reasoning: Option<u64>,
    pub total: u64,
    total_known: bool,
    pub total_is_fallback: bool,
    pub cache_usage: Option<(u64, u64)>,
}

fn display_total(input: Option<u64>, output: Option<u64>, reasoning: Option<u64>) -> Option<u64> {
    input
        .unwrap_or_default()
        .checked_add(output.unwrap_or_default())?
        .checked_add(reasoning.unwrap_or_default())
}

impl RawUsage {
    pub(super) fn from_value(value: &Value) -> Self {
        let mut input = Counter::default();
        let mut cached = Counter::default();
        let mut output = Counter::default();
        let mut reasoning = Counter::default();
        let mut total = Counter::default();
        let mut writes = Counter::default();
        let mut short = Counter::default();
        let mut long = Counter::default();
        input.read(
            value,
            &[
                "input_tokens",
                "prompt_tokens",
                "input",
                "inputTokens",
                "promptTokens",
            ],
        );
        output.read(
            value,
            &[
                "output_tokens",
                "completion_tokens",
                "output",
                "outputTokens",
                "completionTokens",
            ],
        );
        let reasoning_names = [
            "reasoning_output_tokens",
            "reasoning_tokens",
            "reasoningOutputTokens",
            "reasoningTokens",
        ];
        reasoning.read(value, &reasoning_names);
        total.read(value, &["total_tokens", "totalTokens"]);
        let read_names = [
            "cached_input_tokens",
            "cache_read_input_tokens",
            "cached_tokens",
            "cachedInputTokens",
            "cacheReadInputTokens",
            "cachedTokens",
        ];
        cached.read(value, &read_names);
        let mut malformed = false;
        let mut has_ttl = false;
        for details in [
            "input_tokens_details",
            "prompt_tokens_details",
            "inputTokensDetails",
            "promptTokensDetails",
        ]
        .into_iter()
        .filter_map(|key| value.get(key))
        {
            malformed |= !details.is_object();
            cached.read(details, &read_names);
            writes.read(details, &["cache_write_tokens", "cacheWriteTokens"]);
            for ttl in ["cache_write_tokens_details", "cacheWriteTokensDetails"]
                .into_iter()
                .filter_map(|key| details.get(key))
            {
                has_ttl = true;
                malformed |= !ttl.is_object()
                    || !(ttl.get("ttl_30m_tokens").is_some() || ttl.get("ttl30mTokens").is_some())
                    || !(ttl.get("ttl_12h_tokens").is_some() || ttl.get("ttl12hTokens").is_some());
                short.read(ttl, &["ttl_30m_tokens", "ttl30mTokens"]);
                long.read(ttl, &["ttl_12h_tokens", "ttl12hTokens"]);
            }
        }
        for details in [
            "output_tokens_details",
            "completion_tokens_details",
            "outputTokensDetails",
            "completionTokensDetails",
        ]
        .into_iter()
        .filter_map(|key| value.get(key))
        {
            malformed |= !details.is_object();
            reasoning.read(details, &reasoning_names);
        }
        // Native Codex reports a top-level write bucket. A positive amount
        // also needs the TTL split; never price it as ordinary input.
        writes.read(
            value,
            &["cache_write_input_tokens", "cacheWriteInputTokens"],
        );
        let buckets = [
            &input, &output, &reasoning, &cached, &total, &writes, &short, &long,
        ];
        let empty = !buckets.iter().any(|bucket| bucket.present());
        malformed |= empty || buckets.iter().any(|bucket| bucket.invalid);
        let write_sum = short
            .count()
            .zip(long.count())
            .and_then(|(a, b)| a.checked_add(b));
        if writes.present() || has_ttl {
            let known_zero = writes.observed == Some(0) && !has_ttl;
            malformed |= cached.observed.is_none()
                || input.observed.is_none()
                || !(known_zero
                    || (write_sum.is_some()
                        && writes.observed == write_sum
                        && short.observed.is_some()
                        && long.observed.is_some()));
        }
        let cache_usage = cached.observed.zip(input.observed);
        let (input, cached, output, reasoning) = (
            input.count().filter(|_| !empty),
            cached.count().filter(|_| !empty),
            output.count().filter(|_| !empty),
            reasoning.count().filter(|_| !empty),
        );
        let billed = input.zip(output).and_then(|(i, o)| i.checked_add(o));
        let reported = total.count().filter(|_| total.present());
        let fallback = display_total(input, output, reasoning);
        let total_known =
            reported.is_some() || (billed.is_some() && reasoning.is_some() && fallback.is_some());
        let complete = !malformed
            && billed.is_some()
            && reasoning.zip(output).is_some_and(|(r, o)| r <= o)
            && write_sum
                .and_then(|sum| cached?.checked_add(sum))
                .zip(input)
                .is_some_and(|(sum, input)| sum <= input)
            && reported.map_or(fallback.is_some(), |amount| Some(amount) == billed);
        Self {
            input,
            cached,
            output,
            reasoning,
            cache_write_30m: short.count(),
            cache_write_12h: long.count(),
            complete,
            malformed,
            cache_usage: cache_usage.filter(|_| complete),
            total: reported.or(fallback).unwrap_or(u64::MAX),
            total_known,
            total_is_fallback: reported.is_none(),
        }
    }

    fn same_buckets(self, previous: Self) -> bool {
        self.input == previous.input
            && self.output == previous.output
            && self.cached == previous.cached
            && self.cache_write_30m == previous.cache_write_30m
            && self.cache_write_12h == previous.cache_write_12h
            && self.reasoning == previous.reasoning
    }

    fn repeats(self, previous: Self) -> bool {
        // The display fallback includes reasoning; the reported total does
        // not. Neither changes the underlying cumulative request counters.
        let same = |a: Option<u64>, b: Option<u64>| {
            a == b
                || (self.total_known
                    && previous.total_known
                    && self.total == previous.total
                    && (a.is_none() || b.is_none()))
        };
        same(self.input, previous.input) && same(self.output, previous.output)
    }

    fn add_request(self, request: Self) -> Self {
        // This is a synthetic cursor, never a displayed event. Do not add
        // the optional reasoning display detail to the billing baseline.
        let add = |a: Option<u64>, b: Option<u64>| a?.checked_add(b?);
        let input = add(self.input, request.input);
        let output = add(self.output, request.output);
        let cached = add(self.cached, request.cached);
        let cache_write_30m = add(self.cache_write_30m, request.cache_write_30m);
        let cache_write_12h = add(self.cache_write_12h, request.cache_write_12h);
        let reasoning = add(self.reasoning, request.reasoning);
        let total = add(input, output);
        let malformed = self.malformed || request.malformed || total.is_none();
        Self {
            input,
            output,
            cached,
            cache_write_30m,
            cache_write_12h,
            reasoning,
            complete: self.complete && request.complete && !malformed,
            malformed,
            total: total.unwrap_or_default(),
            total_known: total.is_some(),
            total_is_fallback: false,
            cache_usage: self
                .cache_usage
                .zip(request.cache_usage)
                .and_then(|_| cached.zip(input)),
        }
    }

    fn subtracting(self, previous: Option<Self>) -> Self {
        let Some(previous) = previous else {
            return self;
        };
        // Subtract only proven endpoints. In particular, a missing numeric
        // baseline is not zero: the next absolute reading is not a request.
        let delta = |new: Option<u64>, old: Option<u64>| new?.checked_sub(old?);
        let input = delta(self.input, previous.input);
        let cached = delta(self.cached, previous.cached);
        let cache_write_30m = delta(self.cache_write_30m, previous.cache_write_30m);
        let cache_write_12h = delta(self.cache_write_12h, previous.cache_write_12h);
        let output = delta(self.output, previous.output);
        let reasoning = delta(self.reasoning, previous.reasoning);
        let total_known = self.total_known && previous.total_known;
        let total = if self.complete && input.is_some() && output.is_some() {
            // Compute display totals from deltas, not from two different
            // optional reporting conventions.
            display_total(
                input,
                output,
                if self.total_is_fallback {
                    reasoning
                } else {
                    None
                },
            )
            .unwrap_or(u64::MAX)
        } else if total_known {
            self.total.saturating_sub(previous.total)
        } else {
            display_total(input, output, reasoning).unwrap_or(u64::MAX)
        };
        let complete = self.complete
            && previous.complete
            && input.is_some()
            && reasoning.zip(output).is_some_and(|(r, o)| r <= o)
            && cached
                .and_then(|read| {
                    read.checked_add(cache_write_30m?)?
                        .checked_add(cache_write_12h?)
                })
                .zip(input)
                .is_some_and(|(sum, input)| sum <= input);
        Self {
            input,
            cached,
            output,
            reasoning,
            cache_write_30m,
            cache_write_12h,
            complete,
            malformed: self.malformed || previous.malformed,
            cache_usage: self
                .cache_usage
                .zip(previous.cache_usage)
                .and_then(|_| cached.zip(input))
                .filter(|_| complete),
            total,
            total_known,
            total_is_fallback: self.total_is_fallback,
        }
    }
}

#[derive(Default)]
pub(super) struct UsageCursor {
    baseline: Option<RawUsage>,
    has_absolute: bool,
    uncertain: bool,
    advanced_by_last: bool,
    pub previous_request: Option<usize>,
    pub seen: std::collections::HashSet<String>,
}

pub(super) enum Step {
    Charge(RawUsage),
    Repeat { invalid: bool, reconsider: bool },
    Gap,
}

impl UsageCursor {
    pub fn awaiting_absolute(&self) -> bool {
        !self.has_absolute
    }

    pub fn is_context_snapshot(&self, previous: Option<&str>, info: &Value) -> bool {
        if self.uncertain || self.advanced_by_last || !self.baseline.is_some_and(|b| b.complete) {
            return false;
        }
        let last = &info["last_token_usage"];
        let zero = [
            "input_tokens",
            "cached_input_tokens",
            "output_tokens",
            "reasoning_output_tokens",
        ];
        // Require the explicit wire shape: an omitted bucket, a conflicting
        // alias, or a write count is not a context-size placeholder.
        let writes = last.get("cache_write_input_tokens");
        zero.iter().all(|key| last[*key].as_u64() == Some(0))
            && writes.is_none_or(|value| value.as_u64() == Some(0))
            && last["total_tokens"].as_u64().is_some_and(|n| n > 0)
            && last.as_object().is_some_and(|fields| {
                fields.len() == zero.len() + 1 + usize::from(writes.is_some())
            })
            && previous
                .and_then(|line| parse(line).ok())
                .is_some_and(|row| {
                    row["payload"]["info"]["total_token_usage"] == info["total_token_usage"]
                })
    }

    pub fn gap(&mut self) {
        self.uncertain = true;
        self.previous_request = None;
    }

    pub fn advance(
        &mut self,
        last: Option<RawUsage>,
        totals: Option<RawUsage>,
        seen: bool,
        explicit_id: bool,
        inherited: bool,
    ) -> Step {
        let previous = self.baseline;
        let Some(totals) = totals else {
            let Some(last) = last else {
                self.gap();
                return Step::Gap;
            };
            if !seen && (last.malformed || last.input != Some(0) || last.output != Some(0)) {
                self.baseline = Some(previous.map_or(last, |base| base.add_request(last)));
                self.advanced_by_last = true;
            }
            return Step::Charge(last);
        };
        let synthetic = std::mem::take(&mut self.advanced_by_last);
        if let Some(base) = previous {
            if totals.repeats(base) {
                let invalid = !totals.complete
                    || last.is_some_and(|usage| !usage.complete)
                    || (base.complete && !totals.same_buckets(base));
                self.has_absolute = true;
                self.baseline = Some(totals);
                return Step::Repeat {
                    invalid,
                    reconsider: synthetic
                        || base.total != totals.total
                        || !totals.same_buckets(base),
                };
            }
            let decreased = |next: Option<u64>, old: Option<u64>| {
                next.zip(old).is_some_and(|(next, old)| next < old)
            };
            if decreased(totals.input, base.input) || decreased(totals.output, base.output) {
                // A stale/reset counter cannot lower our high-water mark.
                // A genuine standalone last request can still be retained.
                self.gap();
                if let Some(mut last) = last.filter(|_| explicit_id && !seen) {
                    self.baseline = Some(base.add_request(last));
                    self.advanced_by_last = true;
                    last.complete = false;
                    return Step::Charge(last);
                }
                return Step::Gap;
            }
        }
        self.baseline = Some(totals);
        self.has_absolute = true;
        let gap = std::mem::take(&mut self.uncertain);
        if inherited && last.is_none() {
            // With no copied parent history, an absolute alone only seeds
            // the child. It cannot prove which tokens belong to this fork.
            return Step::Gap;
        }
        let delta = totals.subtracting(previous);
        let mut usage = if let Some(mut last) = last {
            // last and total describe the same update. Never count both.
            // A good last can stand on its own after a bad absolute seed.
            // An unseeded fork can include its parent's balance once.
            // Subtract both any child-only prefix and this request before
            // checking the parent, including uncached and non-reasoning counts.
            let valid_parent = inherited
                && !seen
                && !gap
                && last.complete
                && (last.input != Some(0) || last.output != Some(0))
                && delta.subtracting(Some(last)).complete;
            if !totals.complete
                || (delta.complete && !last.same_buckets(delta) && !valid_parent)
                || (inherited && !delta.complete)
            {
                let exceeds = |n: Option<u64>, available: Option<u64>| {
                    n.zip(available).is_some_and(|(n, available)| n > available)
                };
                if !seen && (exceeds(last.input, delta.input) || exceeds(last.output, delta.output))
                {
                    // Never let a subsequent snapshot bill the part of last
                    // which lies above this inconsistent absolute reading.
                    let paid = previous.map_or(last, |base| base.add_request(last));
                    let mut high = totals;
                    high.input = high.input.max(paid.input);
                    high.output = high.output.max(paid.output);
                    high.complete = false;
                    high.total_known = false;
                    self.baseline = Some(high);
                    self.advanced_by_last = true;
                }
                last.complete = false;
                last.malformed = true;
            }
            last
        } else {
            delta
        };
        usage.complete &= !gap;
        Step::Charge(usage)
    }
}
