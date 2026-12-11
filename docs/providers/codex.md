# Codex

TokenLedger OMP tracks Codex subscription limits and usage recorded by the Codex CLI.

## What it tracks

| Metric                           | Meaning                                                      |
| -------------------------------- | ------------------------------------------------------------ |
| Session                          | Usage remaining in the current session window                |
| Weekly                           | Usage remaining in the weekly window                         |
| Spark / Spark Weekly             | Model-specific limits when they are reported for the account |
| Extra Usage                      | Additional usage credits reported by Codex                   |
| Rate Limit Resets                | Available reset credits                                      |
| 5h / Weekly API Value            | Current-cycle spend and inferred allowance at API list price |
| Weekly cycle history             | Actual server-observed windows, including early resets       |
| Today / Yesterday / Last 30 Days | Combined Codex and Oh My Pi local usage                      |
| Usage Trend                      | Recent local usage over time                                 |

## Sign-in and local data

Sign in with the Codex CLI by running `codex` and choosing your ChatGPT account. TokenLedger OMP reads the
same authentication data and respects `CODEX_HOME` when it is set. API-key-only sessions can produce
local usage history, but they cannot provide ChatGPT subscription limits.

Spend history is calculated locally from the Codex `sessions` and `archived_sessions` logs. When Oh
My Pi is authenticated to the same Codex account, TokenLedger OMP also reads its session JSONL files
under `~/.omp/agent/sessions/**/*.jsonl`, combines both clients, and estimates their tokens at the current
API list rate, except for the exclusions below. No `/stats` command or `stats.db`
export is required. Assistant request usage and
`model_usage` entries include real subagent calls; parent `task` aggregate summaries are not added
again. Parsed results are cached by file changes; a separate compact usage ledger preserves observed
requests independently of their transcript files. Inherited fork records and archived copies are deduplicated.
Distinct OMP calls without response or entry IDs retain their occurrence within the session, even when
their timestamps and token counts are identical. Compatible old parsed caches can also seed the ledger
after their source files have been removed.

The first scan builds the cache and ledger from historical session files. A large archive can exceed the
provider's refresh timeout; let the local scan finish, then refresh again to use the populated
cache. Later refreshes reuse unchanged files and reparse files that have grown or changed.

The `local_usage_events` ledger lives in the application's existing `tokenledger-omp.db`. It stores
only usage facts (model, time, token buckets, speed and request identity), not conversation text or
credentials. Cached file rows remain disposable; removing a source file does not remove its ledger
entries. Finish a complete refresh before deleting logs you want to retain.

Oh My Pi's `~/.omp/agent/agent.db` is still used to match the current OAuth account and obtain weekly
cycle reset anchors, not as the per-request usage source. Historical logs do not provide reliable
per-request account ownership: the existing current-OAuth-account matching restriction still applies,
so matching today does not prove that every historical request belongs to that account.
Usage already observed by this application survives archiving, moving, truncation, deletion and
application restarts. Unobserved deleted sessions cannot be reconstructed without a compatible
parsed cache. Retained events stay with the account that first observed them; this does not prove
the historical ownership of old logs. Server subscription quotas are fetched separately and are
shared, so the quota is shown once instead of being added twice.

The cycle allowance estimate divides complete combined local API-value spend by the server-reported
used percentage. Partial estimates do not infer an allowance. It changes with model mix and is an
estimate, not an OpenAI invoice or a cash balance.
Hover the weekly API-value or Codex-credit row to see reset-cycle history. Hover, focus, or click a
cycle's Token count to open its complete four-column model table: model, Token usage and cycle
Token share, consumption and cycle cost share, and deduplicated requests with valid usage. Models
are not folded into “Other”. Token shares and request counts are unchanged by API USD / Codex-credit
mode; model amounts and cost shares use the selected basis's independently priced events and that
specific cycle's cost, including for historical cycles. A model's Token share can differ sharply
from its cost share.
Cost shares require complete model and cycle amounts and a positive cycle total. Unknown amounts
show `—`; partially priced models retain their known subtotal with **partial**, without a cost
percentage. A known zero model cost can show 0% of a positive complete cycle, but a zero cycle
denominator never invents a percentage. Older Token-only model details retain Tokens and requests
with unknown amounts; old cycles without model details show unknown usage.
The table stays open while the pointer or keyboard focus remains in the history card; use Tab to
enter the vertically scrollable table and Escape to close it and return focus to the Token count.
Selecting another cycle replaces it. A recovered `Unattributed` balance has an unknown request
count and incomplete cost; it is not treated as zero cost or as one reconstructed request.

