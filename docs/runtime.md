# Runtime auto-switching

codex-switch supports a one-shot account check and a managed Codex session that can change
ChatGPT OAuth accounts without restarting the TUI. Run `codex-switch <command> --help` for the
authoritative option list.

## One-shot auto-switch

```sh
codex-switch auto-switch
```

The command checks the current and stored ChatGPT OAuth accounts, applies the quota-aware selection
policy, and switches when that policy selects a different eligible account. This includes recovery
when the current account is out of usage. It refuses to switch while an unmanaged Codex process is
active.

The default policy prefers an eligible account when every canonical usage window reported for that
account is at zero. A missing 5-hour or weekly window is ignored rather than treated as zero; when
both windows are reported, both must be zero for this priority to apply.

Accounts that are out of credits, rate-limited, usage-limited, blocked by spending control, at 100% usage, or disabled are not
replacement candidates. A disabled current account is kept while it remains usable. API key
accounts are not usage-checkable and are skipped.

## Run a managed Codex session

```sh
codex-switch run
codex-switch run -- resume
codex-switch run -- resume --last
codex-switch run -- resume <session-id>
```

Codex arguments must appear after `--`. To use another Codex executable:

```sh
codex-switch run --codex-bin /path/to/codex -- resume
```

`run` supports Codex interactive commands that accept `--remote`: the default TUI, `resume`, and
`fork`. It checks accounts before startup, starts `codex app-server`, launches the remote TUI
through a local WebSocket proxy, and forwards the supplied Codex arguments.

If the startup check finds that the current account is usage-limited but no usable replacement
exists, `run` continues with the current Codex auth instead of blocking startup.

## In-session switching

During a managed session, codex-switch can load another ChatGPT OAuth account into the running
Codex app-server without restarting the TUI:

- Usage-limit errors trigger an immediate recovery attempt.
- `account/rateLimits/updated` notifications trigger immediate recovery for hard limits.
- A notification near the shared 5% bottleneck headroom threshold triggers a background re-check.
- Best-effort background checks run every 15–45 minutes.
- `codex-switch switch <name-or-id>` from another shell is hot-loaded by managed sessions.

Normal rate-limit updates do not block the TUI on usage API calls. Selecting a replacement and
applying it to a running session are separate steps: runtime login waits until the active turns
finish, fail, or are cancelled by the user. This includes other loaded threads and subagents;
waiting for approval or user input still counts as active work. Long-running turns can delay a
switch indefinitely. codex-switch does not automatically cancel or replay a turn.

Before logging in, the proxy checks the app-server's loaded thread states and briefly holds new
client requests until login finishes. Stream output, approval replies, and cancellation continue
to flow. If thread state cannot be established (including unsupported server APIs), the switch
stays deferred and the session continues on its existing account. An ambiguous login timeout
closes the proxy rather than allowing new work to race an unknown login outcome.

The on-disk current account can already be the selected replacement while a managed session is
still finishing work on the previous account. Token refresh remains tied to that session's
running account, and the TUI switch notification is emitted only after successful runtime login.
Each managed session waits for its own activity to finish.

An external-token refresh callback after `401 Unauthorized` requests a new credential even if the
rejected token has not expired. It stays bound to the running stored account, not the selected
on-disk replacement. Proxy traffic continues while refresh runs, and overlapping refresh callbacks
are rejected. The callback has an eight-second reply budget, below Codex's ten-second deadline.
If it times out, the pending OAuth operation can still finish and save rotated credentials; it does
not send a late success or rewrite the selected `auth.json`. Queued or running credential writes
retain the refresh locks even if their async waiter is cancelled. Runtime login waits for that operation
to settle. Terminating the process can still interrupt pending work.

An account that runs out of quota can still fail its current turn before the next turn uses the
replacement. Waiting avoids changing identity underneath an active response (which recent Codex
versions can reject with `application network permission was revoked`); it does not migrate an
in-flight response or suppress unrelated network-policy errors.

Runtime switching requires ChatGPT OAuth accounts. API key accounts are not usage-checkable and
cannot be applied to a running app-server. Explicitly switching to one still updates `auth.json`
for the next Codex process, while an existing managed session keeps its current runtime auth.

## Diagnostics

Each `run` process writes diagnostics under `~/.codex-switch/logs/`. Startup diagnostics also go to
stderr until control passes to the TUI; background diagnostics then remain in the log file so they
do not corrupt terminal rendering.

Set `CODEX_SWITCH_LOG` to a level such as `off` or `debug`, or to a full tracing filter. Managed
sessions also start best-effort cleanup for matching runtime logs older than seven days and never
delete the current process log.

See [Maintenance and diagnostics](maintenance.md) for `doctor` and `logs` commands.
