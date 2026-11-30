# Antigravity 配额 / Antigravity quotas

TokenLedger OMP 只显示 Antigravity 报告的 Gemini 与第三方模型共享配额，不统计会话历史、用量或费用。
TokenLedger OMP shows only the shared Gemini and third-party quota pools reported by Antigravity, not session history, usage totals, or costs.

| 指标 / Metric | 配额窗口 / Pool and window                                    |
| ------------- | ------------------------------------------------------------- |
| Session       | Gemini，滚动 5 小时 / rolling 5 hours                         |
| Weekly        | Gemini，每周 / weekly                                         |
| Claude        | 第三方模型，滚动 5 小时 / third-party models, rolling 5 hours |
| Claude Weekly | 第三方模型，每周 / third-party models, weekly                 |

## 数据来源 / Sources

1. **Statusline 快照 / Statusline snapshot.** 默认读公开版应用数据目录下的 `antigravity/statusline.json`（Windows：`%APPDATA%\io.github.vavilonska.tokenledgeromp\antigravity\statusline.json`）。用 `ANTIGRAVITY_STATUSLINE_SNAPSHOT_PATH` 可指定其他文件；变量存在时只读指定文件，不因文件无效或缺失而改读默认文件。文件必须是本机绝对路径指向的普通文件，路径不得包含符号链接或 Windows 重解析点。文件不得超过 64 KiB，修改时间不得在未来，也不得早于五分钟前。

   By default, TokenLedger OMP reads `antigravity/statusline.json` under its app data folder (on Windows: `%APPDATA%\io.github.vavilonska.tokenledgeromp\antigravity\statusline.json`). Set `ANTIGRAVITY_STATUSLINE_SNAPSHOT_PATH` to select a different file. When set, even an invalid or missing override prevents reading the default file. Use an absolute path to a regular local file with no symbolic links or Windows reparse points in the path. The file must be at most 64 KiB and last modified no more than five minutes ago, not in the future.

