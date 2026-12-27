# TokenLedger OMP

**A Windows AI usage dashboard with Oh My Pi / Codex usage merging, token tracking, and weekly quota estimates.**

集中查看 AI 用量、费用估算，以及 OMP / Codex 同账号的周额度估算。

[快速安装](#下载与安装) · [English setup](#download-and-install) · [Download / 下载](https://github.com/vavilonska/tokenledger-omp/releases/latest) · [MIT](LICENSE)

![TokenLedger OMP — conceptual workflow / 功能流程示意](docs/assets/overview.svg)

> Independent OpenQuota fork. Estimates are not official balances. / 独立分支；估算不等于官方余额。

[中文](#中文) · [English](#english)

## 中文

基于 [OpenQuota](https://github.com/deviffyy/OpenQuota) 的独立桌面用量面板。集中查看 AI 编程工具的额度、重置时间、Token 用量和费用估算，支持 **Oh My Pi 与 Codex 同账号用量合并、周额度估算和重置周期历史**。

**0.5.26 订阅用量等值**：Codex 用量统一按 credits 换算美元。周详情中，悬停金额或用键盘聚焦它可查看计算依据。若历史记录无法证明完整归属，但同账号本周的零点、后续进度和本机用量互相印证，仍会显示「按本机记录」的整周估算。

**0.5.24 热修**：Antigravity 自动合并新旧账本，保留已删除会话的历史用量。Oh My Pi 刷新会复用未变化的会话，并保留未结束请求对周额度估算的限制。

**0.5.23 源码：Codex 订阅周额度**。进度、节奏和历史图仍看服务端的共享已用比例。周额度改用本机同账号的 Codex 和 Oh My Pi 用量估算，不再拿 API 牌价外推。证据不足时仍可看已知小计，额度显示未知。详见 [Codex 估算规则](docs/providers/codex.md)。

**当前源码**：启用 [Antigravity](docs/providers/antigravity.md) 后，默认从本机标准 `.gemini` 目录和明确标记为 `google-antigravity` 的 pi 记录提取计量数据。Gemini 5 小时／周额度用本机 API 正价和服务器报告的已用比例估算，不是云端账号余额。额度仍优先使用 statusline，必要时整份切换到官方 CLI `/usage`，不直接读取登录凭据，不调用 OAuth 或私有 RPC。

OMP 的 GPT-6.3 Astra 辅助请求只在原始记录能证明档位时恢复计价；已核实的 OMP 19.8.2／19.8.4 费用明细与高级请求计数可共同证明 Standard 或 Fast。Codex 的 **Credit Limit** 单列工作区个人已用量与上限，不计入周估算、额外余额或重置次数。另支持 [Z.ai 中国区](docs/providers/zai.md) 和 [OpenCode 双格式本地历史](docs/providers/opencode.md)。

**0.5.17 OMP 生图统计修复**：通过 `openai-codex` 发起的 OMP 生图请求不再计入文本 Tokens、请求数、费用或周额度估算。更新后刷新 Codex 即可重算；旧周期只扣除有明确 OMP 生图归属的部分，缺失的文本用量不会被抵销。详见[发布记录](docs/releasing.md)。

**0.5.16 OMP 计价修复**：GPT-6.2 Astra／Sol 的标题、探测等辅助请求缺少档位时，可用 OMP 原始费用恢复已核实的档位，从而修复由这些请求引起的“额度不可用”。更新后正常刷新即可重解析仍在的日志；旧记录如果已删源且缺少档位证据，仍不猜价。详见[发布记录](docs/releasing.md)。

**0.5.15 模型更新**　新增 GPT-6.2 Astra 与 Sol 的 API 和购买 credits 计价。Fast 为标准价的 2 倍。Ultrafast 按请求时间计价，太平洋时间 2027 年 3 月 1 日起从 3 倍调整为 6 倍。

**0.5.14 Luna 修复**：OMP title 等辅助请求可从精确 `gpt-6-luna` 的已核实、完整历史费用桶恢复 Standard。普通刷新重解析有源日志，保留请求键、账号归属与 tokens，修正证据删除源后仍留存；显式非法／冲突档位、fork 零费用和无源旧 unknown 仍保留 partial，不猜 priority 倍率。验收、安装包与发布状态见[发布记录](docs/releasing.md)。

**0.5.12 计价更新**：新增 GPT-6.1 Terra，每百万 tokens 的 API 标准价为输入 $1、缓存读取 $0.05、30 分钟写缓存 $1.25、输出 $5；12 小时写缓存 $2.50。超过 272K prompt tokens 时按全请求输入／缓存 2×、输出 1.5× 计价，Fast 再乘 2。购买 Codex credits 独立使用输入 25、缓存读取 1.25、输出 125 credits／百万 tokens，写缓存按普通输入计价；不套用 API 长上下文溢价，不猜 Terra Ultrafast 或历史缺失速度。保留公开版独立身份与数据目录。价格来源及本次实际验收／发布状态见[发布记录](docs/releasing.md)。

**0.5.11 源码更新**：修复 OMP fork 清零费用的继承副本覆盖原请求计费证据。现存源日志会在刷新时自动重解析恢复，保留 tokens、请求键与首次账号，不把 job-widget 一律当 Standard，不覆盖显式非法／冲突档位。两版真实生产扫描已验证当前与受影响上一周期的 API／credits 计价和额度恢复；旧历史其他缺速仍可令 30 日显示 partial。本次仅本地源码交付，不推送、不发布或安装公开产品；详见[发布记录](docs/releasing.md)。

**0.5.10 源码更新**：周期双图固定显示最近 6 个真实周期，按时间升序、最新在右；不足 6 个不补点，取消分页，完整旧历史仍可在下方滚动查看。选最新时跟随新周期，选旧周期时刷新保留，滑出窗口后回最新；左右键与 Home／End 仅在可见窗口内联动两图。Cache rate 的汇总／模型／来源明细统一次色、紧凑字号与弱分隔，最多 1 位小数并去掉 `.0`，计算口径放在悬浮 title，不再常驻占行。未知、零分母及 partial 语义不变。2026-10-23 定向检查与真实组件无头浏览器烟测通过，覆盖明暗／compact、三处悬浮和 320px 窄屏滚动，证据范围见[发布记录](docs/releasing.md)。本次仍仅交付源码，不新建 tag／Release、不安装公开版；已发布下载仍为 0.5.8。

**0.5.9 源码更新**：最近 30 天改为包含今天的 30 个本地自然日，独立历史周期不截断；分享卡使用所选周期自己的金额、credits 标签及完整额度估算。修复 Claude 完整快照被旧副本覆盖、主消息与 advisor 身份碰撞；有源日志可重解析恢复，无源缺证据不猜费用。新增明确 OpenAI 30m／12h 写缓存计价，未知或冲突 Codex 速度保持 partial；补齐 GPT-5.4／5.5 及 Pro 长上下文价，修正 Sonnet 5.5 缓存读取和 Cursor Grok 4.5 Fast 输出价。GPT-5.4／5.5 API Fast 超过 272K 无官方报价，保留用量但不猜金额；购买 credits 仍独立计价。本次仅推送源码，不新建 tag／Release 或公开安装包，现有下载仍为 0.5.8。

**0.5.8 补丁（已发布）**：OMP 的稀疏 `orchestration` object 沿既有桶规则处理：缺省 input／cacheRead 为 0，合法的仅 input/output、仅 output 或空 object 不再让缓存率误变未知；显式非法桶及顶层缺桶仍未知。parser 5→6 使有源日志重扫，持久账本版本不变；输出不计分母，编排用量不重复合计。此修复与旧 snapshot 暂无新字段的显示状态分开，不改变主题、其他提供商或自动刷新策略。

**0.5.7 功能说明（已发布）**：今天／昨天／最近 30 天的用量悬浮明细新增 **Cache rate（缓存命中率）**，展示周期汇总、模型及已有来源分行。按 `Σ缓存读取 tokens / Σ全部 prompt tokens` 加权，输出 tokens 不计分母；OMP cacheWrite 已含 1 小时桶，编排用量只计一次。缺桶、历史缺字段或零分母显示“未知”，已知零缓存且有输入显示 `0%`；与价格／速度完整性独立。保留现有 Token 纳入规则、Other 折叠及公开版隐私边界，不采集对话正文。当前版本验证／安装状态仍以发布记录为准。

**Cursor／Grok 凭据续期边界**：仅 Cursor 的本地 SQLite 凭据会自动续期，写回前会核对仍是同一份登录；刷新期间切换账号或退出登录不会被旧结果覆盖。Cursor 系统钥匙串凭据与 Grok CLI JSON 保持只读，由原客户端维护；有效 Token 继续查询，过期或失效时请在原客户端重新登录。

### 下载与安装

从 [Releases](https://github.com/vavilonska/tokenledger-omp/releases) 选择已发布的 Windows x64 安装程序，安装后从托盘打开 **TokenLedger OMP**。源码版本可能领先于下载版本；其他平台保留源代码支持，安装包和验证范围以各版发布说明为准。

- 独立应用标识：`io.github.vavilonska.tokenledgeromp`。
- Windows 数据：`%APPDATA%\io.github.vavilonska.tokenledgeromp`；数据库：`tokenledger-omp.db`。
- 凭据服务：`io.github.vavilonska.tokenledgeromp.api-key`；应用凭据配置路径：`~/.config/tokenledger-omp`。
- 日志：`%LOCALAPPDATA%\TokenLedger OMP\logs\TokenLedger OMP.log`。

不会迁移或共用其他 TokenLedger/OpenQuota 安装的数据、缓存、API Key 存储或自动启动标识。首次启动使用独立设置；仍可读取同机 Codex、OMP 等工具自身的登录和会话记录。高级 `OPENQUOTA_*` 环境变量名称继续兼容。

### OMP 与 Codex

- 本机 Codex 与 Oh My Pi（OMP）的请求按账号匹配、去重后合并，明细保留来源。独立客户端 pi 的 Codex 用量只计入日汇总，不计入 Codex 5 小时／周 API 牌价或订阅用量 `C`；包含此类活动的时段不用于额度外推。
- 保留 5 小时／周周期用量、服务端观察到的重置时间、历史周周期，以及折叠模型的来源明细。
- 在独立 SQLite 的 `local_usage_events` 薄账本中留存已采集用量；归档、移动、截断或删除对话后不再丢失，重复扫描不重复计数。不保存对话正文或凭据；最近 30 天按包含今天的 30 个本地自然日展示，历史周期保留各自边界。
- **订阅用量等值**：Codex 用量、总览、模型与客户端明细、托盘和分享统一按 25 credits 折合 1 美元。旧记录缺少订阅计价时不借用 API 牌价。其他提供商沿用原计价。
- **周订阅估算**：主行只显示本机订阅用量和账号共享进度，整周估算在周期详情中查看。若从 0% 开始观测，按本机用量 `C`（cr）与扣除疑似外部增量后的进度 `D = P − E` 推算 `Q = 100 × C / D`。订阅等值美元按 25 cr 折合 1 美元，不是 API 费用或官方余额。
- **区间估算**：若周初缺少观测，可按同一周后续连续可信区间的订阅用量与进度增量推算。若历史记录影响完整性，同账号 OMP 提供本周 0% 读数、与服务端进度相符且每次增长都能匹配已计价用量时，可按已记录用量和共享进度估算。两者都要求有效进度至少 5 个百分点。共享进度可能含其他设备的用量；不擅自扣除，也不当作已证实的本机占比。
- **周小计**：订阅用量只计至首次可信的耗尽时刻（含）；后续请求仍保留在 Token、请求数和总消费中。除下述 memory 排除项外，未知模型或速度保留 tokens，已知金额标为 **部分**，不拿不完整的计价区间外推。
- 仅明确 `model_usage` 且 `purpose: "memory"` 的调用排除估算费用贡献，API USD／Codex credits 及日、会话、周和历史周期统一适用；保留 tokens、请求数和原始成本／速度证据。显示为零贡献不代表上游免费。同模型普通请求、title／cache-warm 等其他用途仍按原规则计价，缺失用途不猜为 memory。
- 保留其他提供商、托盘／浮动窗口、主题、用量历史和设置功能。详见 [Codex 提供商文档](docs/providers/codex.md)。

首次更新后请先完成一次完整刷新，再删除希望保留统计的日志。未被采集且没有可恢复解析缓存的历史无法还原；账本保留首次观察时的账号归属，不事后猜测旧日志所属账号。

旧账本仅有 Fast 布尔值时不足以证明 OMP 历史请求速度。有源日志会重新解析；已留存请求证据可用于重算，但源已删除且证据不足时只能保留 tokens 和未知费用，不能还原完整金额。保留了明确 memory 用途的历史在成功刷新后排除估算贡献，不丢失 tokens、请求数或原周期覆盖；缺失用途的历史不推断为 memory。历史周期边界和首次观察账号归属保持不变。

### 开发与验证

需要 Node.js 22+、pnpm 11.11.0、稳定版 Rust 和 [Tauri 2 开发依赖](https://v2.tauri.app/start/prerequisites/)。Windows 安装包采用 Rust GNU target 与 MinGW 工具链。

```powershell
git clone https://github.com/vavilonska/tokenledger-omp.git
cd tokenledger-omp
corepack pnpm install --frozen-lockfile
corepack pnpm tauri dev
# 检查 / checks
corepack pnpm verify:contracts
corepack pnpm check
corepack pnpm test
cargo test --manifest-path src-tauri/Cargo.toml --lib --locked
# Windows 安装包 / installer
corepack pnpm build:installer
```

### 上游与发布边界

**0.5.6** 在主 Codex 账号周剩余额度大于 0%、不超过 3% 时，将刷新间隔从 300 秒缩短为 15 秒；归零后恢复普通频率，新周重新跟踪。首次观察周额度归零后，同周期后续 Token 消费按额外额度处理，其费用不计入订阅周期消费和额度外推，总消费账本仍保留 Token、请求和费用证据；不新增 UI 标记。既有价格和明确 memory 用途排除规则不变。刷新倒计时按后端精确 deadline 逐秒更新。

现有周期历史浮层的上下两图共享周期横轴：上图显示服务器观察到的额度消耗百分比，下图显示周期完整 Token 用量；当前源码只显示最近 6 周期、无分页，完整历史仍在下方保留。保留中文和主题，未知值不补零；不增加独立 WebUI 服务、服务器或依赖。

公开发布的 Windows x64 NSIS 安装包及对应 `.sha256` 见 [Releases](https://github.com/vavilonska/tokenledger-omp/releases/latest)。既往版本见完整 [Releases 列表](https://github.com/vavilonska/tokenledger-omp/releases)；各版验收、安装与发布范围见[发布记录](docs/releasing.md)。

**0.5.5** 区分 Standard、Fast、Ultrafast；GPT-6 Astra 与 GPT-6.1 Sol 的 Ultrafast 按 API／购买积分 6× 计价，不采用套餐额度消耗倍率。OMP 辅助调用不再直接继承主会话速度，缺失或冲突证据保持未知。总计、模型、周期和分享明确标记部分估算；Cost/MTok 只纳入完整计价提供商，并说明覆盖范围，无可用费用时仍显示 tokens。

**0.5.4** 更新价格目录并纳入 GPT-6.1 Sol（每百万 tokens：输入 $2、缓存读取 $0.10、缓存写入 $2.50、输出 $10），支持 Fast 与长上下文计价。Codex credits 按购买积分／PAYG 费率独立估算，不代表套餐内额度消耗。新增本地用量薄账本，覆盖 Codex、OMP、Claude、pi、Grok 和 OpenCode 的已采集用量。

0.5.3 修复 Windows 测试构建：正式程序与测试程序共用 Common Controls 6 清单，解决库测试启动时找不到 `TaskDialogIndirect` 的 `0xc0000139` 错误。无需手动修改测试 EXE。OMP 与 Codex 用量逻辑保持不变。

已从 [OpenQuota 的后续变更](docs/upstream-review.md) 定向移植 Windows 自启、Claude 限流和 HTTPS、Z.ai 分区、OpenCode 本地历史与 Codex 工作区限额；保留凭据续期与 Antigravity 原有配额来源。

目前通过 Releases 手动更新；签名更新源未配置，应用检查更新会返回 `not_configured`。Windows 文件未做 Authenticode 签名。验证范围以 Release 说明为准，见 [发布说明](docs/releasing.md)。

代码采用 [MIT](LICENSE)，保留 OpenQuota 原作者版权。本项目是独立分支，与 OpenQuota、OpenAI 或 Oh My Pi 官方无隶属关系。欢迎 [Issue 和 PR](https://github.com/vavilonska/tokenledger-omp)。

## English

An independent desktop usage dashboard based on [OpenQuota](https://github.com/deviffyy/OpenQuota), showing AI coding quotas, resets, tokens and estimated costs. It supports **same-account Oh My Pi/Codex usage merging, weekly quota estimates and reset-cycle history**.

**0.5.26 subscription usage equivalent.** Codex usage is shown in dollars converted from credits. Hover or focus the amount in cycle details for the calculation. If historical activity prevents full attribution, a corroborated zero reading and local charges that match shared progress can still support a labelled estimate based on recorded usage.

**0.5.24 hotfix.** Antigravity merges legacy and current ledger entries without losing usage from deleted sessions. Oh My Pi reuses unchanged journals while keeping open requests visible to weekly estimates.

**0.5.23 source: Codex weekly subscription estimates.** Progress, pacing and history charts still use the server's shared percentage. The allowance now uses local same-account Codex and Oh My Pi usage, not API list prices. If the evidence is insufficient, known subtotals remain available without a projected allowance. See the [Codex estimation guide](docs/providers/codex.md).

**Current source:** When [Antigravity](docs/providers/antigravity.md) is enabled, local metering is on by default. It uses standard `.gemini` locations and pi records explicitly marked `google-antigravity`. Gemini five-hour and weekly estimates use local API list prices and the server-reported share used, not a cloud account balance. Quotas still come from statusline first, with whole-report fallback to official CLI `/usage`. No direct credential reads, OAuth calls or private RPCs are used for Antigravity.

OMP GPT-6.3 Astra auxiliary calls require affirmative original speed evidence. For OMP 19.8.2 and 19.8.4, matching cost buckets and premium request counts can establish Standard or Fast. Codex **Credit Limit** shows personal workspace usage and cap separately from weekly estimates, extra balance and reset credits. See also [Z.ai China](docs/providers/zai.md) and [OpenCode local history](docs/providers/opencode.md).

**0.5.17 OMP image usage fix:** OMP image-generation requests made through `openai-codex` no longer count toward text tokens, requests, costs, or weekly allowance estimates. Refresh Codex after updating. Older cycles remove only attributable OMP image usage, without masking missing text usage. See [release notes](docs/releasing.md).

**0.5.16 OMP pricing fix:** Title, probe and other auxiliary GPT-6.2 Astra/Sol requests with no recorded tier can recover a verified tier from OMP's original costs, restoring allowance estimates that those requests made incomplete. An ordinary refresh reparses available logs; old records without a source or tier evidence remain unpriced. See [release notes](docs/releasing.md).

**0.5.15 model update**　GPT-6.2 Astra and Sol now have separate API and purchased-credit estimates. Fast uses 2× Standard. Ultrafast uses the request timestamp for the 3× launch price and the 6× price from March 1, 2027 Pacific time.

**0.5.14 Luna repair:** OMP title and other auxiliary requests may recover Standard from verified, complete historical producer cost buckets for the exact `gpt-6-luna` model. Ordinary refresh reparses available logs without changing request identity, ownership or tokens; repaired evidence survives source deletion. Invalid/conflicting tiers, fork-zero costs and source-less old unknown facts remain partial; priority multipliers are not guessed. See [release notes](docs/releasing.md) for verification and delivery status.

**0.5.12 pricing update:** Adds GPT-6.1 Terra at API Standard rates of $1 input, $0.05 cached input, $1.25 30-minute cache writes and $5 output per million tokens; 12-hour writes cost $2.50. Prompts above 272K reprice the whole request at 2× input/cache and 1.5× output; Fast costs another 2×. Purchased Codex credits independently use 25 input, 1.25 cached-input and 125 output credits per million tokens, with cache writes billed as input and no API long-context premium. Terra Ultrafast and missing historical speed remain unpriced. Public application/data isolation is unchanged. See [release notes](docs/releasing.md) for sources and actual verification/delivery status.

**0.5.10 source update:** The linked charts always show the latest six real cycles, oldest to newest, without pagination or fabricated points; the complete older history remains scrollable below. Latest selection follows new cycles, while older selections survive refresh until leaving the visible window. Arrow keys and Home/End stay within that window. Cache-rate summaries, models and source variants share muted typography, compact density and lightweight separators, with at most one decimal and no trailing `.0`; one hover title replaces permanent calculation copy. Unknown, zero-denominator and partial semantics are unchanged. Targeted checks and isolated real-component headless browser acceptance passed on 2026-10-23, including themes, three period hovers and 320px scrolling; see the [release record](docs/releasing.md) for scope. This remains a source-only delivery, without a new tag/Release or public-edition installation; the published download remains 0.5.8.

**0.5.9 source update:** Last 30 Days contains exactly 30 local calendar dates including today, without truncating independent historical cycles. Share cards use the selected cycle's own API/credit values, labels and complete allowance estimate. Claude retention preserves fuller snapshots and separates advisor identities; available logs can repair old collisions, but missing evidence is not invented. Explicit OpenAI 30m/12h cache writes are priced separately from Claude 1h writes; unknown/conflicting Codex speed stays partial. The supplement corrects GPT-5.4/5.5 and Pro long-context prices, Sonnet 5.5 cache reads and Cursor Grok 4.5 Fast output. GPT-5.4/5.5 API Fast above 272K has no published rate and remains unpriced; purchased credits retain their independent rate card. This delivery updates source only, without a new tag, Release or public installer; the existing download remains 0.5.8.

**0.5.8 patch (released):** Sparse OMP `orchestration` objects now reuse the existing bucket contract: omitted input/cacheRead are zero; input/output-only, output-only and empty objects no longer make cache rates unknown. Explicit invalid buckets and missing top-level buckets remain unknown. Parser 5→6 reparses available sources without changing the durable ledger schema. Output stays outside the denominator, and orchestration is counted once. This is separate from older snapshots lacking new fields; themes, other providers and automatic refresh policies are unchanged.

**0.5.7 feature notes (released):** Today / Yesterday / Last 30 Days usage popups show **Cache rate** for the period, each model and existing source/variant rows. Rates use `sum(cache-read tokens) / sum(all prompt tokens)`, never an average of percentages or an output-token denominator. OMP cache writes already include the one-hour bucket, and orchestration is counted once. Missing buckets, legacy fields or a zero denominator remain unknown; known zero cached input with positive prompt tokens shows `0%`. Cache completeness is independent of pricing/speed completeness. Existing token inclusion, Other folding and public-edition privacy boundaries remain unchanged; no conversation text is collected. Validation and installation status remain documented in the release record.

**Cursor/Grok credential renewal:** Only local Cursor SQLite credentials are automatically renewed, with a conditional write that preserves account switches and logout during refresh. Cursor system-keychain credentials and Grok CLI JSON remain read-only and are maintained by their original clients. Valid tokens continue to be queried; expired or rejected credentials require signing in again through the original client.

### Download and install

Choose a published Windows x64 installer from [Releases](https://github.com/vavilonska/tokenledger-omp/releases), then open **TokenLedger OMP** from the tray. Source may be ahead of the download. Other platforms retain source support; check each release for available packages and validation scope.

- Independent application ID: `io.github.vavilonska.tokenledgeromp`.
- Windows data: `%APPDATA%\io.github.vavilonska.tokenledgeromp`; database: `tokenledger-omp.db`.
- Separate credential service: `io.github.vavilonska.tokenledgeromp.api-key`; app credential configuration: `~/.config/tokenledger-omp`.
- Logs: `%LOCALAPPDATA%\TokenLedger OMP\logs\TokenLedger OMP.log`.

It does not migrate or share other TokenLedger/OpenQuota installations' data, caches, API-key storage or autostart identity. It starts with independent settings, while reading the local Codex/OMP clients' own authentication and session records. Advanced `OPENQUOTA_*` environment names remain compatible.

### OMP and Codex

- Combines deduplicated local Codex and Oh My Pi (OMP) requests after account matching. Breakdowns retain source labels. Codex usage from the separate pi client counts only toward daily totals, not five-hour or weekly API values or subscription usage `C`. A period containing such activity cannot be used for projection.
- Preserves five-hour/weekly usage, server-observed reset times, historical weekly cycles and source labels inside folded model groups.
- Retains observed usage in the independent SQLite `local_usage_events` ledger. Archiving, moving, truncating or deleting conversations does not erase collected usage, and repeat scans do not double-count it. Conversation text and credentials are not stored. Last 30 Days uses 30 local dates including today; historical cycles retain their own boundaries.
- **Subscription usage equivalent:** Codex uses 25 credits per dollar across the dashboard, totals, breakdowns, tray and shares. Missing credit history never falls back to API list prices. Other providers retain their own pricing.
- **Weekly subscription estimate:** The row shows local subscription usage and shared progress. Open cycle details for the projected allowance. From a zero baseline, local credits `C` and progress net of suspected external usage `D = P − E` give `Q = 100 × C / D`. Subscription-equivalent USD uses 25 cr per dollar, not API charges or an official balance.
- **Interval estimates:** Use positive local usage and progress within a continuous, reliable part of a week. If attribution is incomplete, a separate estimate can use a same-account zero from OMP, shared progress corroborated by the server and priced local usage for each increase. Both require at least five percentage points. Shared progress may include other devices; no unverified amount is deducted.
- **Weekly subtotals:** Local subscription usage includes requests through the first reliable exhaustion observation. Later requests still count toward tokens, requests and overall consumption. Except for the explicit memory exclusion below, unknown models or speeds retain tokens and mark known subtotals **partial**. A partially priced interval is never extrapolated.
- Only explicit `model_usage` calls with `purpose: "memory"` are excluded from estimated cost contributions, in API USD and Codex credits across daily, session, weekly and historical cycles. Tokens, requests and original cost/speed evidence are retained; a zero contribution does not mean the upstream call was free. Ordinary requests on the same model and other purposes such as title/cache-warm keep their normal pricing rules; missing purposes are never guessed to be memory.
- Retains other providers, tray/floating modes, themes, history and settings. See the [Codex provider guide](docs/providers/codex.md).

Complete a full refresh after updating before deleting logs you want to retain. Unobserved history without a recoverable parsed cache cannot be restored; retained events keep their first-observed account scope rather than guessing old logs' ownership.

After a successful refresh, retained historical facts with explicit memory purpose are re-estimated under this exclusion even if the source log was deleted, without losing tokens, requests or original cycle coverage. Historical facts missing that purpose keep the previous pricing/partial rules; cycle boundaries and first-observed account ownership are unchanged.

### Development and validation

Requires Node.js 22+, pnpm 11.11.0, stable Rust and [Tauri 2 prerequisites](https://v2.tauri.app/start/prerequisites/). Windows builds use the Rust GNU target and MinGW. Use the clone, development, check and installer commands above.

### Upstream and release boundaries

**0.5.6** shortens the primary Codex account's refresh interval from 300 to 15 seconds while weekly remaining quota is above 0% and at most 3%. Ordinary frequency resumes at zero; a new week restores quota tracking. After the first observed weekly zero, later consumption in that cycle is treated as extra allowance: its cost is excluded from subscription-cycle spend and allowance extrapolation, while the total ledger retains tokens, requests and cost evidence. No new UI badge is added. Existing pricing and explicit memory-purpose exclusions are unchanged. The countdown updates every second from the backend's precise deadline.

The cycle-history popup has two stacked charts sharing the cycle axis: server-observed quota-used percentage above and complete cycle tokens below. Current source shows only the latest six cycles without pagination, while retaining the full history below, Chinese labels and themes. Unknown values remain gaps rather than zero. No separate WebUI service, server or dependency is added.

Find the published Windows x64 NSIS installer and its `.sha256` under [Releases](https://github.com/vavilonska/tokenledger-omp/releases/latest). Previous packages are listed under [all Releases](https://github.com/vavilonska/tokenledger-omp/releases); see the [release record](docs/releasing.md) for each version's verification, installation and publication scope.

**0.5.4** refreshes price catalogs and adds GPT-6.1 Sol (USD per million tokens: input $2, cached input $0.10, cache writes $2.50, output $10), including Fast and long-context pricing. Codex credits independently estimate purchased-credit/PAYG rates, not included plan-limit consumption. A compact local ledger retains observed Codex, OMP, Claude, pi, Grok and OpenCode usage.

0.5.3 fixes Windows test builds: application and test executables share a Common Controls 6 manifest, resolving the library-test startup error `0xc0000139` caused by an unavailable `TaskDialogIndirect`. Test executables no longer need manual patching. OMP and Codex usage logic is unchanged.

Selected [OpenQuota changes](docs/upstream-review.md) cover Windows startup, Claude throttling and HTTPS, Z.ai regions, OpenCode history and Codex workspace limits. Credential renewal and the existing Antigravity quota sources remain in place.

Update manually through Releases. A signed in-app feed is unconfigured; checks return `not_configured`. Windows binaries are not Authenticode-signed. See each release for its actual validation scope and [release documentation](docs/releasing.md).

[MIT](LICENSE), retaining the OpenQuota copyright. This is an independent fork, not an official OpenQuota, OpenAI or Oh My Pi product. [Issues and pull requests](https://github.com/vavilonska/tokenledger-omp) are welcome.
