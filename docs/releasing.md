# 发布 / Releasing TokenLedger OMP

## 0.5.30 历史与部分估算 / Historical and partial quota estimates

Codex 已结束的周期在能核对本机订阅小计和共享进度时显示历史参考。Antigravity 在同窗金额只有部分可计价时，也能显示额度参考。两者都不代表官方余额；没有同周期进度时不借用其他周的数据。

Closed Codex cycles can show a historical estimate from matching local subscription charges and shared progress. Antigravity can show a reference based on the priced part of the same window. Neither figure is an official balance, and percentages never carry across cycles.

## 0.5.29 Antigravity 周期明细 / Antigravity usage windows

窄窗下每周金额与标题按整组排列。没有本机用量、还在等待重置时间、仅有历史记录时分别说明，不显示同一个「暂无数据」。

Keep weekly readings and labels intact on narrow panels. Distinguish an empty local window from a missing reset time or a window with only historical data.

## 0.5.28 Antigravity 配额显示 / Antigravity quota display

修复 Windows 用户目录有 `.agents` 等项目标记时，Antigravity 无法通过官方 `agy /usage` 刷新配额的问题。若暂时读不到配额，面板会说明原因，并保留已有的本机用量和历史。

Antigravity can now refresh quotas via the official `agy /usage` even when the Windows user directory contains project markers such as `.agents`. If quotas are unavailable, the panel explains why and keeps local usage and history accessible.

## 0.5.27 窄窗周用量 / Narrow weekly row

在托盘窄窗中，周订阅标题和金额按整组换行，不拆开共享进度或把标题末字留在下一行。

The tray keeps the weekly title and reading together as two intact groups when space is tight.

## 0.5.26 Codex 订阅用量等值 / Codex subscription usage equivalent

- Codex 订阅用量统一按 credits 换算美元，移除计价切换和并列的 API 牌价。周详情中悬停或聚焦金额可查看统计截止、积分和换算。
- 旧日志无法证明完整归属时，可根据同周已观测的 0% 起点、互相印证的进度和已计价的本机请求估算。结果标明「按本机记录」，不代表官方额度。

Codex now shows one credit-based USD amount. Hover or focus it in weekly details for the
calculation. An observed zero, corroborated progress and local charges can support a labelled
recorded-usage estimate even when earlier journals prevent complete attribution.

## 0.5.25 周订阅等值 / Weekly subscription view

- 周订阅主行保留本机小计和共享进度，悬停不再叠加长提示。周期详情只显示可用数字或一条原因，计算依据按需展开。
- 本周第一次读数已非零时，同一可信区间内的共享进度增加至少 5 个百分点且本机订阅用量完整、为正，才显示标明「区间外推」的整周估算。不把早期消耗算进区间，也不改写共享进度。

The weekly row shows the local subtotal and shared progress without a duplicate tooltip. Expand
the calculation in cycle details. When the first reading is nonzero, a labelled interval estimate
requires at least five percentage points of reliable progress and positive, fully priced local
usage over the same interval. Earlier usage and raw shared progress are not adjusted.

## 0.5.24 本地用量热修 / Local usage hotfix

- Antigravity 首次刷新时将旧步骤转为摘要键，与已有记录合并。已删除会话的历史用量仍保留，重复扫描不重复计数。
- Oh My Pi 沿会话分支匹配回复，包括工具并发返回和穿插的设置变更。已读会话可复用；仍在进行或归属不明的请求不会被视为静默。长期停写的旧会话只限制历史区间。

Antigravity merges old and current step records under hashed keys, including usage from deleted transcripts.
Oh My Pi follows reply branches through settings changes and parallel tool results. Unchanged files can be reused
without treating open or ambiguous activity as silence. Long-inactive journals no longer block every future week.

## 0.5.23 Codex 订阅周额度（源码） / Weekly subscription estimates (source)

- 当前周和历史周分别估算。API／credits 两种显示模式共用同一周的订阅估算，不再从 API 牌价外推。
  本机同账号 Codex 和 Oh My Pi 的去重用量按 credits 估算为 `C`。独立客户端 pi 的 Codex 用量只计入
  日汇总，不计入 Codex 5 小时／周 API 牌价或 `C`；有这类活动的周不显示整周估算 `Q`。`C` 与周 API 牌价小计均计至
  首次可信的耗尽观测（含），不是全周总费用；后续请求仍计入 Token、请求数和总消费。
- 新鲜的服务端 `wham` 读数提供当前周基线。进度、节奏和图表仍用原始共享已用百分比 `P`。
  疑似外部增量 `E` 以百分点计。静默保护窗暂定 `G = 10 分钟`；在不同刷新频率下实测并验证
  上报延迟与误判风险前，静默跳升仅作影子评估，不实扣，也不把未知 `E` 当零。确认无需扣除才用 `E = 0`。
- 分母 `D = P − E` 至少为 **5 个百分点**。仅当 `C > 0`、`5 ≤ D ≤ P ≤ 100`、计价与覆盖完整且无其他
  疑点时展示 `Q = 100 × C / D`。订阅等值美元将 `C` 和 `Q` 同除以 25，不是官方余额或 API 账单。
  冷启动缺基线、混合用量无法拆分、观测冲突、仍在等待或耗尽边界存疑时隐藏整周估算。
- 真正提前重置另起周期。旧快照缺估算仍保留已有账期和用量，不跨周补值。计量与观测留在本机，
  不上传会话记录，账本不保存对话正文或凭据。详见 [Codex 估算规则](providers/codex.md)。

Each current or historical week has one subscription estimate across API and credit modes.
Local usage `C` uses deduplicated same-account Codex and Oh My Pi requests, not API list prices.
Codex usage from the separate pi client counts only toward daily totals, not five-hour or weekly
API values or `C`. Any such activity in a week prevents a projection `Q` for that cycle.
Both `C` and the weekly API subtotal stop at the first reliable exhaustion observation, inclusive.
Later requests still count toward tokens, requests and overall consumption.

A fresh server `wham` reading anchors the current week. Progress, pacing and charts retain the raw
shared percentage used `P`. Suspected external usage `E` is in percentage points. Quiet jumps use
a provisional `G = 10 minutes` guard window in shadow mode. Deductions require measured reporting
lag and false-positive assessment at multiple refresh rates. Until then a suspected jump leaves `E`
unknown, not zero. A confirmed absence of deductions allows `E = 0`.

The denominator `D = P − E` must reach **5 percentage points**. `Q = 100 × C / D` requires `C > 0`,
`5 ≤ D ≤ P ≤ 100`, complete pricing and coverage, and no unresolved uncertainty. Divide both `C` and
`Q` by 25 for subscription-equivalent USD, not an official balance or API bill. A cold start without a
baseline, inseparable mixed usage, conflicts, pending evidence or an uncertain exhaustion boundary
withholds the weekly projection.

Confirmed early resets start new cycles. Older snapshots keep their cycles and usage without borrowing
estimates from another week. Metering and observations stay local. Session logs are not uploaded;
the ledger stores neither conversation text nor credentials. See the [Codex guide](providers/codex.md).

## 0.5.22 Windows 启动与托盘恢复 / Windows startup and tray recovery

- 从开始菜单或桌面快捷方式首次启动就显示面板。再次点击会唤回同一窗口。托盘模式下，登录自启仍在后台运行。
- 从非活动的隔离桌面启动时，程序会在占用单实例锁和 WebView2 数据目录之前退出，避免阻挡正常桌面启动。
- 如果 Windows 同时拒绝图标和提示文字更新，程序会在五秒后重试，必要时重建托盘图标。仍失败时，本次运行会切换为带任务栏入口的独立窗口。

Windows shortcuts now open the dashboard on first launch and bring it back
on subsequent launches. Login startup stays quiet in tray mode. A launch on
an inactive, isolated desktop exits before acquiring the single-instance lock
or opening WebView2. If Explorer rejects both tray updates, the app retries
after five seconds, recreates the icon if needed and opens a standalone window
if registration still fails.

## 0.5.21 计价修复 / Pricing fixes

- 新增 GPT-6.3 Astra 的 API 美元与购买积分计价，支持 Standard 和 Fast。升级后刷新 Codex，可根据仍在的原始日志恢复符合条件的 OMP 19.4.11 和 19.5.1 摘要和标题请求的速度档位。详见[计价规则](providers/codex.md)。
- 共享价表将 Gemini 4 Hydrogen 的 tiered xhigh 请求按标准价计入支持用量统计的来源。Antigravity 卡片仍只显示配额。

GPT-6.3 Astra now has separate API and purchased-credit estimates at Standard and Fast speeds.
Refresh Codex after upgrading to recover eligible OMP 19.4.11 and 19.5.1 recap and title-fork tiers.
The shared price table recognizes the Hydrogen tiered xhigh alias for sources with usage logs.
The Antigravity card continues to show quotas only.

## 0.5.20 计价、配额刷新与详情窗 / Pricing, quota refresh and detail windows

