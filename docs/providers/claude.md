# Claude Code

TokenLedger OMP tracks Claude subscription limits and local Claude usage history.

## What it tracks

| Metric                           | Meaning                                                      |
| -------------------------------- | ------------------------------------------------------------ |
| Session                          | Usage remaining in the current session window                |
| Weekly                           | Usage remaining in the weekly window                         |
| Sonnet / Fable                   | Model-specific limits when they are reported for the account |
| Extra Usage                      | Extra-usage allowance or spending reported by Claude         |
| Today / Yesterday / Last 30 Days | Tokens and estimated spend calculated from local usage logs  |
| Usage Trend                      | Recent local usage over time                                 |

## Sign-in and local data

Sign in with Claude Code by running `claude`. TokenLedger OMP reuses the credentials maintained by the
CLI, including `CLAUDE_CONFIG_DIR` when it is set. Refreshed CLI credentials are saved back to the
same source when possible.

## Multiple accounts

TokenLedger OMP discovers separate Claude Code logins that use custom `CLAUDE_CONFIG_DIR` homes and shows
each account as its own card with independent limits, plan, and local usage history. Logins belonging
to the same Claude account are combined automatically.

Account cards can be renamed from Customize or from the dashboard. If a login is removed, its card
is hidden and returns with its previous customization when the login is detected again.

Live subscription limits currently require a Claude Code login. On macOS, TokenLedger OMP can recognize
that Claude Desktop is installed, but it does not reuse Desktop's encrypted session. Run `claude`
and sign in once if Desktop is your only Claude login.

Spend history is calculated locally from Claude usage logs. It can also include compatible Claude
usage recorded by pi and, on macOS, Claude's local agent-mode sessions. These local records are not
uploaded by TokenLedger OMP.

## Custom OAuth endpoints

`CLAUDE_CODE_CUSTOM_OAUTH_URL` and `CLAUDE_LOCAL_OAUTH_API_BASE` must use HTTPS for remote hosts.
Plain HTTP is supported only for loopback development (`localhost`, `127.0.0.1`, and `::1`).
Gateway path prefixes are preserved. Do not include user information, a query or a fragment.
Loopback requests bypass proxies and redirects. Usage and renewal requests cannot follow
cross-origin redirects or downgrade to plaintext HTTP.

## Rate limits

When Claude returns 429, quota checks pause for 5, 10, 20, 40 and then 60 minutes, or longer
when requested by `Retry-After`. Local usage can still update. Only unexpired quotas from a
successful check for the same card, account, organization and credential generation can be shown
as stale, with their original observation time. A new account never borrows another card's limits.

## Troubleshooting

- **Not logged in** — run `claude`, complete sign-in, then refresh TokenLedger OMP.
- **Claude Desktop login found** — sign in once through the Claude Code CLI.
- **Session or token expired** — sign in again with `claude`.
- **No local history** — use Claude Code normally and check whether `CLAUDE_CONFIG_DIR` points to
  the directory containing your Claude data.
