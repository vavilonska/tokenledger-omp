# OpenQuota 上游核对 / Upstream review

对照 / Compared: [deviffyy/OpenQuota `0b21b35…20feed6`](https://github.com/deviffyy/OpenQuota/compare/0b21b35...20feed6), 2026-12-15.

在独立公开基线上按行为移植，不整仓合并或替换产品标识。保留 OAuth 续期、账号隔离、窗口权限和重置卡代际校验。

Changes were selected by behavior, not by merging the upstream release. OAuth renewal, account isolation, window permissions and reset-credit generation checks remain in place.

| 来源 / Source | 本分支行为 / Behavior here |
| --- | --- |
| [20feed6](https://github.com/deviffyy/OpenQuota/commit/20feed6) | Windows 自启仅在显式切换或重置时按系统状态更新，失败回滚。 / Explicit startup changes and resets reconcile with OS state and roll back on failure. |
| [d6557dd](https://github.com/deviffyy/OpenQuota/commit/d6557dd) + [249fa9b](https://github.com/deviffyy/OpenQuota/commit/249fa9b) | Claude 429（含空响应）暂停查询，只保留同一主体未过期额度，本地用量独立更新。 / Claude backs off on 429, even without JSON; only unexpired same-subject quotas can remain alongside fresh local usage. |
| [3ea7191](https://github.com/deviffyy/OpenQuota/commit/3ea7191) | Claude 远端限 HTTPS，环回不经代理，不跨源转发凭据。 / Remote Claude endpoints require HTTPS; loopback bypasses proxies and credentials never follow cross-origin redirects. |
| [249fa9b](https://github.com/deviffyy/OpenQuota/commit/249fa9b) | [Z.ai](providers/zai.md) 分区隔离、[OpenCode](providers/opencode.md) 两种 SQLite 历史、[Codex](providers/codex.md) 个人工作区限额。 / Region-bound Z.ai credentials, both OpenCode SQLite formats and a read-only personal Codex workspace limit. |

[Antigravity](providers/antigravity.md) 继续优先使用 statusline，受控 CLI 只整份替换，不回填失败配额。默认开启的设备本地日志计量只用于本机 API 价值估算，不是云端账号额度；不直接调用 OAuth 或私有 RPC。

Antigravity retains statusline priority and controlled, whole-report CLI fallback without replaying stale quota. Default device-local metering estimates API value, not a cloud account balance. It uses neither direct OAuth nor private RPCs.

依赖 / Dependencies: [#32](https://github.com/vavilonska/tokenledger-omp/pull/32), [#41](https://github.com/vavilonska/tokenledger-omp/pull/41), [#39](https://github.com/vavilonska/tokenledger-omp/pull/39), [#29](https://github.com/vavilonska/tokenledger-omp/pull/29), [#40](https://github.com/vavilonska/tokenledger-omp/pull/40)（仅 12 项非 Tauri 更新 / twelve non-Tauri updates only）. Tauri JS API / CLI: `2.12.3` / `2.12.2`.