- 对有请求记录的来源，只有 token 与费用证据一致时才恢复缺失的速度档位。API 美元价与购买的 Codex credits 分别按请求日期计价；总量冲突或价格未知时不补猜。`gemini-4-hydrogen-tiered-high` 按 Hydrogen 计价；没有 `-high` 的 `gemini-4-hydrogen-tiered` 不视为同一别名。
- 升级后，旧 OMP 账本若没有保存速度未知的原因，只有源日志仍在时才重新判断。旧记录若已把显式零总量改写为分桶之和，又已删除源日志，就无法还原原报数。来源独立报告的费用与按 token 估算的费用分开处理。
- 补充价卡现在从本项目的 [公开价表](https://github.com/vavilonska/tokenledger-omp/blob/main/src-tauri/resources/pricing_supplement.json) 刷新，与安装时内置的价表同源。
- Antigravity 的 5 小时和每周配额到期时合并刷新，并撤下过期值。重置时间的小幅漂移不另算一周；真正提前重置时保留上一段已观测的配额。记录的是最后一次观测的占用比例，不是实耗 token 数或费用。
- 优先采用新鲜的官方 statusline；需要后备时，先检查 Windows 官方 `agy` 是否支持 `--settings`，再用隔离配置运行 `/usage`。只有能更新所需配额桶的 CLI 报告才整份替换，不拼接两个来源，也不读取登录凭据。
- 桌面端的用量、周期和重置积分详情在主窗旁空间较多的一侧打开。移入详情时主窗保持可见；有嵌套模型详情时，第一次 `Escape` 先关闭模型详情。浏览器中仍使用内联卡片。

Missing speed tiers are recovered only from consistent request evidence. API prices
and purchased Codex credits use separate rate cards for the request date. Conflicting
totals or an unknown rate leave the estimate incomplete. The bundled supplement
and its online updates now come from this project's public pricing table.
Older OMP entries with an unexplained speed need their source log before a tier can
be recovered. If an older parser replaced a reported zero total with the bucket sum
and the source is gone, the original zero cannot be reconstructed. An independently
reported charge is not an estimate from conflicting token counts.

Expired Antigravity quotas are withdrawn and refreshed together. Reset-time jitter
does not start a second week; an early reset preserves the preceding observations.
The history records the last observed percentage, not tokens spent or money charged.
A fresh official statusline takes precedence. A qualifying Windows `agy /usage`
report replaces it as a whole; the two sources are never mixed.

On desktop, details open to the left or right of the main window, depending on space.
Escape closes nested model details first. Browser views keep the inline cards.

## 0.5.19 Antigravity 配额来源 / Antigravity quota sources

- 先读取新鲜、仅含当前配额的本机 statusline 快照；没有可用桶时，才在 Windows
  尝试未受企业管理的 Google 官方 `agy.exe` 稳定版 1.1.11 或更新版本。
- CLI 后备在临时工作区和配置中仅执行 `/usage`，不会发起模型轮次或改写用户设置。
  TokenLedger OMP 不直接读取 Antigravity 的登录凭据。
- 每次刷新只采用一个来源；两个来源都不可用时显示原因，不再展示上一次的配额。
  此提供者仍只显示配额，不引入历史、计费或任何其他应用的数据。
- A fresh local statusline snapshot supplies current quotas first. If it has no usable
  bucket, the Windows fallback uses the official unmanaged Google `agy.exe` stable
  version 1.1.11 or later.
- The fallback runs only `/usage` in a disposable workspace and profile. It does not
  start a model turn or change user settings. TokenLedger OMP does not read Antigravity
  sign-in credentials directly.
- Each refresh uses one source. If both sources fail, the app reports why and does not
  show the previous quotas. Antigravity remains quota-only, with no history, costs,
  or data shared with another app.

安装路径、快照格式和可选配置示例见 [Antigravity 配额](providers/antigravity.md)。
See [Antigravity quotas](providers/antigravity.md) for paths, snapshot details, and an optional setup example.

## 0.5.18 OMP 会话发现 / OMP session discovery

- Codex 刷新时，先用 OMP 主目录（`OMP_HOME`）现有的活跃 OAuth 账号与 Codex 账号匹配。
  仅在匹配成功后，才统一计量默认目录、OMP 原生会话指针显式注册的实际本地 `.jsonl` 主日志
  （可位于自定义目录），以及属于该会话谱系的伴生子代理日志。伴生目录位于主日志旁，
  目录名为主日志去掉扩展名后的文件名；未注册的自定义目录不作为扫描根。
- 各来源取文件路径并集，再按既有请求身份去重入账。主目录级的账号匹配不能证明
  缺少历史归属凭据的单条请求属于当前账号。
- On Codex refresh, usage is metered only after the active OAuth account for the OMP home
  (`OMP_HOME`) matches the Codex account. The same metering applies to the default log
  directory, existing local `.jsonl` main logs explicitly registered by native OMP session
  pointers (including logs in custom directories), and companion subagent logs in that
  session lineage. The companion directory is beside the main log and named after its
  filename without the extension. Unregistered custom directories are not scanned as roots.
- File paths are combined into one set, and requests are counted once using existing
  request identities. A home-level account match is not proof of ownership for an
  individual historical request that lacks attribution evidence.

本节说明发现与归属规则，不作为安装、原生界面或真实账号刷新验收的证据。
These notes describe discovery and attribution, not installation, native UI, or real-account refresh validation.

## 0.5.17 OMP 生图统计修复 / OMP image usage fix

- 排除 OMP `openai-codex` 的明确 `image-gen` 用途及专用 `gpt-image-2-codex` 模型；生图不计入文本 Tokens、请求、费用和未知模型标记。已有留存记录不删除，API USD 与购买 credits 都按相同范围重算。
- 正常刷新 Codex 后生效。旧周周期仅扣除原始基线中能明确归属到 OMP 专用生图模型的部分；不猜测缺失文本用量，也不改变周期边界或公开版的数据隔离。
- OMP `openai-codex` image-generation calls, identified by explicit `image-gen` purpose or the exact dedicated `gpt-image-2-codex` model, no longer contribute to text tokens, requests, costs, or unknown-model markers in API USD or purchased credits. Existing ledger facts are not deleted.
- Refresh Codex after updating. Older weekly baselines remove only attributable OMP image model tokens; missing text remains incomplete, and reset boundaries and the public app's separate storage are unchanged.

GNU x64 `cargo test --locked --lib` 的定向检查通过：OMP 57 项、Codex 本地用量 78 项、
SQLite 周期留存 1 项。回归使用合成 JSONL 和临时数据库，覆盖新请求、已有缓存和账本、
旧周期归属、缺失文本与重开数据库；验证两种计价模式。`corepack pnpm verify:versions` 通过。
The same 136 focused tests passed on GNU x64, using synthetic logs and temporary databases.

`corepack pnpm build:installer -- --locked` 完成 Windows x64 NSIS 构建。安装包和应用的
产品名及版本资源均为 **TokenLedger OMP 0.5.17**，应用为 AMD64。安装包未签名，未在本机安装：
The unsigned Windows x64 NSIS installer was built locally and was not installed:

- `TokenLedger-OMP_0.5.17_x64-setup.exe` — 10,456,931 bytes.
- SHA-256: `9d2eb23c07ecaa46e0dae6d0045d4c24681361ad3114ef6789db59c45bd01a0f`.

## 0.5.16 OMP GPT-6.2 辅助请求档位恢复

- 仅精确 `gpt-6.2-astra`／`gpt-6.2-sol` 的辅助 `model_usage` 在没有显式档位时
  使用 OMP 18.22.2 的历史费用证据。两款模型均支持从费用恢复 Standard 或 Fast
  （2×），仅 Sol 可恢复 Ultrafast（6×）。这套费用无长上下文或时间附加，普通写缓存
  免费，只用于判定档位；API USD／购买 Codex credits 仍各按自己的价表计价。
- 原始 token 和费用桶须完整、费用总额须为正且唯一匹配；`premiumRequests` 若有也须
  一致。显式非法或冲突档位、Flex、fork 清零费用和不明确证据都不猜价；辅助请求不继承
  assistant 分支档位。
- 解析缓存 10→11：普通刷新重解析有源 JSONL，沿用原请求键、账号归属与薄账本 schema，
  不重复累计 tokens。已恢复的档位在删除源文件后仍留存；升级前已删源的旧 unknown 不回填。
  新回归用合成日志与临时 SQLite，不提交真实日志、账号或账本。
- 四处应用版本更新为 0.5.16。公开版应用标识、独立数据目录、设置及凭据隔离不变。

## 0.5.15 GPT-6.2 Astra and Sol

API Standard input, cache read and output cost $8 / $0.40 / $40 per million tokens
for Astra and $2 / $0.10 / $10 for Sol. API cache writes cost 1.25× input for 30 minutes
and 2.5× for 12 hours. Above 272,000 prompt tokens, the full request uses double the
input and cache rates and 1.5× output. Purchased credits use 200 / 10 / 1,000 for Astra
and 50 / 2.5 / 250 for Sol per million tokens, with cache writes charged as input.

GPT-6.2 Astra and Sol now have separate API and purchased-credit estimates. Fast uses 2× Standard. Ultrafast uses the request timestamp for the 3× launch price and the 6× price from March 1, 2027 Pacific time.
Provider, dated, reasoning and speed aliases share the published rates.
[GPT-6.2 Astra](https://developers.openai.com/api/docs/models/gpt-6.2-astra),
[GPT-6.2 Sol](https://developers.openai.com/api/docs/models/gpt-6.2-sol),
[Codex purchased credits](https://learn.chatgpt.com/docs/pricing#token-rates).

The [v0.5.15 release](https://github.com/vavilonska/tokenledger-omp/releases/tag/v0.5.15)
includes `TokenLedger-OMP_0.5.15_x64-setup.exe` and its `.sha256` file. GitHub lists the
installer at 10,445,707 bytes with SHA-256
`3cc23b4d636dd315ee980f9fb1beb66e2247284ccfe2c4f66f0a158f55016037`.

## 0.5.14 OMP Luna 辅助请求速度证据修复

四处应用版本更新为 0.5.14。产品名、应用标识、独立数据库、设置、账号／事件身份
与留存账本 schema 不变。

- 仅精确模型 `gpt-6-luna` 使用 OMP 18.18.6 已核实的 producer 标准费用：
  每百万 tokens 输入 $0.1、输出 $0.5、缓存读取 $0.01、普通写缓存 $0。
  catalog 列有 priority 不足以证明倍率，不推断未核实的 priority／Flex／Ultrafast，
  不扩展模型别名。
- 包括 title 在内的辅助 `model_usage` 仅在两种显式 tier 字段均缺失时使用历史费用
  证据；沿用非零 token 桶费用完整、所有已给费用桶及正总额一致的检查。
  显式非法／冲突档位、错桶／总额与 fork 零费用仍保留 unknown，不借 assistant 分支档位。
- 解析缓存版本 9→10，普通刷新重解析仍存在的源 JSONL，用同一留存事件键及账号归属
  更新证据。修正事实重开数据库、删除源后仍保留；已删源的旧 unknown 不猜测回填，
  既有无证 partial 保留。

### 本次源码验收

- GNU x64 `cargo test --manifest-path src-tauri/Cargo.toml --target
x86_64-pc-windows-gnu --locked --lib providers::omp_usage -- --test-threads=2`
  退出 0，52 项通过，包括新增三项 Luna 回归。
- `corepack pnpm verify:versions` 退出 0；另核对 Cargo.lock 的应用条目，
  四处版本均为 0.5.14。
- 仅对四个受影响 Rust 文件执行 `rustfmt --edition 2021 --check --config
skip_children=true`，最终退出 0；初次仅新测试换行不符合格式，已定向修正。
- 永久隔离 SQLite 回归
  `luna_schema_nine_reparse_preserves_identity_and_prices_titles_after_source_deletion`
  沿生产解析／扫描／留存路径覆盖 schema-9 有源重解析、请求键及账号隔离、
  API／credits 费用、重复源行去重、实际删除合成源并重开，以及显式非法 tier
  和无源旧 unknown 不补价。没有使用或提交真实用户日志、账号或账本。
- GNU x64 `cargo clippy --locked --lib --tests -- -D warnings` 退出 0。

### Windows x64 NSIS 安装包

`corepack pnpm build:installer` 退出 0（655.223 秒），使用正式 GNU x64／NSIS
入口、`CARGO_BUILD_JOBS=2`，包括前端生产构建。交付文件保留既有规范命名：
`release/TokenLedger-OMP_0.5.14_x64-setup.exe` 及相邻 `.sha256`，旧包不变。
安装包为 10,438,635 bytes，SHA-256：
`7dbd6d86f7e9ef30674c7b4dd5559df5dc017853664c7f8dd3d299f3f283822f`。

安装程序、构建应用及实际提取 payload 的资源均为 **TokenLedger OMP 0.5.14**；
应用 PE machine 为 AMD64 `0x8664`。
构建 exe SHA-256 为
`36fc90ef87f3e5611d4c1eb9b7fdcf2ee49dfda07ae205fd2f68d8e99ff23956`。
仅将字节位置 27,173,176 的单个 `__TAURI_BUNDLE_TYPE_VAR_UNK` 替换为
`__TAURI_BUNDLE_TYPE_VAR_NSS` 后，与 NSIS 实际 payload 完全一致，SHA-256 为
`299c456e65a190c1142aaeaa20cfc5c910dd300d54810b7ef62493f8421ca801`。

公开版没有在本机安装或启动；未签名（`NotSigned`），updater 仍未配置。
本次没有因解析修复重跑无关前端全套测试；正式安装包命令执行了必要生产构建。
去敏命令及包身份收据仅在本地留存，不把调试工件、数据库、日志或安装包加入源码历史。

### 源码与公开发行

实现提交 `6418ad01fbb96e85ea39ce94f919f434161268cb` 已正常推送既有
`origin/main`，新 tag `v0.5.14` 精确指向该提交，不移动旧 tag。
已发布 [v0.5.14 Release](https://github.com/vavilonska/tokenledger-omp/releases/tag/v0.5.14)，
仅上传上述安装包与 `.sha256`；没有把二进制加入源码提交。
发布后不携带认证独立下载两个公开资产，安装包大小、SHA-256 与校验文件内容全部一致。
后续只补实际交付证据的文档提交，不改变已发布 tag 或构建载荷。

GitHub 在推送时报告默认分支有 13 项依赖告警（1 critical、5 high、
3 moderate、4 low）；见
[Dependabot](https://github.com/vavilonska/tokenledger-omp/security/dependabot)。
本次仅改 Cargo.lock 的应用版本，不扩项升级依赖，也未审计这些既有告警的可利用性；
不声称修复了它们。公开版仍未在本机安装／验收原生 UI。

## 0.5.13 OMP Terra 辅助请求速度证据修复

四处应用版本更新为 0.5.13。产品名、应用标识、独立数据库、账号／事件身份、
留存账本 schema 均不变；不修改 OMP、配置、凭据或用户账本。

- 冻结本机 OMP 18.13.2 `models.db` catalog 与内嵌费用计算已核实的 producer 规则，
  仅精确模型 `gpt-6.1-terra`：每百万 tokens 输入 $1、输出 $5、缓存读取 $0.05、
  普通写缓存 $0，无长上下文／时间附加价；priority 逐桶乘 2.5，而非 API Fast 的 2。
  Flex 0.5 与 producer 拒绝的 Ultrafast 不推断为 Standard／Fast，也不扩展模型别名。
- 仅对缺少两种显式 tier 字段的辅助 `model_usage` 请求推断。费用总额须有效且为正，
  非零 token 桶必须有费用，所有已给费用桶及总额须与唯一支持档位一致。
  持久化证据名为 `omp18132_terra_cost`。显式非法／冲突档位仍阻止回退，不借分支档位；
  fork 继承费用清零不代表 Standard。Sol／Astra 的旧 producer 规则与原始／fork 优先级不变。
- 解析缓存版本 8→9：普通刷新会重解析仍在的源 JSONL，用同一事件键修正留存事实，
  现有日／会话／周统计及周期重算路径据此更新。修正后的事实删除源并重开 SQLite 后
  仍保留档位与定价。已删源的旧 unknown 无法证明当时不存在显式非法元数据，
  因此保留 partial，不新增猜测回填／迁移机制。
- 回归覆盖高缓存读取占比的 Standard 请求、Fast 2.5、API／Flex／Ultrafast 错误倍率、
  逐桶／总额冲突、显式非法／冲突、fork 零费用、schema-8 重解析及删源重启留存，
  并检查 API 与独立购买 credits 两种展示基准。

2026-10-28 公开版实际验收已完成：

- GNU x64 locked library tests 过滤 `providers::omp_usage`：49 项通过。
- `corepack pnpm verify:versions` 通过，四处版本一致为 0.5.13。
- 限定四个变更 Rust 文件的 rustfmt check 与 GNU x64 locked lib/tests Clippy 均通过。
- 独立 CLI 调用生产 `scan_local_usage`，使用隔离的 schema-8 解析缓存和 schema-1
  unknown 留存事实，重解析两条 Terra Standard／Fast 请求。API 与独立购买 credits
  两种展示基准的 today／30d／session／weekly 均 complete，留存证据为
  `omp18132_terra_cost`。Fast 展示倍率为 2，而非用于证明 producer 档位的 2.5。
- 删除隔离源后，以第二个 CLI 进程重开 SQLite，统计及留存证据保持稳定；
  金额比较容差为 `1e-12`。这证明正常扫描可修正仍有源的旧 unknown，
  不代表已删源的旧 unknown 可以安全回填。

验收证据在本地留存。临时扫描入口和隔离数据库已清理；
未生成公开版安装包、未安装。永久最小隔离扫描回归入口：
`terra_schema_eight_reparse_corrects_retained_facts_and_deleted_source_periods`。

## 0.5.12 GPT-6.1 Terra 与计价核对

四处应用版本更新为 0.5.12，包括 Cargo.lock 的应用条目。保留 TokenLedger OMP 产品名、
应用标识、独立数据库与凭据目录。

- Terra canonical `gpt-6.1-terra` 覆盖 `openai/`／`openai-codex/`、日期、官方
  none／low／medium／high／xhigh／max 推理后缀和 Fast 的两种后缀顺序。
- API 每百万 tokens：输入 $1、读取缓存 $0.05、30m 写缓存 $1.25、12h 写缓存 $2.50、
  输出 $5。严格超过 272,000 prompt tokens 才对全请求输入／缓存乘 2、输出乘 1.5；
  Fast 为 Standard 的 2 倍。显式 Fast 补充价防止旧动态目录抢占新价。
- 购买 Codex credits 独立价卡：输入 25、读取缓存 1.25、输出 125 credits／百万 tokens，
  仍按 25 credits = $1 展示美元等值；所有写缓存按普通输入计价，没有 API 长上下文溢价。
  Fast 为 2 倍，不使用套餐内 2.5 倍消耗。Terra 无已公布 Ultrafast 价，保留 tokens、
  费用未知；0.5.12 当时未扩展 OMP producer 证据，0.5.13 仅按上节独立已核规则补足，
  不因新 API 价格猜档位。
- 补充表日期为 `2026-10-28T00:00:00Z`，替换旧版及同日旧缓存；不无差别刷新整个模型目录。
- 永久回归覆盖 Terra 别名、272K／272001 全 prompt 边界、12h 写缓存、Fast 只乘一次、
  独立 credits、未知 Ultrafast、旧动态目录刷新／重载和 Codex 生产解析至用量 DTO，
  并保护缺失 OMP 历史速度仍未知。

核价范围包括现有 OpenAI 6／5.6 系列、5.4／5.5／Pro 长上下文及 Fast、旧常用
5／5.1／5.2／5.4 mini／nano，当前 Codex 6／5.6／Daybreak／Rosalind 积分价卡，
Claude Opus／Sonnet／Haiku 与缓存价，以及 Cursor Composer 2.5、Grok 4.5／4.6、
Kimi K2.7／K3 与 Sonnet 4 1M。可与现行官方页面直接对应的补充价未发现额外错价。
Sonnet 5.5 的旧目录缓存读取 $0.20 已由补充价 $0.10 覆盖；
Opus 5.5 Fast 的次目录旧价 $9.60／$48 不会覆盖实际优先派生的 $8／$40。
Sonnet 4.5 历史 API 长价不机械删除：Cursor 扫描本来就不应用 API 长上下文价。

当前官方页未再列出的 Cursor auto／Composer 1／1.5／2／Bugbot 历史值及
GPT-5.4／5.5／5.4 mini 旧积分卡保留原值，不能声称已经确认仍是当前价。
Batch／Flex／区域处理、未携带的价格修饰元数据和套餐内额度不混入本次标准估算。

2026-10-28 官方核对来源：

- [Terra API 模型页](https://developers.openai.com/api/docs/models/gpt-6.1-terra)
- [OpenAI API 价格](https://developers.openai.com/api/docs/pricing)
- [Codex 独立购买积分](https://learn.chatgpt.com/docs/pricing#token-rates)
- [Claude 价格](https://platform.claude.com/docs/en/about-claude/pricing)
- [Cursor 模型价格](https://cursor.com/docs/models-and-pricing)

### 公开版实际源码与生产扫描验收

2026-10-28 在公开仓执行 GNU x64 定向检查，最终有效用例共 169 项：

- `cargo test --manifest-path src-tauri/Cargo.toml --target x86_64-pc-windows-gnu --lib --locked pricing::`：
  47 项先通过；修正资源引用检查后，单独重跑该项退出 0，共 48 项有效证据。
- 同命令过滤 `providers::codex::local_usage`：73 项先通过；修正新增用例的扫描顺序假设后，
  单独重跑该项退出 0，共 74 项有效证据。
- 同命令过滤 `providers::omp_usage`：47 项通过，退出 0。
- `cargo clippy --manifest-path src-tauri/Cargo.toml --target x86_64-pc-windows-gnu --locked --lib --tests -- -D warnings`
  退出 0；仅对本次 6 个 Rust 文件执行 `rustfmt --edition 2021 --check --config skip_children=true`，退出 0。
- `corepack pnpm verify:versions`：退出 0，四处版本一致为 0.5.12。

首轮资源检查仍假设每个别名都可报价，与 Terra Ultrafast 已知但无公布价格的合同冲突。
删除目录长度／非空等实现细节断言，保留正则解码完整性及 canonical 的基础模型合法引用；
不增加 Terra 特例或虚假价。新增 Codex 回归还误把持久账本的 `event_key` 顺序当时间升序，
改为按事件输入身份核速度，保留金额、tokens 和重启留存断言。首轮定向格式发现一处新增长行，
仅修该行。版本检查的初始 cmd 包装语法失败，改用 Node 运行 Corepack 官方 JS 入口；
均复用未变成功证据，不重复整套检查。

临时 Cargo example 直接编译生产 crate 并调用
`providers::codex::local_usage::scan_local_usage`，沿 `PricingStore` 正式资源加载、
Codex／OMP 正式源发现及 OMP 同账号校验，使用完全隔离的合成日志、账号元数据和 SQLite；
没有扫描真实用户历史。4 个场景各执行冷扫与删除源文件后的独立新进程重启，共 8 次真实运行
全部退出 0；每组完整 API／credits history DTO 完全相等，不只比较公式或单个金额：

| 输入场景                                                           | tokens |   API USD | credits 美元等值 | 完整性／未知语义                                                             |
| ------------------------------------------------------------------ | -----: | --------: | ---------------: | ---------------------------------------------------------------------------- |
| Codex Terra Fast 272001 prompt 与 Standard 272000 prompt，无写缓存 | 564001 | 1.3130002 |        0.8178001 | complete                                                                     |
| 同两条各增加 60000 个 30m 与 60000 个 12h 写缓存，prompt 总数不变  | 564001 | 1.8380002 |        0.8178001 | complete；与上行差 $0.525 是 API 写缓存溢价                                  |
| 首行再加一条 Terra Ultrafast 110 tokens                            | 564111 | 1.3130002 |        0.8178001 | partial；保留已知金额，Terra 不列为未知模型                                  |
| OMP 显式 priority、缺速度、真正未知模型各 110 tokens               |    330 |    0.0003 |           0.0003 | partial；只计显式 Fast，缺速度不猜，unknownModels 仅含 `missing-terra-model` |

OMP 模型明细保留 `Oh My Pi` 来源。
临时 example 初始直接启动缺动态库，补其 GNU debug 根目录的 `WebView2Loader.dll`
及 Rust sysroot 运行库搜索路径后闭环；没有改生产源码或全局环境。临时 example 源码已移除。
去敏命令退出、完整 DTO 和日志仅在本地留存。
这些证据不外推原生 UI、真实账号刷新或安装验收；本片未提交／推送、安装或创建 GitHub Release。
既有 v0.5.8 下载记录在产生新的实际公开发布前保持不变。

### 本地公开 0.5.12 安装包

`corepack pnpm build:installer` 退出 0，使用正式脚本指定的
`x86_64-pc-windows-gnu`／NSIS，`CARGO_BUILD_JOBS=4`；子进程隐藏执行并保留真实退出与日志。
内含的前端生产构建完成 217 模块；Rust release 构建和 x64 NSIS bundle 均成功。

- 本地交付：`release/TokenLedger-OMP_0.5.12_x64-setup.exe`，10,442,990 bytes，
  及同名 `.sha256`；源安装包与交付副本摘要一致。
- SHA-256：`9a71b1ac359d0963788b2d08d3b4b7070f7c5d17b7fe8c4e29a3c739c1ca4bdf`。
- 安装包和构建应用的 Windows 资源均为产品 `TokenLedger OMP`、ProductVersion／FileVersion
  `0.5.12`；应用 PE machine 为 `0x8664`（x64）。NSIS 引导 stub 为 `0x014c`，
  不将它误称为应用架构。
- 只构建和静态核身份，没有执行公开安装程序／应用、安装、提交／推送或创建 GitHub Release。
  临时执行器、合成 SQLite／账号元数据及 example 编译工件已清理；精简收据仅在本地留存，
  旧版本安装包保持不变。

## 0.5.11 OMP fork 计费证据修复（源码验收）

四处应用版本更新为 0.5.11。OMP fork 继承的旧请求保留 ID 和 tokens，但可能清零费用；
入账现在按整条记录选择原件、来源未知旧事实、已证明继承副本的优先级，不能借另一快照
的价格配当前 tokens。parser schema 8 重解析现存源并恢复污染事实，不改变请求键、
首次观察账号或 Fast／Ultrafast 定价。原件显式非法／冲突仍未知；无原件证据不猜 Standard，
不增加针对单一用途的兜底，不手改正式账本。公开版应用身份与数据隔离边界不变。

实际 GNU x64 检查均退出 0：

- `cargo test --target x86_64-pc-windows-gnu --lib providers::omp_usage`：46 项。
- 同命令过滤 `providers::log_usage`：6 项；`storage::tests`：15 项。
- `cargo clippy --target x86_64-pc-windows-gnu --lib --tests -- -D warnings`。
- 受影响文件 `rustfmt --edition 2021 --check --config skip_children=true`。
- `corepack pnpm verify:versions`。

临时验收直接调用生产 `scan_local_usage`，在隔离账本副本上使用安装定价和生产源发现／
同账号校验，固定扫描时间。冷／热扫描的完整 usage DTO 一致；原件费用恢复，旧
event/cycle 键、token 总量及首次观察账号保持不变。新增入账请求均晚于扫描基准时间。
临时入口已移除。

当前及历史周周期的计价和完整额度得到修正，受影响的每日计价也恢复完整。
最近 30 天仍为 partial：部分旧原始请求缺少可识别档位；即使有正费用，
没有对应模型的历史推速规则也不能猜档位。这些请求不属于本次 fork 清零修复覆盖范围。
公开版与另一版本的用量范围不同，未接入的来源不纳入公开统计。

验收证据仅在本地留存，不提交私人账本。首次临时 runner 的 SQLite count 使用
`u64` 编译失败，改 `i64` 后通过；另有无关历史格式问题，未扩大修改，只检查本次 Rust 文件。
本次不提交／推送、不建 tag／Release、不打包或安装公开产品；已发布 0.5.8 下载不变。

## 0.5.10 滚动周期图与用量明细（源码验收）

四处应用版本一致为 0.5.10；保留 TokenLedger OMP 独立产品、数据与凭据边界。
本次仍为源码交付，不新建 tag／Release、公开安装包或本机安装；
已有 v0.5.8 下载与历史资产不变。此处不提前声明源码已推送。

- 双图始终只取最近 6 个真实周期，升序、最新在右；不足 6 个不补点。取消分页，
  但下方完整历史不裁剪。新周期推进时选最新自动跟随，旧选择刷新保留，滑出后回最新。
- 左右键及 Home／End 只在可见窗口内移动焦点，双图选择联动。保留当前字样、主题选择
  与可见焦点，移除当前柱白虚线；精确读数及周期模型明细仅保留弱顶分隔。
- Cache rate 汇总／模型使用 11px／14px 次色，compact 为 10px；已有来源行仍在自己的
  grid 内跨列、10px。最多一位小数并去 `.0`，统一 title 口径、不常驻计算说明。
  UsageMetric 复用 `104+n*70` 估高和现有视口上限滚动；未知／零分母／partial 不改语义。

### 实际检查与首次失败

在公开仓以 PowerShell 7 执行：

```powershell
corepack pnpm exec vitest run src/lib/CycleUsageChart.test.ts src/lib/CycleUsageDetail.test.ts src/lib/CycleUsageDetail.models.test.ts src/lib/UsageMetric.test.ts src/lib/localization.test.ts
corepack pnpm check
corepack pnpm exec vitest run src/lib/UsageMetric.test.ts src/lib/localization.test.ts src/lib/pricingCoverage.test.ts
corepack pnpm exec eslint src/lib/CycleUsageChart.svelte src/lib/CycleUsageChart.test.ts src/lib/CycleUsageDetail.svelte src/lib/ModelUsageDetail.svelte src/lib/UsageMetric.svelte src/lib/UsageMetric.test.ts src/lib/localization.ts src/lib/localization.test.ts
corepack pnpm exec prettier --check src/lib/CycleUsageChart.svelte src/lib/CycleUsageChart.test.ts src/lib/CycleUsageDetail.svelte src/lib/ModelUsageDetail.svelte src/lib/UsageMetric.svelte src/lib/UsageMetric.test.ts src/lib/localization.ts src/lib/localization.test.ts
corepack pnpm build
corepack pnpm verify:versions
```

最终均退出 0：初次 59 项测试通过，收敛新增措辞断言后的受影响消费者 42 项通过，
复用未改变的成功路径后为 6 文件 79 个不同的最终用例；Svelte 为 0 错误／警告，
定向 ESLint／Prettier、前端生产构建（231 模块）及版本一致性通过。
初次 Prettier 在 `CycleUsageChart.test.ts` 失败，格式修正后通过；删除新增的整句
title／说明镜像测试，保留真实缓存计算、精度与交互边界回归。最初 pnpm 供应链检查
有 npm registry 超时警告，最终成功；没有改依赖来绕过检查。未跑无关 Rust 全套。

### 真实组件烟测与证据范围

独立无头 Chrome 挂载生产 CycleUsageDetail／UsageMetric 与生产样式，使用隔离合成
DTO，不访问 Tauri、真实账号或数据库。两版分别验证 31→32 周期仍为 6 点、7／13
末窗、最新在右、刷新选择及真实键盘边界；32 条完整历史可滚到 9 月 1 日。
真实鼠标悬浮今天／昨天／最近 30 天：加权汇总 `1%`，模型及 variant `33.3%`，
已知零缓存 `0%`；明暗／compact、中文 title、缺失／零分母及 partial 均保留正确语义。
公开来源行显示 Oh My Pi；两版保留各自来源，等价行为不外推身份。
320×420 CSS 视口下长模型浮层边界为 x32／y8／right312／bottom412，
无横向溢出，真实滚轮使 scrollTop 达到 500。沿用的浮层背景 alpha=0.97，
可轻微透出底层文字，本次未扩大修改。

去敏命令收据、行为记录及 PNG 截图仅在本地留存。
早期浏览器 helper 主世界／截图调用失败只作为验收工具问题保留说明，不当作产品失败；
以最终明确 PNG 为视觉证据。最后消费者结束后，临时挂载页／runner、Vite 与自有浏览器
已清理。不提交本地证据；这些结果不代表原生宿主、真实日志刷新、安装、推送或发布验收。

## 0.5.9 计价与持久账本修复（源码交付）

四处应用版本更新为 0.5.9；保留独立产品、应用标识、数据库与凭据边界。
本次推送公开 main 源码，不新建 tag／Release 或公开安装包，也不在本机安装公开版；
现有 v0.5.8 及其发布资产保持不变。

- 最近 30 天为包含今天的 30 个本地自然日；会话及历史周周期按独立区间完整汇总。
- 分享卡与普通界面共用周期选择和 credits 标签，缺周期不借月金额；
  完整额度沿用既有 quota 显示，partial 不外推总额度。
- Claude 在持久化前保留完整快照。速度证据保留原始完整度，较小快照的精确费用
  不用于较大的 token 总量；同等级矛盾保留 partial，缓存证据与自己的 token 桶绑定。
- message-ID、仅 requestId、全匿名的 advisor 均使用独立稳定身份。
  已有源证据支持的旧键在同事务中迁移，包括仅存在于可恢复解析缓存中的旧事实，
  不重复入账、不改变首次账号归属。删源且缺角色证据时保留已有事实，不补造父调用。
  其他 provider 的普通覆盖与重新计价不受 Claude 专用合并策略影响。
- 明确的 OpenAI 30m／12h 写缓存与普通输入、缓存读取互斥计数；
  12h 按输入价 2.5 倍，Claude 1h 仍为 2 倍。购买 Codex credits 的写桶按普通输入价，
  不叠加 API 写入附加价或长上下文价。
- Codex 显式未知／冲突速度保留 tokens 并标记未计价。解析缓存版本为 Codex 9、
  OMP 7、Claude 6，有源日志重解析；持久事实 schema 保持 1。
- 2026-10-22 补充表补齐 GPT-5.4／5.5 及 Pro 标准长上下文价，
  Sonnet 5.5 缓存读取为 $0.10/MTok，Cursor Grok 4.5 Fast 输出为 $18/MTok。
  GPT-5.4／5.5 API Fast 超过 272K 无官方报价，旧目录 Fast 别名也不能绕过未计价边界；
  购买 credits 仍按独立价卡估算。

官方依据：[OpenAI API](https://developers.openai.com/api/docs/pricing)、
[缓存 TTL](https://developers.openai.com/api/docs/guides/prompt-caching)、
[Codex credits](https://learn.chatgpt.com/docs/pricing)、
[Claude](https://platform.claude.com/docs/en/about-claude/pricing)、
[Cursor](https://cursor.com/docs/models-and-pricing)。
Grok CLI 的 completion／reasoning 日志映射缺少已安装生产者及对应版本合同，
未用 API 文档或相互矛盾的第三方说明猜测性改动。

前端使用实际 MetricRenderer 与分享 Canvas 的独立无头浏览器验收，共 14 个 API／credits
场景，覆盖完整、null、缺失、未知、partial，以及有完整额度和 partial 携带 limit 的周期。
定向 share／cost 回归、Svelte 检查、相关 ESLint／Prettier 与最终 Vite 构建通过。
两版的共同显示证据共享适用，两库回归与构建分别执行；不将这些证据外推为公开原生安装验收。
去敏证据在本地留存，临时页面与进程已清理。

后端使用 Windows GNU target、四个 Cargo jobs，最终 locked all-target Clippy
（warnings denied）通过；公开版完整 Rust 套件 689 项通过、0 失败。独立只读审查的
账本迁移与合并发现已闭合，运行证据另由回归及生产入口烟测取得。

两版分别运行非测试 CLI，直接调用实际生产模块，使用隔离合成日志与 SQLite：
Codex 和 OMP 的 12,000-token 混合 TTL 输入分别得到 API $0.0299、credits 等值 $0.0164；
本地 30 天起点前一秒排除，未知速度保留 tokens 且金额 null／partial；
Claude 200／110-token 副本保留 200／$0.0002，
request-only 和匿名 advisor 旧身份迁移保留 162／$1.000012、两个事实及旧 Fast 证据。
重扫、删源重启结果不变，两条 CLI 命令均退出 0。
临时 example／runner 已删除，去敏 DTO 与命令收据仅在本地留存，不提交或公开上传。
此证据覆盖生产解析／账本模块，不代表公开版原生宿主、真实账号网络或安装验收。

两版版本检查及四项前后端契约检查通过；未为验收修改依赖、全局环境、登录或真实账号数据库。

## 0.5.8 稀疏 orchestration 缓存桶补丁（已发布）

仅修正 OMP cache rate 对稀疏 `orchestration` object 的处理。缓存完整性直接复用既有
`OrchestrationUsage` 的 object／桶类型校验及合并结果，不再要求其 input／cacheRead 同时显式存在。
合法缺省桶为 0；非 object、显式非 u64 桶及顶层 input／cacheRead／cacheWrite 缺失仍未知。
输出仍不进入 prompt 分母，cacheWrite 的 1 小时桶及 orchestration 不重复计数。
OMP source parser 实际参数从 5 升至 6，durable schema 仍为 1，已有源日志会重新解析。
不改变主题、其他提供商、自动刷新策略、0.5.7 的四项修复或依赖；四处应用版本同步为 0.5.8。

旧 snapshot 缺新字段时仍可暂显未知，应由既有刷新产生新 DTO；这与本次 parser 合同缺陷分开。
未扩大到 timeout、性能、主题或刷新策略修改，也未将其他版本的宿主截图视作本补丁的 parser 复现。

在隔离配置与合成账本中，0.5.8 版本／四项契约、Rust fmt、Clippy
`--locked --all-targets -D warnings` 和受影响 OMP 模块 37 项测试均通过。
新增十场景实际运行生产 scanner → SQLite：先存 schema 5 的缺缓存证据旧解析结果，
升级重扫补出合法稀疏桶，保持 durable 1 的去重；删源、重开后 DTO 完全一致。
覆盖仅 input/output、仅 output、空 object、仅 cacheRead，以及非法 input/read、
非 object 和顶层三桶缺失。实际序列化 DTO 再由生产 UsageMetric／ModelUsageDetail
在 320px Chrome 消费，十场景均通过：`40/163=24.5%`、`40/160=25%`、`45/165=27.3%`，
非法或顶层缺桶保持 Unknown，模型与来源行一致。未重跑无关全套 UI。

DTO 导出用的临时测试 stdout／集合已移除，永久回归保留全部有效断言；
清理后最终 Rust fmt、all-target Clippy 与该新回归再次通过。
临时页面、runner、便携工具、隔离 profile／提取 payload 均已退出并清理，仅留去敏证据。

检查日志、生产 DTO、界面验收记录及截图仅在本地留存，不提交或公开上传。
本段证明生产模块／组件路径，不代表公开原生宿主、真实账号网络／OAuth 或安装验收。
既有 0.5.7 tag／发布资产及本地包保留，不覆盖、不移动；0.5.8 已发布，公开版未在本机安装。

### 0.5.8 安装包（已发布，未本机安装）

获授权以 `CARGO_BUILD_JOBS=4` 执行 `corepack pnpm build:installer`，退出 0；
Vite 217 模块、Rust GNU x64 优化构建及 NSIS 成功，未重跑不受影响的全套测试。
交付 `release/TokenLedger-OMP_0.5.8_x64-setup.exe` 及 `.sha256`：

- 大小 **10,446,920 bytes**。
- SHA-256：`7cf53c744660d8d679271badc61f75981ca16b73e5cdbd706eff22b52f35525d`。
- 安装程序、原应用与静态提取 payload 的产品名均为 **TokenLedger OMP**，
  产品／文件版本均为 **0.5.8**，AuthentiCode 均为 **NotSigned**。
- 应用 payload PE machine 为 `0x8664`（x64）；NSIS stub 为 `0x014c`，两者明确区分。
- 只将原应用位置 27,104,952 的单个 `__TAURI_BUNDLE_TYPE_VAR_UNK` 替换为
  `__TAURI_BUNDLE_TYPE_VAR_NSS` 后，与静态提取 payload 逐字节完全一致；
  预期及提取 payload SHA-256 均为
  `2b7c2a02ebf7fb05615f6076eb0775aab1059672b266554842a6eb19ccdf27fb`。

静态构建与身份核验阶段没有执行安装程序或应用；公开版仍未在本机安装。
构建与包身份收据在本地留存；旧 0.5.7 安装包及远程资产未改动。

2026-10-21，源码提交 `72a21f1604837722f95e064a9baaf77ab1808612` 已推送公开 `main`，
并发布 [v0.5.8 Release](https://github.com/vavilonska/tokenledger-omp/releases/tag/v0.5.8)；
tag 精确指向该提交，Release 包含上述安装包与校验文件。
发布后无认证独立下载两个公开资产，确认安装包大小、SHA-256 及校验文件内容全部一致。
去敏收据在本地留存；0.5.7 的 tag／二进制未变，
旧 Release 说明已指向本补丁。安装包未签名，继续手动下载安装更新。

## 0.5.7 Cache rate 与用量／凭据修复（已发布）

- 今天／昨天／最近 30 天的用量悬浮明细增加周期汇总、逐模型及已有 variant／来源分行的 Cache rate。
  使用 `Σ缓存读取 tokens / Σ全部 prompt tokens`，跨日和 Other 先累加桶再计算，不平均百分比，也不纳入输出 Token。
- Codex 的 input 已含 cached；OMP 分母为 input + cacheRead + cacheWrite，cacheWrite 已含 1 小时桶，
  input／cacheRead 已含 orchestration，不再额外累加。已有公开 provider 沿各自真实 token 桶贯通；
  Cursor／Grok 保持原先缺价事件不纳入 Token 总数的规则，缓存也不额外纳入这些事件。
- 缓存完整性与价格／速度完整性独立。缺桶、旧留存缺证据或零分母显示未知；已知零读取且有输入显示 0%。
  有源日志通过 parser schema 刷新补充证据；源已删除的旧事件不能从默认零恢复真实缓存率。
- DTO 增加可空 `cacheReadTokens`／`promptTokens`；不改变金额、Token、请求或账号隔离。
  中英文沿既有本地化机制，浮层保持窄窗限宽、滚动及悬浮交互。

Cursor／Grok 凭据安全优先：仅 Cursor 本地 SQLite 凭据自动续期，条件写回保护刷新期间的账号切换和退出。
Cursor 系统钥匙串凭据与 Grok CLI JSON 停止主动刷新和写回，由原客户端维护；仍有效的 Token 继续查询，
过期或被拒绝时提示在原客户端重新登录。系统钥匙串来源测试使用构造输入，不代表真实系统钥匙串验收。

Codex 子会话区分会话创建时间与日志写入时间，修复元数据晚写导致可归属子调用漏计的问题。
继承父调用的截止边界使用明确的子会话复制结束／下一任务证据，以及可验证的同秒任务身份；
无法区分的整秒平局不猜测。已有源日志经 parser 刷新重扫，保留去重、周期统计及原账号隔离边界。

旧日志缓存迁移改为事务化恢复：无论旧表仍在、已重命名或已部分复制，重开时补齐未迁移记录，
保留已刷新的目标行；迁移失败回滚，下次打开仍可恢复。旧缓存的时间指纹置零以触发有源重解析，
源已删除的解析历史继续留存。此修复不猜测首次采集前的账号归属，也不声称可从空缓存恢复未观察历史。

2026-10-21 已将四处应用版本同步至 0.5.7，并保留依赖 PR #23／#24／#25。
在隔离用户目录运行 `pnpm install --frozen-lockfile` 后，版本与四项契约检查、
ESLint／Prettier、Svelte（248 文件，0 错误／警告）、279 项前端测试、前端生产构建、
Rust fmt、Clippy `--locked --all-targets -D warnings` 与 Rust `--locked --all-targets`
644 项测试均通过。该轮没有检查失败，但早于随后报告的四项缺陷修复，
不能据此宣称那些缺陷不存在或后续修改已验收。

四项修复稳定后，Rust fmt 与 Clippy `--locked --all-targets -D warnings` 通过；
受影响模块定向补验共 123 项：Codex local usage 69（含 10 项子会话边界回归）、
Cursor 26、Grok 26、旧缓存迁移 2，全部通过。Cursor 使用真实 loopback HTTP 挂起测试
账号切换／退出等五状态；Grok 共享 JSON 只读覆盖六状态，迁移覆盖七持久阶段及失败回滚。
本轮首次 Clippy 因新增 fixture 漏传 `now` 和内部枚举重复前缀失败；补齐参数、
仅重命名私有枚举变体后补验通过，未改变回放逻辑或放宽断言，不宣称首次全绿。

后续已修复长模型明细的可视高度：从实际 top 扣除底部 8px，避免新增缓存行及 Other
variants 将底部挤出窗口。真实 Chromium 组件烟测覆盖 12 组中英／明暗的三周期加权值、
24 组已知零／缺桶／旧字段缺失／零 prompt，以及 4 组 320×520 的长 Other 滚动；
最末 variant 缓存行可见，鼠标移入／移出保持原行为，未改变 Escape 生命周期。

零费用修复后，58 项受影响前端测试、Svelte（249 文件，0 错误／警告）及修改文件
ESLint 通过。另用真实 TotalSpend 组件和生产 Canvas 分享导出验证 5 组：
`$10/1M + $0/1M = $5/MTok`，免费服务图例保留但不绘制虚构弧，全零不当缺失，
partial 零值仍标 partial。首个浏览器 runner 在已完成 28 组边界检查后因本地化分享
按钮选择器失败；修正 runner 后仅补验分享阶段，不宣称该 runner 首次全绿。

独立生产 `scan_into → parser → SQLite → daily DTO` 烟测随后完成：使用合成匹配账号及本地日志，
覆盖不同 prompt 权重的两个模型、大量 output、cacheWrite／1 小时桶和 orchestration 只计一次，
以及零缓存、缺桶与 44 事件 Other 场景；四组均在删源、关闭数据库并重开后保持 DTO 一致。
真实导出 DTO 再由生产 UsageMetric／ModelUsageDetail 在 Chromium 消费，10 组关键 hover 通过：
三周期加权值为 79.5%／9%／45.5%，缺桶汇总未知而已知 Other 仍为 47.4%，零缓存为 0%。
生产价格／速度为 partial 时，已知缓存数据仍展示。初始临时 scanner root 装配遇到 include 宏
限制及 reader 截断，修正临时装配后执行通过；未修改生产语义或禁用 lint。

上述前端矩阵及 scanner 证明生产模块和组件路径，不代表原生 App 或默认账号发现。
新依赖已实际安装、编译并经前端／Rust 消费者检查；通知响应分类、updater 禁止重试等测试通过，
但原生通知送达／点击、全局快捷键、真实二实例唤醒、WebView2 隐藏／恢复、实际系统钥匙串、
真实签名更新、账号网络／OAuth 及安装均未验收。
临时 example、页面、runner、driver、隔离 profile／账本和浏览器／服务均已退出并清理；
去敏 DTO、截图、成功和失败日志仅在本地留存，不提交或公开上传。
安装包已构建、完成静态身份核验并公开发布；公开版仍未在本机安装。历史 0.5.6 验收记录不作为 0.5.7 证据。

English: Released 0.5.7 adds weighted cache-read/all-prompt rates to the three daily-range popups,
including model/source rows and Other folding. Unknown evidence stays unknown, known zero stays 0%,
and pricing/speed completeness is independent. Existing provider token inclusion and public privacy
boundaries remain unchanged. The isolated pre-fix baseline passed frontend checks/build and 644 Rust tests.
After the documented integration repairs, all-target Clippy and 123 affected Rust tests passed.
Production scanner/SQLite retention and ten real-DTO browser cases passed, alongside component interactions
and zero-cost share Canvas exports. Temporary consumers were cleaned. Native-host, real-account, keychain,
signed-update and installation paths remain unverified. The Windows x64 release is available below.

### 0.5.7 Windows 安装包（已发布，未本机安装）

双方共同门禁通过后，获授权执行 `corepack pnpm build:installer`，`CARGO_BUILD_JOBS=4`。
命令退出 0；Vite 转换 217 模块，Rust GNU x64 优化构建及 NSIS 成功完成，未重跑已通过测试。
交付文件为 `release/TokenLedger-OMP_0.5.7_x64-setup.exe` 及相邻 `.sha256`，保留旧版本安装包。

- 大小：**10,450,026 bytes**。
- SHA-256：`922c1d03dc7e28edb2a1209972c8494d8b744945c8440990602d096a923151a8`。
- 安装程序、原应用及静态提取 payload 的产品名均为 **TokenLedger OMP**，
  产品／文件版本均为 **0.5.7**；应用 payload 的 PE machine 为 `0x8664`（x64）。
  NSIS 启动 stub 为 `0x014c`，不将 stub 架构误作应用 payload 架构。
- 三者 Authenticode 状态均为 `NotSigned`。没有签名更新或安装验收声明。
- 静态提取安装包后逐字节核对 payload：只允许 Tauri 既有单个
  `__TAURI_BUNDLE_TYPE_VAR_UNK` → `__TAURI_BUNDLE_TYPE_VAR_NSS` 替换，位置为 27,105,464。
  替换后的预期 payload 与提取内容完全一致，SHA-256 均为
  `f47784ad4b48be8977faeff7576d5d8a0634d9bef1f54207531d60c57eaa4f5b`；
  未修改安装包或原应用，也未忽略其他字节差异。

构建日志与身份收据在本地留存。临时打包／检查 runner、便携解包工具和提取 payload 已清理，
上述静态核验阶段没有运行安装程序或应用；后续远程发布记录见下节。
仅此静态核验不证明原生宿主、通知、快捷键、WebView2、真实账号或系统凭据行为。

English: The 0.5.7 Windows x64 NSIS installer was built, statically inspected and subsequently published;
it was not installed locally. It is 10,450,026 bytes with the SHA-256 above. Product/file versions are 0.5.7, product name is
TokenLedger OMP, the application payload is x64, and Authenticode is NotSigned. Extracted payload bytes
exactly match the built app after only Tauri's established UNK-to-NSS bundle-marker substitution.
No installer/app execution, local installation or native-host acceptance was performed for the public edition.

### 0.5.7 公开交付

2026-10-21，公开 `main` 已推送提交 `2b60c587cb27132f6eebfa3480dc3ba327f4ca09`。
PR [#23](https://github.com/vavilonska/tokenledger-omp/pull/23)、
[#24](https://github.com/vavilonska/tokenledger-omp/pull/24)、
[#25](https://github.com/vavilonska/tokenledger-omp/pull/25) 的原始提交祖先关系保留，
GitHub API 已确认三项均为 `closed`、`merged: true`。

[v0.5.7 Release](https://github.com/vavilonska/tokenledger-omp/releases/tag/v0.5.7)
及对应 tag 已发布，tag 精确指向上述源码提交。Release 仅包含本版安装包和 `.sha256`；
二进制不加入源码历史，未覆盖旧 tag 或历史资产。
发布后不携带认证独立下载两个公开资产，核对安装包大小 **10,450,026 bytes**、
SHA-256 `922c1d03dc7e28edb2a1209972c8494d8b744945c8440990602d096a923151a8`
及校验文件内容均一致。去敏发布收据在本地留存。
安装包仍未签名，updater 未配置；继续通过 Release 手动下载安装更新。

## 0.5.6 低额度刷新、归零周计价与周期图

`package.json`、`src-tauri/Cargo.toml`、`src-tauri/Cargo.lock` 中应用自身包版本及
`src-tauri/tauri.conf.json` 从 0.5.5 同步升至 0.5.6，不升级依赖，不改变应用／数据身份、
价格体系、明确 memory 用途排除规则、签名或 updater 配置。

- 主 Codex 账号周剩余额度大于 0%、不超过 3% 时，刷新间隔从 300 秒缩短为 15 秒。
  归零后恢复普通频率，新周重新跟踪。
- 首次观察周额度归零后，同周期后续 Token 消费按额外额度处理，其费用不计入订阅周期消费
  和额度外推；总消费账本仍保留 Token、请求和原始计价证据。不新增 UI 标记。
- 现有周期历史浮层加入上下两张共享周期横轴的图：上图为服务器观察到的
  `quotaUsedPercent`，下图为周期完整 Token 用量。支持历史范围导航，保留明细、中文和主题；
  未知值不补零。复用现有桌面 UI，不增加独立 WebUI 服务、服务器或依赖。

2026-10-18 本轮公开版复用已完成的共同语义／UI 验收，未重复运行未受影响的整套检查：

- 版本、29 项 Tauri 命令、28 项模型、提供商注册及单实例契约，Rust fmt／Clippy 通过。
  首次 Rust 全套为 638 通过、1 失败；失败是失效的来源显示标签断言。修正测试后，
  首次归零截断用例定向补验通过，保留模型／来源金额及全部 variant tokens 断言；
  bins 编译补验通过。不宣称首次全套全绿。
- 真实生产 scanner、Codex JSONL 与 SQLite 烟测覆盖 API USD／Codex credits：
  cutoff 同时刻消费仍纳入周费用，晚 1ms 的消费只增加总费用／会话费用，
  周费用／额度不变；周期仍保留完整 tokens 和请求数，删源重开结果一致。
  服务测试另覆盖 0%／3% 边界、15 秒与普通频率、重启恢复、新周及账号隔离。
- Svelte 检查 248 文件、0 错误／警告；首轮定向前端 99 项通过，时钟修复后 App
  定向 60 项通过，8 个受影响文件 ESLint／Prettier 通过。真实 Chromium 中生产组件
  在 320px、明暗主题、中英文覆盖双图、未知／零值、14 周期导航、模型展开和焦点；
  精确 deadline 显示 300s → 5m、15s → 15s，并自然逐秒倒数至 0s。

后端烟测调用真实生产模块，但不是默认账号发现或真实 OAuth／HTTP 验收；前端使用注入 DTO
与隔离事件桥，不代表原生 Tauri 宿主或安装验收。临时 runner、页面和浏览器均已清理，
去敏前端证据仅在本地留存，不提交或公开上传。

### 0.5.6 安装包与公开发布

公开 origin 为 `https://github.com/vavilonska/tokenledger-omp.git`；本轮从公开基线
`89778ef8e823e1e3e913a70047367794c4cbab39` 接续。发布前确认远端 main 未前移、
`v0.5.6` tag／Release 无冲突，禁止移动旧 tag 或覆盖历史资产。

共同门禁闭合后，`corepack pnpm build:installer` 退出 0，Vite 转换 217 模块，
Rust GNU x64 release 构建完成，NSIS 成功生成。构建原名为
`src-tauri/target/x86_64-pc-windows-gnu/release/bundle/nsis/TokenLedger OMP_0.5.6_x64-setup.exe`；
交付副本为 `release/TokenLedger-OMP_0.5.6_x64-setup.exe` 及相邻 `.sha256`。

- 大小：**10,338,797 bytes**。
- SHA-256：`9fa7a2106d784b4409461a5286cd52355a5836ab4c878005d6e31856a678c598`。
- 安装程序和应用资源的产品名称均为 **TokenLedger OMP**，产品／文件版本均为 **0.5.6**；
  应用 PE machine 为 `0x8664`（x64），安装包 Authenticode 状态为 `NotSigned`。
- 交付入口：[v0.5.6 Release](https://github.com/vavilonska/tokenledger-omp/releases/tag/v0.5.6)。
  `v0.5.6` 绑定本轮源码提交，main 正常推送；Release 只上传本包与校验文件。
  `release/` 二进制按既有忽略约定留本地并作为 Release 资产分发，不加入 Git 源码历史。

发布使用环境提供的认证凭据调用 GitHub REST API，不新增 CI／密钥或改变全局工具配置。
本地发布收据留存远端 main／tag 身份、Release 资产大小，以及无认证独立下载安装包和校验文件
的核对结果；不公开本地收据或凭据。
临时下载与发布 runner 在交付时清理。签名与 updater 均未配置，继续手动下载更新。
公开版未在用户宿主安装或启动原生 UI；其他平台安装包、真实 OAuth／HTTP 和 CI 亦未验收。

### English summary

Version 0.5.6 adds 15-second primary-Codex refreshes when weekly remaining quota is above 0% and at
most 3%, returning to ordinary frequency at zero. Consumption after the first observed weekly zero
is excluded from subscription-cycle spend and allowance extrapolation, while the total ledger keeps
tokens, requests and pricing evidence. New weeks restore quota tracking; no UI badge is added.
The existing cycle-history popup adds stacked, shared-axis charts for server-observed quota usage
and complete cycle tokens, with historical navigation, unknown gaps, details, Chinese and themes.
There is no separate WebUI service or new dependency. Existing pricing/memory rules and identities
are unchanged. Backend scanner/SQLite and narrow-window production-component browser acceptance
passed, with targeted repairs and reruns recorded above; neither proves native-host or installation acceptance.

## 0.5.5 memory 估算排除修复

仅明确 `entry_kind == "model_usage"` 且 `purpose == "memory"` 的 OMP 事件排除估算费用贡献；
API USD／Codex credits 及日、会话、周、历史周期均适用。该规则不表示上游调用免费。
保留 tokens、去重请求数、原始成本／速度证据及账号归属；同模型普通请求、title／cache-warm、
其他用途或缺失用途仍按原计价规则，未定价部分继续标记 partial。

成功刷新会按保留的明确用途重算旧周期，包括源已删除但事实仍在账本中的 memory；
保持原周期边界和 recovery baseline，不新增伪 `Unattributed`，不猜测缺失用途。
无需 schema 或周期缓存 key 迁移；版本、应用身份、依赖保持不变。

2026-10-18 在隔离 Windows profile 执行 `corepack pnpm verify`：版本及四项前后端契约、
ESLint／Prettier、Svelte 检查（246 文件，0 错误／警告）、260 项前端测试、前端生产构建、
Rust 格式与 Clippy 通过。首次 Rust 运行 628 通过、3 失败：新删源 fixture 和临时 DTO
导出器漏了 session 头，另一周期 fixture 仍将“未知 title 加已排除 memory”的 subtotal
误断言为 None。补齐合法日志头并改为 Some(0) 且保持 partial 断言后，
`cargo test --manifest-path src-tauri/Cargo.toml --lib --locked providers::codex::local_usage`
定向补验 53 项全部通过；复用未受影响成功证据，不宣称完整套件首次直接通过。

两版各自真实生产 scanner／SQLite 账本／周期代码导出 DTO，短期 Vite 页面挂载实际
`UsageMetric`／`CycleUsageDetail`。每版 12 个 Chromium 交互场景覆盖 API／credits、
当前／删源重开历史、纯 memory／正常同模型 title／额外缺速 title。纯 memory 保留
tokens 和请求数、贡献 0 且不推算零额度；正常调用计入相应 API／credits 费用；
额外缺速调用保留用量，金额仍为 partial。
历史 baseline、token、请求数保持，不产生伪 Unattributed；hover、模型展开和 Escape
关闭通过。此证据证明生产 scanner 加浏览器真实组件，不冒充默认账号发现或原生 Tauri
桌面验收；未修改用户真实数据库、凭据或配置。

两版共同语义／UI 通过后，`corepack pnpm build:installer` 成功生成 GNU x64 NSIS 包。
仓库内的交付文件为 `release/TokenLedger-OMP_0.5.5_x64-setup.exe`，
SHA-256：`f72dd693352e95fc36cc575d37c3d16427edd9e8966d32dbcfbbaf8297fddb2a`，
相邻 `.sha256` 同步写入。版本和产品资源均为 0.5.5／TokenLedger OMP，旧版本安装包保留。
临时 Rust 导出器及页面源码在打包前已清理，Vite 与独立 Chromium 已退出；
去敏 DTO、截图、原始检查日志仅在本地留存。
本节构建与浏览器证据不包含安装或原生桌面验收，不沿用下文历史安装记录作为本次证明。

### 0.5.5 发布交付

2026-10-18 核对公开仓库 `origin` 为 `https://github.com/vavilonska/tokenledger-omp.git`，
远端已有版本仅 `v0.5.2`／`v0.5.3`，`v0.5.5` 无 tag／Release 冲突。因此沿用上述
已验收的 0.5.5 包，不升版、不重复构建、不覆盖历史 Release 或资产。
本次交付目标为 [v0.5.5](https://github.com/vavilonska/tokenledger-omp/releases/tag/v0.5.5)，
包含 Windows x64 NSIS 安装包及相邻 `.sha256`；发布验收要求 tag 绑定本轮公开源码提交，
且从 Release 实际下载的安装包 SHA-256 与上述本地包一致。
仅发布公开源码及这两项资产，不上传本地证据、用户数据或凭据。
继续通过 Releases 手动下载：安装包未做 Authenticode 签名，updater key／endpoints
保持为空；继承 CI 模板仍未启用，未执行的 CI、签名和安装验收不声明通过。

## 0.5.5 请求速度与部分估算修复

`package.json`、`src-tauri/Cargo.toml`、`src-tauri/Cargo.lock` 中应用自身包版本及
`src-tauri/tauri.conf.json` 同步为 0.5.5。本次计价修复不更改依赖、应用身份、签名或更新源；
保留下文已合入的依赖安全维护。

发布前需验证 Standard／Fast／Ultrafast 的 API 与购买积分费率、OMP 主请求与辅助调用的速度
证据、旧缓存／账本在有源和无源场景下的迁移，以及总计、模型、周期、Cost/MTok、分享中的
partial／未知语义。除明确 memory 估算排除项外，未知速度须保留 tokens，不能冒充未知模型、零费用或完整额度。
未采集且已删除的日志无法恢复，旧 Fast 标志也不能恢复 OMP 请求速度；保留首次观察账号归属
和周期边界，不将证据不足的历史金额显示为完整估算。

安装验收还发现旧自启动偏好与系统注册状态可能不一致。关闭一个已经不存在的自启动项现在
按幂等操作处理，避免保存计价显示设置失败；不会为此开启系统自启动。

2026-10-15 验证：版本及前后端契约、ESLint／Prettier、Svelte 类型检查、242 项前端测试、
前端生产构建、Rust 格式与 Clippy 均通过；完整 Rust 套件 625 项通过，无失败或忽略项。
另运行 9 个隔离程序场景，调用本版实际 OMP parser、scanner、SQLite 账本与两套计价函数，
覆盖三速度、两条辅助 memory 请求、删源重开后的重计价及无源旧记录保留 tokens。
本次未执行公开版安装包构建、安装或已安装 EXE 的 GUI 验收，不将源码与隔离运行证据冒充安装验证。

## 0.5.5 纳入的依赖安全维护 / Dependency security maintenance included in 0.5.5

前端锁文件统一使用 `source-map-js` 1.2.2，并将 `postcss-selector-parser` 更新至 7.1.6，
分别修复 [GHSA-68fv-2mgg-jv7q](https://github.com/advisories/GHSA-68fv-2mgg-jv7q) 和
[GHSA-rj75-hqrm-r3gf](https://github.com/advisories/GHSA-rj75-hqrm-r3gf)。
这些是构建／开发工具的传递依赖；此前锁文件维护本身不升级应用版本，也未发布或替换安装包。
本节维护已纳入 0.5.5；本次验证与安装包身份见上文。

The frontend lockfile now uses `source-map-js` 1.2.2 throughout and `postcss-selector-parser` 7.1.6
to address the advisories above. These are transitive build/development dependencies. This lockfile
maintenance itself did not bump the application version or publish/replace installers. These changes
are included in 0.5.5; current validation evidence and installer identity are recorded above.

合并 Rust 依赖更新后，Cargo 锁文件移除已不再被使用的 Windows 0.61 依赖图，并归一化
Windows 0.62 的引用，保证后续 `--locked` 构建无需重写锁文件；此归一化本身不升级 Rust 包。

After merging the Rust dependency updates, the Cargo lockfile removes the unused Windows 0.61
dependency graph and normalizes Windows 0.62 references so `--locked` builds need no lockfile rewrite.
This normalization itself does not upgrade Rust packages.

Claude OAuth 自定义远端端点及凭据请求的重定向必须使用 HTTPS；仅保留本机 loopback HTTP
开发支持，避免 access／refresh token 被发送到明文远端。

Claude OAuth custom remote endpoints and credential-request redirects now require HTTPS. Loopback
HTTP remains available for local development; access/refresh tokens are not sent to remote plaintext endpoints.

Antigravity 在 0.5.19 已改用[新的配额来源](providers/antigravity.md)。

As of 0.5.19, Antigravity uses the [new quota sources](providers/antigravity.md).

Rustls 更新至 0.23.45，修复 [GHSA-2mjx-qc3c-rqvc](https://github.com/advisories/GHSA-2mjx-qc3c-rqvc)；
同时满足该版本所需的 aws-lc-rs／aws-lc-sys 和 rustls-webpki 依赖约束。

Rustls is updated to 0.23.45 for [GHSA-2mjx-qc3c-rqvc](https://github.com/advisories/GHSA-2mjx-qc3c-rqvc),
along with the aws-lc-rs/aws-lc-sys and rustls-webpki versions required by this release.

Linux GTK 0.18 链仍需要 glib 0.18.5。`src-tauri/vendor/glib` 保留该版本的完整 crates.io 原包和
MIT 许可；原包 SHA-256 为 `233daaf6e83ae6a12a52055f568f9d7cf4671dabb78ff9560ab6da230ce00ee5`。
通过 `[patch.crates-io]` 回移 [gtk-rs/gtk-rs-core#1343](https://github.com/gtk-rs/gtk-rs-core/pull/1343)
（官方合并 `05dff0ee696f9bcd8617cd48c4b812d046d440cb`）的两处指针可变性修复，避免
`VariantStrIter` 将不可变 `&p` 作为 C 函数的输出参数。只更改 `src/variant_iter.rs` 的
`let p` → `let mut p` 和 `&p` → `&mut p`，其余原包源码保持不变，版本仍为 0.18.5。
这是 [GHSA-wrw7-89jp-8q8g](https://github.com/advisories/GHSA-wrw7-89jp-8q8g) 的本地安全回移，
不是伪装为上游 0.20，也不以手动关闭 GitHub 告警代替源代码修复。

The Linux GTK 0.18 graph still requires glib 0.18.5. `src-tauri/vendor/glib` preserves the complete
crates.io package and MIT license; its original archive SHA-256 is recorded above. The crates.io
patch backports the two pointer-mutability changes from upstream PR #1343 (merge commit above);
all other packaged source remains unchanged and the package version stays 0.18.5. This is a local
backport for GHSA-wrw7-89jp-8q8g, not a false upstream 0.20 identity or a manual advisory dismissal.
With GLib development libraries available, run the real optimized iterator regression tests:

```sh
cargo test --manifest-path src-tauri/vendor/glib/Cargo.toml --release variant_iter::tests
cargo tree --manifest-path src-tauri/Cargo.toml --locked --target x86_64-unknown-linux-gnu -i glib
```

2026-10-13 验证：隔离 Linux 环境、GLib 2.88.0、优化构建的 11 项迭代器测试通过；
独立程序通过实际 GVariant FFI 验证正反向迭代、Unicode 和空字符串，Linux GTK/Tauri
依赖树确认使用本地回移。原版在同一工具链下也通过这些测试，因此不宣称已复现优化器误编译。

Validation on 2026-10-13: all 11 optimized iterator tests and a standalone GVariant FFI smoke
passed against GLib 2.88.0, including bidirectional iteration, Unicode and empty strings.
The Linux GTK/Tauri graph resolves to this local backport. The unpatched package also passed
these tests on this toolchain; this does not claim a reproduced optimizer miscompilation.

## 中文

项目在 https://github.com/vavilonska/tokenledger-omp 公开发布。初始公开版本 0.5.2 提供 Windows x64 NSIS 安装包和 SHA-256。

运行 `corepack pnpm build:installer`，产物位于 `src-tauri/target/x86_64-pc-windows-gnu/release/bundle/nsis/`。发布前核对版本、前后端契约、类型检查、相关测试和文件哈希。

应用、数据库、凭据与自动启动标识独立，不自动迁移。

签名更新源尚未配置，updater key 和 endpoints 为空。通过 Releases 手动下载，不使用 OpenQuota 的二进制更新源或密钥。本次 Windows 安装包未做 Authenticode 签名。

继承的 CI／签名发布模板保存在 `docs/github-actions/`，没有自动启用。启用前需适配平台、签名和验证流程；未运行的 CI 不宣称通过。

## English

Published at https://github.com/vavilonska/tokenledger-omp. Initial public version 0.5.2 provides a Windows x64 NSIS installer and SHA-256 checksum.

Run `corepack pnpm build:installer`; output is under `src-tauri/target/x86_64-pc-windows-gnu/release/bundle/nsis/`. Check versions, frontend/backend contracts, types, relevant tests and hashes before publishing.

Application, database, credential and autostart identities are independent; no automatic migration is performed.

Signed updates are unconfigured; updater key/endpoints are empty. Download manually from Releases, never through OpenQuota's binary feed or key. This Windows package is not Authenticode-signed.

Inherited CI/signed-release templates are in `docs/github-actions/`, not enabled workflows. Adapt platform, signing and verification before enabling them; unrun CI is not claimed as passing.

## 0.5.3 修复 / Fix

Windows 清单独立于 Tauri 的图标／版本资源编译，并链接到所有可执行目标，包括 Rust 库单元测试。此前仅正式应用获得 Common Controls 6 声明，库测试会在加载 `TaskDialogIndirect` 时以 `0xc0000139` 退出。现在直接运行 `cargo test --manifest-path src-tauri/Cargo.toml --all-targets --locked`，不需要修改生成的 EXE。

同时修正 Windows 控制台测试的 C# 命名空间，并由 `SystemRoot` 定位系统 PowerShell，避免依赖开发 Shell 的 PATH。OMP 与 Codex 用量、存储和额度估算逻辑未改动。

The Windows manifest is compiled separately from Tauri's icon/version resources and linked into every executable target, including Rust library unit tests. Previously only the application received the Common Controls 6 declaration, so library tests exited with `0xc0000139` while importing `TaskDialogIndirect`. Run `cargo test --manifest-path src-tauri/Cargo.toml --all-targets --locked` directly; generated executables need no manual patching.

The Windows console test also uses a valid C# namespace and resolves system PowerShell through `SystemRoot` instead of relying on a developer shell's PATH. OMP/Codex usage, storage and quota-estimation logic is unchanged.

验证：真实 `cargo test --all-targets --locked` 执行了 564 项 Rust 测试，全部通过，无失败或忽略项；Clippy、版本一致性及格式检查通过。测试 EXE 与发布 EXE 的嵌入清单均包含 Common Controls 6；发布程序通过独立配置下的托盘启动检查，NSIS 安装包重新构建。未新增人工 UI 验收。

Validation: the real `cargo test --all-targets --locked` run passed all 564 Rust tests, with no failures or ignored tests. Clippy, version consistency and formatting checks passed. Both test and release executables contain the Common Controls 6 manifest. The application passed tray startup under a separate profile and the NSIS installer was rebuilt. No new manual UI acceptance was performed.

## 0.5.2 历史验证 / Historical validation

- 前端：223 项用例覆盖通过；Svelte 0 错误／0 警告；ESLint／Prettier 和前后端契约检查通过。
- Rust：Clippy 通过；隔离的生产源码核心测试 113 项通过，涵盖 OMP 账号匹配、去重、周重置锚点、API／credits 定价和周期汇总。
- Windows：NSIS 构建成功；发布 EXE 在独立测试配置中成功初始化托盘和应用。未覆盖已有安装，未新增人工 UI 验收。
- 限制：完整桌面 Rust 测试程序编译成功但启动报 `0xc0000139 STATUS_ENTRYPOINT_NOT_FOUND`，未记为通过；隔离核心测试不替代整个桌面套件。

- Frontend: 223 cases covered and passing; Svelte 0 errors/warnings; ESLint/Prettier and frontend/backend contracts passed.
- Rust: Clippy passed; 113 isolated production-source core tests passed, covering OMP account matching, deduplication, weekly anchors, API/credit pricing and cycle aggregation.
- Windows: NSIS built; the release EXE initialized its tray and application under a separate test profile. Existing installations were not replaced and no new manual UI acceptance was performed.
- Limitation: the full desktop Rust test executable compiled but could not start (`0xc0000139 STATUS_ENTRYPOINT_NOT_FOUND`); it is not reported as passing. Core tests do not replace the full desktop suite.
