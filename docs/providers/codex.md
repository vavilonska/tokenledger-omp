# Codex

TokenLedger OMP tracks shared Codex subscription limits and local Codex and Oh My Pi usage.
Daily totals also include Codex usage from the separate pi client.

## What it tracks

| Metric                           | Meaning                                                      |
| -------------------------------- | ------------------------------------------------------------ |
| Session                          | Usage remaining in the current session window                |
| Weekly                           | Usage remaining in the weekly window                         |
| Spark / Spark Weekly             | Model-specific limits when they are reported for the account |
| Credit Limit                     | Personal workspace credit usage and cap, as reported by Codex |
| Extra Usage                      | Additional usage credits reported by Codex                   |
| Rate Limit Resets                | Available reset credits                                      |
| 5h plan equiv.                   | Subscription usage in the current five-hour window (USD)     |
| Weekly plan equiv.               | Local subscription usage through the cutoff (USD)             |
| Weekly subscription estimate     | Estimated full-week equivalent based on available evidence   |
| Weekly cycle history             | Actual server-observed windows, including early resets       |
| Today / Yesterday / Last 30 Days | Local Codex, Oh My Pi and pi usage                           |
| Usage Trend                      | Recent local usage over time                                 |

**Credit Limit** is the read-only `spend_control.individual_limit` from the same quota response.
It preserves the reported amounts even above the cap. Only the progress bar is capped at 100%.
It is not an extra balance, subscription window or reset credit and does not affect estimates,
refresh acceleration, pacing, alerts or redemption.

## Sign-in and local data

Sign in with the Codex CLI by running `codex` and choosing your ChatGPT account. TokenLedger OMP reads the
same authentication data and respects `CODEX_HOME` when it is set. API-key-only sessions can produce
local usage history, but they cannot provide ChatGPT subscription limits.

Spend history is calculated locally from the Codex `sessions` and `archived_sessions` logs. When Oh
My Pi is authenticated to the same Codex account, TokenLedger OMP also reads its session JSONL files
from the default directory and explicitly registered local sessions, including companion subagent
logs. The separate pi client's Codex usage contributes only to daily totals. API list prices and
credit rates are applied separately, subject to the exclusions below. No `/stats` command or
`stats.db` export is required. Assistant request usage and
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

## 周订阅估算 / Weekly subscription estimate

### 中文

**进度不做归因调整。** 当前主周的基线是新鲜的服务端 `wham` 读数。`P` 是同一账号、同一重置周期
共享的原始已用百分比，三个客户端不能相加。进度、节奏、历史百分比图只用 `P`，不改用估算分母。
本机日志中的同周限额观测可补充时间线，不能拿旧缓存冒充当前读数。重置时间的小幅漂移不另开一周；
确认提前重置后另起周期，不跨重置计算跳升，也不继承上一周的扣除或耗尽时刻。
如果旧周进度在新周起点后仍原样重复，但这些读数都早于新周首次观测，确认重置后按新周起点分账。
旧周计费截止不晚于分界前最后一条可信读数；滞后读数不延长旧周，也不算作新周用量。
若本机历史已确认分界，随后服务端只报出同一周期的秒级取整差异，当前周和历史沿用已保存的分界。
Codex CLI 恢复会话时可能先写入旧限额缓存。这条记录仍参与历史核对，但单凭服务端首次新周读数之前的本机缓存，不否决新周估算。
空闲时随查询时间移动的 0% 截止时间不另开周期。新周的 0% 已经服务端和本机日志共同确认，
旧周仅短暂回报一次不变的读数、随后服务端又确认新周时，旧读数不延长统计截止。重复回退或读数变化仍按冲突处理。

**本机用量与 API 牌价分开。** `C` 是同账号 Codex 和 Oh My Pi 请求去重后的本机订阅用量估算，
单位为 credits（`cr`）。独立客户端 pi 的 Codex 用量只计入日汇总，不计入 Codex 5 小时／周 API 牌价
或 `C`。包含这类活动的时段不能用于外推；若首次读数已非零，仍可从这类活动结束后的可信读数开始估算。
周 API 牌价和 `C` 都只计算至该周首次可信的耗尽观测，恰好同一时刻的请求计入，
之后的请求不计入。它们不是全周总消费；全周 Token、请求数及日／总消费仍保留后续用量。
耗尽边界不能确定时不据此外推。计量和观测留在本机，不上传会话日志，不把对话正文或凭据存入用量账本。

**如何判断疑似外部用量？** `E` 是共享额度中疑似来自本机以外的增量，单位为百分点，不代表已查明
使用者或实际扣费。仅比较同一周期内相邻的可信观测。需要检查跳升区间及周边是否存在本机活动，
包括在途请求；没有计价金额不等于没有活动。`G = 10 分钟` 是暂定的静默保护窗，不是服务器的延迟保证。
观察尚未结束时先等待。未用不同刷新频率下的实测数据验证上报延迟和误判风险前，静默跳升只做
**影子评估**，不从 `P` 实扣，`E`、全周分母和依赖它们的估算均未知。只有完成标定且证据充分，才可启用扣除；
若能确认本周没有需要扣除的跳升，则 `E = 0`，不必等标定才能估算。

