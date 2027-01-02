# Command and behaviour reference

The full command list, what the gate decides and why, how each harness
registers, and the measured overhead. Configuration keys live in
[configuration.md](configuration.md); design decisions in
[design.md](design.md).

## Commands

| Command | What it does |
|---|---|
| `loadgate hook pre [--harness NAME] [--meter]` | Before-command hook; NAME is claude (default), codex, antigravity or opencode (`--record-only` is accepted and ignored) |
| `loadgate metered [--session ID] COMMAND` | Run COMMAND and record its CPU use (what the other harnesses' hooks rewrite commands into) |
| `loadgate hook post` | `PostToolUse` hook for the Bash tool |
| `loadgate ledger` | Print measured command costs and their classes |
| `loadgate ledger forget SIGNATURE` | Remove a signature from the ledger |
| `loadgate ledger report [--since 24h] [--by signature\|project\|session] [--json]` | CPU used per group over a time window, from `runs.log` |
| `loadgate shell INVOCATION` | Meter one shell invocation; this is what `CLAUDE_CODE_SHELL_PREFIX` points at |
| `loadgate capped [--cores N] -- CMD` | Run CMD locally at low priority on a few cores |
| `loadgate reserve --cores N [--minutes M] [--json] -- CMD` | Run CMD with exactly N cores of the shared agent-slice limit, for timed runs |
| `loadgate offload [report\|replay] [--since 24h] [--json]` | Check commands that belong on a server (`[offload]`) |
| `loadgate install [--apply]` | Print, or make, the harness settings changes |
| `loadgate install-backstop [--max-cores N] [--cpu-weight N] [--allowed-cpus LIST]` | Write the `agents.slice` unit and print the session wrapper |
| `loadgate slices [status\|apply\|watch\|install] [--json]` | Keep the low CPU weight, and an optional shared core limit, on agent slices of any name |

## Overrides

- `LOADGATE=local` skips the pre-build memory check. It changes nothing for
  the server offload rule (`[offload]`): a command that rule refuses runs here
  only when a reason is named with `LOADGATE_HERE=<reason>`.
- `LOADGATE_OFF=1` disables the before-command hook rewrite.

## Measured overhead

Measured on a 16-core machine at load 32–33: the wrapper adds about 1 ms to a
Bash call. The hooks take 4 ms (median) to 8 ms (95th percentile); the
`PreToolUse` hook alone is 4.0 ms (median) and 5.8 ms (95th percentile) for an
unknown command, and 4.3 ms and 6.5 ms for a deny. A process that only starts
and exits takes 3.2 ms and 5.1 ms there. The budget is 15 ms at the 95th
percentile.

## Harness registration

| Harness | File changed | State |
|---|---|---|
| Claude Code | `~/.claude/settings.json` (hooks, plus `CLAUDE_CODE_SHELL_PREFIX` pointing at the `loadgate-shell` link) | verified in real sessions |
| OpenCode | `~/.config/opencode/plugin/loadgate.ts` (a plugin) | verified in real sessions |
| Codex | `~/.codex/hooks.json` | verified in a real session; new hooks must be trusted in Codex with `/hooks` |
| Antigravity | `~/.gemini/config/hooks.json` | verified in a real session |

Claude Code has a shell-prefix setting, so its commands are measured without
rewriting them. The other harnesses have none, so their before-command hook
rewrites each command to `loadgate metered '<command>'`, which measures it;
the agent sees that rewritten command. `docs/design.md`, "Other harnesses",
has the event formats, the deny and rewrite mechanics per harness, and the
open points.

## Backstop and slices

`loadgate install-backstop` writes `~/.config/systemd/user/agents.slice` with
`CPUWeight=20`, reloads the systemd user manager, and prints a shell function
that starts sessions inside the slice. Under contention they yield CPU to the
desktop; on an idle machine they still get every core. `CPUWeight` alone is
weak, though: in a test, a burner inside the slice still took 6 to 7 of 16
cores from busy applications. `--max-cores N` adds `CPUQuota`, so all agent
sessions together never use more CPU time than N cores, even on an idle
machine. `--allowed-cpus 0-11` also confines sessions to those cores, which
needs the `cpuset` controller delegated to the user manager (a one-time root
change). To remove it: delete the unit file and the shell function, then run
`systemctl --user daemon-reload`.

`loadgate slices install` writes and starts a watcher service that keeps
`CPUWeight` (default 20) on every slice matching `[agent_slices] patterns`,
and — when `max_cores` is set — splits that many cores across the slices by
their smoothed recent use. `loadgate reserve` gives one timed run a fixed
share: it runs in a slice of its own that the watcher holds at exactly N
cores, prints a throttling summary on stderr at the end, and exits 75 when
the other slices could not each keep `min_cores`. To remove the watcher:
`systemctl --user disable --now loadgate-slices.service`, then delete the
unit file.

Details and rationale: [design.md](design.md), "The backstop", "Agent
slices", "Reserved runs", "Builds slice", "Shared memory limit".