2. **官方 `agy` 后备 / Official `agy` fallback (Windows only).** 快照无可用配额时，支持未受企业管理的官方 Windows `agy.exe` 稳定版 1.1.11 或更新版本。路径依次为 `ANTIGRAVITY_CLI_PATH`（若设置，只用此路径）、`%LOCALAPPDATA%\agy\bin\agy.exe`、应用数据目录下的 `tools/antigravity/agy.exe`。请只指定从 [Google 官方渠道](https://antigravity.google/docs/getting-started?tab=cli) 安装的程序，并在你自己的终端中完成 `agy` 登录。

   When the snapshot has no usable quota, the fallback supports the official unmanaged Windows `agy.exe` stable version 1.1.11 or later. It checks `ANTIGRAVITY_CLI_PATH` (exclusive when set), then `%LOCALAPPDATA%\agy\bin\agy.exe`, then `tools/antigravity/agy.exe` in the app data folder. Use only an executable installed from [Google's official distribution](https://antigravity.google/docs/getting-started?tab=cli), and sign in to `agy` separately in your own terminal.

有效快照优先且不启动 `agy`。后备仅在临时工作区和配置中执行 `/usage`，不发起模型轮次、不改写你的 Antigravity 设置。TokenLedger OMP 不直接读取登录凭据。刷新只展示一个来源；若两个来源都不可用，会显示原因，不显示上次的配额。

A usable snapshot wins without launching `agy`. The fallback runs only `/usage` in a disposable workspace and profile, without a model turn or changes to your Antigravity settings. TokenLedger OMP does not read sign-in credentials directly. Each refresh shows one source; if both are unavailable, it reports why and does not show the previous quotas.

## 设置快照 / Set up a snapshot

此可选示例使用 Python 3，把 [Google 官方 statusline](https://antigravity.google/docs/cli/statusline/) 传给脚本的 JSON 精简为配额与已知套餐档位，再原子替换快照。不保存邮箱、工作目录、对话或原始输入。先保存为 `tokenledger-agy-statusline.py`，再仅在你自己管理的本机普通目录配置路径。

This optional Python 3 example takes the [official statusline](https://antigravity.google/docs/cli/statusline/) JSON and atomically replaces the snapshot with only quotas and a known plan tier. It does not save emails, workspace paths, conversations, or raw input. Save it as `tokenledger-agy-statusline.py`; use an ordinary local directory only you control.

```python
import json
import os
import re
import stat
import sys
import tempfile
from pathlib import Path

PAIRS = {
    "gemini-5h": "gemini-5h",
    "gemini-weekly": "gemini-weekly",
    "3p-5h": "claude-5h",
    "3p-weekly": "claude-weekly",
}
TIERS = {
    name: tier
    for tier in ("Free", "Pro", "Ultra")
    for name in (tier.lower(), "google ai " + tier.lower())
}
TIMESTAMP = re.compile(
    r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}"
    r"(?:\.[0-9]{1,9})?(?:Z|[+-][0-9]{2}:[0-9]{2})"
)


def not_a_link(info):
    reparse = getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
    return not stat.S_ISLNK(info.st_mode) and not (
        getattr(info, "st_file_attributes", 0) & reparse
    )


def save():
    if len(sys.argv) == 2:
        target = Path(sys.argv[1])
    elif len(sys.argv) == 1 and os.name == "nt":
        target = (
            Path(os.environ["APPDATA"])
            / "io.github.vavilonska.tokenledgeromp"
            / "antigravity"
            / "statusline.json"
        )
    else:
        raise ValueError("select a snapshot path")
    if not target.is_absolute() or ".." in target.parts or target.drive.startswith("\\\\"):
        raise ValueError("use an absolute local path")
    if os.name == "nt" and any(":" in part for part in target.parts[1:]):
        raise ValueError("do not use an alternate file stream")

    data = json.load(sys.stdin.buffer)
    source = data.get("quota") if isinstance(data, dict) else None
    quota = {}
    if isinstance(source, dict):
        for key, alias in PAIRS.items():
            raw = source.get(key, source.get(alias))
            if not isinstance(raw, dict):
                continue
            disabled = raw.get("disabled")
            remaining = raw.get("remaining_fraction")
            if disabled is not None and disabled is not False:
                continue
            if type(remaining) not in (float, int) or not 0 <= remaining <= 1:
                continue
            bucket = {"remaining_fraction": remaining}
            reset = raw.get("reset_time")
            if isinstance(reset, str) and TIMESTAMP.fullmatch(reset):
                bucket["reset_time"] = reset
            quota[key] = bucket
    snapshot = {"quota": quota}
    tier = data.get("plan_tier") if isinstance(data, dict) else None
    if isinstance(tier, str) and (label := TIERS.get(tier.strip().lower())):
        snapshot["plan_tier"] = label

    for directory in reversed(target.parents):
        try:
            info = directory.lstat()
        except FileNotFoundError:
            directory.mkdir(mode=0o700, exist_ok=True)
            info = directory.lstat()
        if not (stat.S_ISDIR(info.st_mode) and not_a_link(info)):
            raise ValueError("the directory path must not contain links")
    try:
        info = target.lstat()
    except FileNotFoundError:
        pass
    else:
        if not (stat.S_ISREG(info.st_mode) and not_a_link(info)):
            raise ValueError("the target must be an ordinary file")
    temp = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w", encoding="utf-8", dir=target.parent, delete=False
        ) as file:
            temp = Path(file.name)
            json.dump(snapshot, file, allow_nan=False, separators=(",", ":"))
        temp.replace(target)
    finally:
        if temp is not None:
            temp.unlink(missing_ok=True)
    print("TokenLedger OMP: quota snapshot updated" if quota else "TokenLedger OMP: no quota")


try:
    save()
except (OSError, KeyError, ValueError):
    sys.exit("TokenLedger OMP: could not write the quota snapshot")
```

如需启用，将以下 `statusLine` 块手动合并进你自己的 `~/.gemini/antigravity-cli/settings.json`，保留其他设置。下例面向 Windows 默认快照路径，需 Python 3.8+ 和 `py` 启动器；把脚本路径换成真实路径。TokenLedger OMP 不会修改此文件。

To opt in, manually merge this `statusLine` block into your own `~/.gemini/antigravity-cli/settings.json` and keep the other settings. This Windows example uses the default snapshot path and requires Python 3.8+ and the `py` launcher. Replace the sample script path. TokenLedger OMP never edits this file.

```json
{
  "statusLine": {
    "type": "command",
    "command": "py -3 \"C:\\Users\\YOUR_NAME\\tokenledger-agy-statusline.py\"",
    "stack_with_default": true
  }
}
```

在 macOS 或 Linux，或使用自定义文件时，把目标文件的绝对路径作为脚本的参数，并用同一路径为 TokenLedger OMP 设置 `ANTIGRAVITY_STATUSLINE_SNAPSHOT_PATH`；例如 `python3 '/home/YOUR_NAME/tokenledger-agy-statusline.py' '/home/YOUR_NAME/.local/share/tokenledger-quota/statusline.json'`。应用需在继承该环境变量的进程中启动。快照随 `agy` 更新，不要通过修改文件时间让旧配额看起来有效。

On macOS or Linux, or for a custom file, pass the absolute output path to the script and use the same path for `ANTIGRAVITY_STATUSLINE_SNAPSHOT_PATH` in TokenLedger OMP's launch environment; for example, `python3 '/home/YOUR_NAME/tokenledger-agy-statusline.py' '/home/YOUR_NAME/.local/share/tokenledger-quota/statusline.json'`. Let `agy` refresh the snapshot; don't touch an old file to make its quotas appear current.

## 排错 / Troubleshooting

- **快照缺失、过期或路径不合规 / Missing, stale, or unsafe snapshot:** 确认自定义 statusline 在 `agy` 中运行，把快照写到正确位置，再刷新应用。 / Confirm the statusline is running in `agy` and writes to the selected path, then refresh the app.
- **`agy` 不可用或不满足版本要求 / Missing or unsupported `agy`:** 检查路径和版本；如已设置 `ANTIGRAVITY_CLI_PATH`，修正或取消该变量。受企业管理的安装不使用自动后备。 / Check the path and version. Fix or unset an incorrect `ANTIGRAVITY_CLI_PATH`. Managed installations do not use the automatic fallback.
- **`agy` 未返回可用配额 / `agy` returned no usable quota:** 在你自己的终端打开 `agy`，检查登录和 `/usage`，再刷新应用。只有实际报告、尚未重置的配额桶才会显示。 / Open `agy` in your terminal and check sign-in and `/usage`, then refresh. Only reported quota buckets that have not reset are shown.