**从 0% 开始观测时**，分母 `D = P − E`。只有 `C > 0`、订阅计价与本机覆盖都完整、
`5 ≤ D ≤ P ≤ 100` 且无其他隐藏原因时，才显示 `Q = 100 × C / D`。门槛是扣除后的 **5 个百分点**，
不是 5 cr。例：`C = 50 cr`、`P = 10`、`E = 0`，则 `Q = 500 cr`；订阅等值美元把 `C` 和 `Q`
都除以 25，即 2 美元和 20 美元。它们不是 API 牌价、订阅账单或官方余额。

**首次读数已非零时**，不拆分起点前的消耗，也不拿本机累计小计直接除以共享进度。周期详情改用
「区间估算」：从最近一次断档或无法归因的变化之后，取同周连续可信读数。只计起点之后、截止时刻
及之前的本机订阅用量 `ΔC`，对应共享进度增加 `ΔP` 个百分点。要求 `ΔC > 0`、`ΔP ≥ 5`。
例如从 26% 到 31% 用了 50 cr，整周估算为 `100 × 50 / 5 = 1,000 cr`。31% 仍是账号共享进度，
本机累计小计也不变。将鼠标移到周详情的「订阅用量等值」金额上，或用键盘聚焦它，可查看换算和统计截止。

**按本机记录估算**：当旧日志未闭合等原因使完整归属无法确认时，仍可用同账号、同一重置周期的
OMP 历史 0% 读数和服务端进度估算。要求两路正进度读数在一次轮询容差内吻合、进度单调且至少达到
5%，每段增幅都有独立的已计价本机用量。仅计算从零点后到截止时刻的已记录用量。此结果标注
「按本机记录」，不代表已排除其他设备用量；未记录的使用和跨设备共享都会影响结果。

读数冲突、缺价、耗尽边界存疑或独立 pi 活动影响本周时，不采用上述按本机记录的估算。
连续区间估算不跨越观测缺口；只有起点前缺价时，累计小计仍标为部分估算。各周独立计算。
旧快照缺少估算时仍可查看已有账期和用量，不套用当前周比例或旧 API 金额。

**已结束周期的历史参考**：如果无法核实全部归属，但能核对该账号同一周期的统计截止、已计价订阅小计和共享进度，可用 `已知 credit ÷ 25 ÷ 已用比例` 给出美元参考值。缺价时仅含已计价部分，不将未定价请求算作免费。该参考不扣除其他设备的用量，不改变原始共享进度，也不替代当周的估算规则。

### English

**Progress stays unadjusted.** A fresh server `wham` response anchors the current main week.
`P` is the raw shared percentage used by one account in one reset cycle. Never sum the clients'
percentages. Progress, pacing and percentage charts use `P`, not the estimation denominator.
Local observations can fill in the timeline, but a cached reading is not a current baseline.
Small reset-time shifts do not start a week. A confirmed early reset does: no jump, deduction
or exhaustion cutoff carries across that boundary.
If the old percentage repeats after the new week's start but strictly before its first observation,
confirmation still splits requests at the new start. The old billing cutoff stays at or before the
last trusted reading preceding that boundary. Delayed repeats do not count toward either week.
If local history already established the boundary and the server rounds the same deadline slightly
differently, both the current total and history keep the saved split.
When the CLI resumes, it may log a cached limit. The historical check still uses that receipt,
but a cached reading alone before the first new server poll does not invalidate the new estimate.
Idle 0% deadlines that move with the observation time do not start cycles. Once the server and
local logs agree on a new zero, a single brief repeat of the previous percentage and deadline
does not extend the old week if the next poll confirms the new one. Changed or repeated returns
still count as conflicts.

**Separate usage from API prices.** `C` estimates local subscription usage in credits (`cr`)
from deduplicated same-account Codex and Oh My Pi requests. Codex usage from the separate pi client
counts only toward daily totals, not five-hour or weekly API values or `C`. Never project across
such activity. A mid-week estimate may start from a reliable reading after the activity ends.
Both `C` and the weekly API list-price subtotal include requests through the first reliable exhaustion
observation, including the instant itself. Neither is a full-week bill. Later requests still contribute to cycle tokens,
request counts and daily/overall consumption. An ambiguous cutoff prevents extrapolation.
Metering and observations stay local. Session logs are not uploaded; the usage ledger contains
neither conversation text nor credentials.

**Attribution is uncertain.** `E` is the suspected external increase in percentage points, not a
confirmed charge or identification of another user. Only adjacent reliable readings within the same
week can establish a jump. Check the interval and surrounding time for local activity, including
in-flight requests. Zero cost does not imply inactivity. The provisional guard window `G = 10 minutes`
is not a server latency guarantee. An unfinished observation stays pending. Until measured reporting
lag and false positives have been evaluated at multiple refresh rates, quiet jumps run in **shadow
mode** only: nothing is subtracted from `P`, and `E`, the full-week denominator and the estimate
based on them remain unknown. Deductions require calibration and sufficient evidence. A week with no qualifying jump
can still use `E = 0` when the evidence rules out a deduction.