Cycle boundaries come from the reset times saved by Oh My Pi, so a banked reset starts a new window
instead of being forced into a calendar week. TokenLedger OMP preserves those reconstructed cycles
in its account-scoped database. It does not guess whether a reset was automatic, global, or banked,
and does not upload local records or credentials.

## API USD and Codex credits

Use the **API USD / Codex credits** switch above the overview, or **Settings → Usage Display →
Cost Display**. The choice is saved and applies to Codex usage rows, model details, reset cycles,
pinned usage metrics and shared screenshots. In credit mode, the overview includes only providers
with a credit estimate; other providers' dollar costs are not converted into Codex credits.

Standard list rates per million tokens (GPT-5.6 Sol list rates verified on 2026-12-04):

| Model         | Standard API input / cached / output (USD) | Codex input / cached / output (credits) | API Fast | Purchased credit Fast |
| ------------- | ------------------------------------------ | --------------------------------------- | -------- | --------------------- |
| GPT-6.3 Astra | 8 / 0.4 / 40                               | 200 / 10 / 1,000                        | 2×       | 2×                    |
| GPT-6.2 Astra | 8 / 0.4 / 40                               | 200 / 10 / 1,000                        | 2×       | 2×                    |
| GPT-6.2 Sol   | 2 / 0.1 / 10                               | 50 / 2.5 / 250                          | 2×       | 2×                    |
| GPT-6 Astra   | 10 / 1 / 50                                | 250 / 25 / 1,250                        | 2×       | 2×                    |
| GPT-6.1 Sol   | 2 / 0.1 / 10                               | 50 / 2.5 / 250                          | 2×       | 2×                    |
| GPT-6 Sol     | 2 / 0.2 / 10                               | 50 / 5 / 250                            | 2×       | 2×                    |
| GPT-6 Luna    | 0.1 / 0.01 / 0.5                           | 2.5 / 0.25 / 12.5                       | 2×       | 2×                    |
| GPT-5.6 Sol   | 5 / 0.5 / 30                               | 125 / 12.5 / 750                        | 2×       | 2×                    |
| GPT-5.6 Terra | 2 / 0.2 / 12                               | 50 / 5 / 300                            | 2×       | 2×                    |
| GPT-5.6 Luna  | 0.2 / 0.02 / 1.2                           | 5 / 0.5 / 30                            | 2×       | 2×                    |

API USD excludes Batch/Flex reductions and third-party or carried client discounts. API Fast
uses its own multiplier. For GPT-6 and GPT-5.6, requests above 272,000 prompt tokens use the
published long-context API rates for the entire request: 2× input and cache rates, 1.5× output,
before any speed multiplier. API cache writes cost 1.25× uncached input for 30 minutes and
2.5× for 12 hours.

