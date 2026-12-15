# Z.ai

TokenLedger OMP tracks quota information for the Z.ai GLM Coding Plan.

## What it tracks

| Metric       | Meaning                                      |
| ------------ | -------------------------------------------- |
| Session      | Usage remaining in the rolling 5-hour window |
| Weekly       | Usage remaining in the rolling 7-day window  |
| Web Searches | Monthly web-search allowance remaining       |

## Setup

Set `OPENQUOTA_ZAI_REGION` before launch and restart after changing it. Use `global` (default,
`api.z.ai`, Bearer authorization) or `cn` (BigModel China, `open.bigmodel.cn`, raw authorization).
Keys, dashboard links and cached quotas are scoped to the selected region. The app never probes
the other endpoint or forwards the key on a redirect. `CREDIT_LIMIT` entries are supported.

Add a key in **Customize** for the selected region. A saved key takes priority. Global also
supports `ZAI_API_KEY`, `GLM_API_KEY`, `~/.config/tokenledger-omp/zai.json` and `~/.config/zai/key.json`.
China uses a separate saved key, `~/.config/tokenledger-omp/zai-cn.json` or `ZAI_CN_API_KEY`;
global credentials are not a fallback.

中国区请在启动前设置 `OPENQUOTA_ZAI_REGION=cn`，重启后为 **Z.ai (BigModel China)**
单独配置密钥。默认 `global` 使用国际站；两区不共用密钥、缓存或管理链接。

The key must belong to an account with an active GLM Coding Plan.

## Troubleshooting

- **Add an API key** — add a key in Customize or provide one through a supported external source.
- **API key invalid** — check the region and verify the key on that region's dashboard.
- **No active coding plan** — confirm that the account has an active GLM Coding Plan.
- **Usage unavailable** — check the connection and refresh again.