**From a zero baseline**, the denominator is `D = P − E`. The estimate `Q = 100 × C / D`
requires `C > 0`, complete subscription pricing and local coverage, `5 ≤ D ≤ P ≤ 100` and no other
reason to withhold it. The minimum is **5 percentage points after deductions**, not 5 cr.
For example, `C = 50 cr`, `P = 10` and `E = 0` yield `Q = 500 cr`. Divide both `C` and `Q` by 25
for subscription-equivalent USD ($2 and $20), not API list value, a subscription invoice or an
official balance.

**If the first reading was nonzero**, cycle details can show an **interval estimate**. Use one
continuous, trustworthy segment after the last gap or unattributed change within that week. Count
only local subscription credits `ΔC` after the start through the cutoff, and the matching increase
`ΔP` in shared usage. Both `ΔC > 0` and `ΔP ≥ 5` percentage points are required. For example, 50 cr
from 26% to 31% projects to `100 × 50 / 5 = 1,000 cr`. The cumulative local subtotal and raw 31%
remain unchanged. Hover or focus the subscription amount in cycle details to see the calculation.

**Based on recorded usage:** If incomplete attribution blocks the preceding methods, an observed
zero in the same account's OMP history can anchor the same week. Positive OMP and server readings
must agree within a polling interval, progress must be monotonic and at least 5%, and every rise
needs its own priced local activity. Only recorded usage after the zero through the cutoff counts.
This labelled estimate cannot rule out other devices or missing activity. Conflicting readings,
uncertain exhaustion, missing prices or separate pi activity prevent this estimate.

Continuous intervals never span gaps or disputed boundaries. Missing prices only before the interval
leave the cumulative subtotal partial. Each week is estimated independently. Older snapshots
without one retain their cycles and usage; neither today's percentage nor an old API amount fills the gap.

**Historical reference for closed cycles:** If attribution is incomplete but the same account's cutoff, priced subscription subtotal and shared progress can be matched within the cycle, a USD reference uses `known credits ÷ 25 ÷ fraction used`. Missing charges are not treated as free. This ratio does not subtract other devices' usage, change the reported percentage or replace the current-week rules.

## Weekly history and model details

Hover the weekly subscription row to see reset-cycle history. Hover, focus, or click a
cycle's Token count to open its complete four-column model table: model, Token usage and cycle
Token share, consumption and cycle cost share, and deduplicated requests with valid usage. Models
are not folded into “Other”. Model amounts and cost shares use that cycle's subscription-equivalent
USD values, including for historical cycles. A model's Token share can differ sharply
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

Cycle boundaries follow observed reset times, including matching Oh My Pi anchors, rather than
calendar weeks. TokenLedger OMP preserves reconstructed cycles in its account-scoped database.
It does not guess whether a reset was automatic, global or banked.

## Subscription usage equivalent

Codex amounts in the overview, usage rows, details, tray and shares are always calculated from
credits and displayed in USD. Other providers keep their own pricing. The comparison below
explains why the equivalent can differ from API list prices; it is not a second charge.

Standard list rates per million tokens (rates verified on 2026-12-20; GPT-5.6 Sol list rates verified on 2026-12-04):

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
The display uses **2,500 credits = $100**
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

GPT-6.3 Astra auxiliary `model_usage` requests, including job captions and widgets, may omit
the tier. Recovery requires an original `openai-codex` / `openai-codex-responses` completion
(`stop`, `toolUse` or `length`) with complete token buckets matching a positive total.
For OMP 19.8.2 and 19.8.4, positive itemized costs that uniquely match Standard or Fast and agree
with `premiumRequests` (0 or 1) can establish the auxiliary call's own speed, independent of a
Standard or Fast branch. The producer cost is not the displayed estimate. Zero-cost evidence
can establish only Standard with an explicit zero counter and no nonstandard branch setting.
Invalid or contradictory tiers and inherited or unverified fork copies block recovery.
Refresh rereads available logs. Missing evidence is never invented from retained tokens.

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
with the reported total, that total is preserved but the estimate remains incomplete,
even with explicit speed. A zero total with nonzero buckets also stays incomplete;
empty cancelled replies do not affect the estimate. Malformed orchestration likewise cannot
establish speed or cost outside the explicit memory exclusion.
Cycle estimates cover locally available Codex and same-account Oh My Pi logs, not unrecorded
cloud activity or actual billed credit deductions.

Other unpriced requests retain tokens in daily, model, folded Other and cycle views. Known-cost subtotals
are marked **partial** in the app and screenshots; fully unpriced amounts are unavailable,
not zero. Cost/MTok excludes incomplete providers rather than dividing partial cost by all tokens,
and labels averages that cover only the fully priced subset. Model shares use tokens for partial
periods. Without per-model completeness in older snapshots, detail amounts are conservatively
marked partial whenever their period is incomplete.

The legacy API cache is separate. The old pricing preference no longer affects the display.
Older snapshots without a credit history never substitute API charges. Refreshing
rebuilds cycle estimates from available logs and retained usage facts; it preserves older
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
percentage. A partially priced period cannot itself be extrapolated.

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
New weekly cycles do not inherit the old cutoff.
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