Historical GPT-5.6 estimates use the request's UTC date. For Sol, the [API promotion](https://developers.openai.com/api/docs/changelog)
used $4 / $0.40 / $20 per million from August 21 through November 30, 2026. The API list rates
apply outside that window. The [purchased-credit card](https://learn.chatgpt.com/docs/pricing#token-rates)
supports 100 / 10 / 500 credits per million from August 21 through November 21, 2026, and the list
rates before August 21 and from December 4 onward. November 22 through December 3 remains unpriced
in credits because the actual credit promotion cutoff is not established.
[Terra and Luna's API prices fell on July 30, 2026](https://openai.com/index/advancing-the-price-performance-frontier-with-gpt-5-6/);
earlier API requests use the previous rates, while their earlier purchased-credit rates remain unknown.

Codex credit estimates use the independent published token credit card. They do not inherit API
Batch/Flex discounts, API Fast multipliers, API-only long-context surcharges or cache-write charges.
Hover a credit value to see its USD equivalent at the fixed display anchor **2,500 credits = $100**
(1 credit = $0.04). This equivalent is not the API list-price estimate or a subscription invoice.
At Standard speed and at the list rates in the table, input, cached-input and output prices are
the same after this display conversion. The table uses purchased-credit Fast rates.
Included subscription usage can vary by model and plan.

[GPT-6.3 Astra](https://developers.openai.com/api/docs/models/gpt-6.3-astra) supports Standard and Fast.
Fast doubles the price once. Ultrafast has no published rate for this model.
Above 272,000 prompt tokens, the API uses $16 input, $0.80 cached input and $60 output per million
for the full request. [Purchased credits](https://learn.chatgpt.com/docs/pricing#token-rates)
retain their own rates at both context lengths.

For GPT-6.2 Astra and Sol, Ultrafast uses 3× Standard for API and purchased-credit
estimates through February 28, 2027 Pacific time, then 6×. Historical requests use their
own timestamp. Included subscription usage has a separate 6× multiplier throughout.
See the [API speed prices](https://developers.openai.com/api/docs/pricing) and
[purchased-credit rates](https://learn.chatgpt.com/docs/pricing#token-rates).

Ultrafast is a distinct request speed: GPT-6 Astra and GPT-6.1 Sol use 6× for API USD and purchased
credits, not the 8× included-quota consumption rate. Unsupported Ultrafast/model combinations stay
unpriced. GPT-5.5 retains its distinct Fast rates: 2.5× API and 2× purchased credits.
The `-ultrafast` suffix denotes this speed; `-ultra-fast` and `-fast-ultra` still mean ultra reasoning
with ordinary Fast. An explicit tier and a model suffix never apply the multiplier twice.
GPT-5.4 mini is also a small published exception: its output is 113 credits per million versus
the API equivalent of 112.5 credits. At the display conversion, GPT-Image-2 image-token credits
cost 2× its API image-token rates;
image tokens are outside this local text-token estimator. Purchased credit prices and included
subscription allowances depend on the plan and are not inferred from this display conversion.
`cr` is the compact display unit. Unknown/unpublished rates, including Spark research preview,
remain unpriced. For OMP, explicit request speed takes precedence; only assistant requests may
inherit an explicitly configured branch's speed. If neither applies, historical token and cost
buckets can establish speed only when they agree and uniquely match a supported producer pricing
profile. This applies to GPT-6 Astra and GPT-6.1 Sol (including recognized provider prefixes in
source logs) and exact IDs GPT-6.1 Terra, GPT-6 Luna, GPT-6.2 Astra and Sol, GPT-6 Sol, and GPT-5.6
Luna and Sol. For example, OMP 18.11 used 1× Standard, 2.5× Fast and 8× Ultrafast on GPT-6 Astra
and GPT-6.1 Sol. For GPT-6.2, the OMP 18.22.2 profile requires complete numeric buckets and
agreement with `premiumRequests` if present; only Sol can establish Ultrafast from this profile.
Producer costs prove speed, not what to charge. Display estimates use their independent rate cards.
Some retained requests can recover speed from sufficient producer evidence even without the
source file. Missing, contradictory, or ambiguous evidence stays unknown.

OMP 19.4.11 and 19.5.1 omit the service tier on some completed GPT-6.3 Astra recap and title-fork
requests. For original Codex Responses records with complete matching token counts and an
empty price calculation, the explicit zero premium-request counter identifies Standard.
A missing counter, conflicting tier, or inherited fork copy cannot establish this rate.
A refresh reuses unaffected 0.5.20 caches and rereads available logs with these missing tiers.

Codex's own legacy log format defaults to Standard when no speed is recorded. OMP and pi do not
inherit that default. For pi Codex requests, only explicit, valid request speed and matching token
buckets qualify for an estimate: a carried dollar total alone does not establish speed.

Only events explicitly recorded as `model_usage` with `purpose: "memory"` contribute zero to
estimated costs. This exclusion applies to API USD and Codex credits in daily, session, weekly,
model and historical-cycle views, even when memory speed is unknown or its usage evidence is
incomplete. It does not assert that upstream memory calls are free. Their tokens, deduplicated
request counts, original recorded cost and speed evidence remain intact. Ordinary assistant
requests on the same model, title/cache-warm calls, other purposes and missing purposes keep
the normal pricing and partial-estimate rules; model names alone never trigger the exclusion.

Oh My Pi image generation through `openai-codex` is outside the text allowance estimate.
OMP `model_usage` entries with `purpose: "image-gen"` and the exact dedicated
`gpt-image-2-codex` model are excluded, including old records with that model but no
purpose. These calls contribute no tokens, requests, cost, or unknown-model markers in
either display mode. Newly parsed calls are not recorded in the metering ledger; old
retained facts are left intact but excluded when read. Other sources and OMP text requests
keep their existing rules.

Refresh Codex after updating to rebuild saved estimates. Old weekly cycles remove dedicated
image-model tokens only where the original baseline has explicit Oh My Pi attribution.
An unproven balance remains unattributed and cannot produce a complete estimate.

OMP's separate `usage.orchestration` input, output and cache-read buckets are included in usage.
An already supplied `totalTokens` is not incremented again. The ledger retains the merged token
buckets and finite original orchestration evidence, not response text. If the buckets disagree
with the reported total, that total is preserved but the estimate remains incomplete in both
display modes, even with explicit speed. A zero total with nonzero buckets also stays incomplete;
empty cancelled replies do not affect the estimate. Malformed orchestration likewise cannot
establish speed or cost outside the explicit memory exclusion.
Estimates cover locally available Codex and same-account Oh My Pi logs, not unrecorded cloud
activity or actual billed credit deductions.

Other unpriced requests retain tokens in daily, model, folded Other and cycle views. Known-cost subtotals
are marked **partial** in API USD, credits and screenshots; fully unpriced amounts are unavailable,
not zero. Cost/MTok excludes incomplete providers rather than dividing partial cost by all tokens,
and labels averages that cover only the fully priced subset. Model shares use tokens for partial
periods. Without per-model completeness in older snapshots, detail amounts are conservatively
marked partial whenever their period is incomplete.

The two histories and their persisted reset-cycle caches are separate. Existing settings default
to API USD, and older snapshots without a credit history are never relabeled as credits. The new
version rebuilds cycle estimates from available logs and retained usage facts; it preserves older
cached cycle records under their existing keys. If retained facts cannot reconstruct a cycle, its
boundary is kept but its old amount is not presented as a complete estimate. Old OMP ledger rows
with only `is_fast` retain tokens and identity but cannot establish request speed. Available logs
are reparsed; deleted logs without sufficient retained evidence cannot recover their speed or
complete cost. Model details retain sub-cent precision until display formatting.

After a successful refresh, retained facts explicitly identifying memory also re-estimate deleted-source
history under the exclusion. Replayed memory tokens still discharge their original cycle baseline,
so this policy does not create an `Unattributed` balance or erase requests. No schema or cycle-key
migration is needed. Historical facts missing kind or purpose cannot be inferred to be memory;
truly unavailable facts still retain the existing partial/`Unattributed` behavior.

Cycle recovery keeps a storage-only `_recovery` record with the original token baseline and
coverage cutoff. Legacy snapshots use their existing `updated_at` as that cutoff; subsequent
refreshes do not advance it or replace the baseline. Only recovered events at or before the
cutoff can discharge the old missing balance. Later requests are added independently: an
unrecoverable 100-token snapshot plus 50 new tokens remains 150 tokens with 100 unpriced,
including after reopening the database. Old cached dollar amounts are discarded, not used as
known-cost subtotals. API and credit recovery records remain isolated under their existing keys.

Events are assigned to non-overlapping, start-inclusive/end-exclusive cycles before recovery.
Stored closed boundaries take priority over newly discovered anchors inside those boundaries.
An anchor inside an open snapshot's covered range cannot safely split its old aggregate:
the original boundary is kept and that cycle stays partial rather than inventing a split.
An anchor after the coverage cutoff can close the old cycle and start a new one. The current
weekly row and its history entry share the recovered tokens, completeness and live server
percentage. Partial cycles never extrapolate a full monetary quota from a known-cost subtotal.

The main weekly quota retains the earliest observed exhaustion time per account and cycle in
storage-only `_exhaustedAt`. Evidence comes from a live main-week response observed at 100% used
or a matching OMP `usage_history` observation with `used_fraction >= 1`; OMP timestamps are
milliseconds. Earlier evidence repairs the same historical cycle without changing its boundaries
or recovery baseline. Save times, recovery coverage and an old 100% aggregate do not establish
exhaustion. Old records without this evidence retain the existing pricing rules.

Requests strictly after that observation are extra allowance: their tokens, model request counts
and recovery evidence remain in the cycle, while their contribution to weekly/model cost and
monetary quota extrapolation is excluded in both API USD and credits. Requests at exactly the
observation time remain included. Unknown prices only make the subscription subtotal partial
when they belong before or at the cutoff; genuinely missing historical facts remain partial.
Daily/total consumption and raw retained facts are unchanged, as is the main five-hour window.
New weekly cycles do not inherit the old cutoff. No additional UI marker is added.
If conflicting retained boundaries leave no authoritative current-week match, an unfiltered
temporary subtotal cannot replace a cycle with exhaustion evidence; the current row stays
unavailable rather than reintroducing extra-allowance costs. Stored history and its tokens remain.

Sources: [API pricing](https://developers.openai.com/api/docs/pricing),
[Astra](https://developers.openai.com/api/docs/models/gpt-6-astra),
[Sol 6.1](https://developers.openai.com/api/docs/models/gpt-6.1-sol),
[Sol](https://developers.openai.com/api/docs/models/gpt-6-sol),
[Luna](https://developers.openai.com/api/docs/models/gpt-6-luna),
[Codex credit card](https://learn.chatgpt.com/docs/pricing#token-rates),
[Codex Fast](https://learn.chatgpt.com/docs/agent-configuration/speed).

## Troubleshooting

- **Not logged in** — run `codex`, sign in with ChatGPT, then refresh TokenLedger OMP.
- **Subscription usage unavailable** — replace an API-key-only login with a ChatGPT login.
- **Session expired or revoked** — sign in again with `codex`.
- **No local history** — check the active Codex data directory and the value of `CODEX_HOME`.
