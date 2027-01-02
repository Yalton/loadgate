# loadgate — keep heavy agent commands off a busy workstation

Status: design, written 2026-11-13. Implementation has started; the
README says what works.

Companion spec: `/data/fast/Projects/Tech/ProgramsBots/Vapula/docs/compute-offload.md`
describes the remote side (`vapula run`, the router, the runner daemon).
loadgate is the local side only.

## What this is for

On 2026-11-13 one Claude Code session ran a `dotnet test` reachability sweep
that put 188 runnable threads on a 16-core desktop. Load average reached 175
and the machine was close to unusable. Nothing stopped it, and nothing told
the session that idle machines were available. An earlier owner ruling
(2026-11-07, recorded in sundering's `tools/remote-bot-eval`) already said
heavy test runs leave the desktop, but it is enforced only for one tool in
one repository.

loadgate is a small local tool that sits in front of an agent's shell
commands. When a command is known to be heavy and the machine cannot absorb
it, loadgate refuses the command and tells the agent to rerun it through an
offload command. It learns which commands are heavy by measuring them.

It must be useful without Vapula. The offload command is a configured
string; with none configured, loadgate offers only a capped local run.

## Non-goals

- Running anything remotely. That is `vapula run`.
- Choosing a remote host.
- Sandboxing or security. An agent that wants to evade the gate can. The
  gate exists to stop accidents, and the CPU backstop covers what it misses.
- Gating commands a human types in their own terminal.

## Parts

1. **Gate**: a Claude Code `PreToolUse` hook on the Bash tool.
2. **Meter**: records CPU time used by each Bash command.
3. **Ledger**: a local file of command signatures and what they cost.
4. **Capped runner**: `loadgate capped -- CMD`, a local fallback that runs a
   command at low priority on a few cores.
5. **Backstop**: a systemd slice that limits how much CPU agent sessions can
   take from the desktop, whatever the gate decides.
6. **Builds slice**: one memory limit for every build the meter starts, and
   a free-memory check before each one (see "Builds slice").

## The gate

### Decision

For each Bash tool call the hook computes the command's signatures (below)
and looks them up in the ledger. It then decides:

| Ledger says | Machine load | Decision |
|---|---|---|
| unknown or light | any | allow |
| heavy | below threshold | allow |
| heavy | at or above threshold | deny |
| saturating | below threshold | allow, with a one-line advisory |
| saturating | at or above threshold | deny |

Nothing is refused on an idle machine (owner decision, 2026-11-13). A heavy
command is never denied for being heavy, only for arriving when the machine
is already loaded.

"Saturating" is a second class above "heavy": a command whose measured
average core use is at least `saturate_cores` (default: 75% of the
machine's cores). A pressure-only gate lets such a command through on an
idle machine, which is what happened on 2026-11-13. The owner chose not to
deny it. Instead the hook allows it and attaches one line of context for
the agent, for example: "loadgate: this command used 14 of 16 cores last
run; `vapula run -- ...` would run it elsewhere." The agent decides.
Protection of the desktop in this case comes from the backstop, not the
gate. The advisory is returned as `additionalContext` with no
`permissionDecision`, so the hook does not also approve a command the user
would otherwise be asked about. The model receives it as
`PreToolUse:Bash hook additional context: <text>` (confirmed in a real
session, with and without `permissionDecision: "allow"`).

The threshold is the 1-minute load average, default 24 on this 16-core
machine (the owner's range is 20 to 30, which they find tolerable). It is
configured as an absolute number, because that is the number the owner sees
in `uptime`. Load average lags a sudden spike by tens of seconds, so the
hook also treats the machine as loaded when the count of currently runnable
tasks (fourth field of `/proc/loadavg`) is at least twice the threshold.

### Always allowed

- Commands that already start with the offload command, `loadgate`, or
  `ssh`.
- Commands carrying the local override (below).
- Everything, when the hook fails, times out, or cannot read its ledger.
  The gate fails open and stays silent. A broken gate must never block
  work.

### Deny message

One line, returned as `permissionDecisionReason`, for example:

```
loadgate: `dotnet test` used 8 cores for 11 min in its heaviest of 2 recorded runs and this machine is busy (load 31, limit 24). Rerun as: vapula run -- dotnet test tests/Sundering.CoreTests --filter ... (must run here? prefix with LOADGATE=local)
```

The evidence is the kept run that used the most CPU, since the class is
decided by the high percentile and the latest run may have been a quick
filtered one.

The message contains the full rewritten command so the agent can copy it.
A plain single command is rewritten by putting the offload command in
front. Anything else (a chain, a pipe, a loop, a leading `NAME=value`) is
rewritten as `OFFLOAD sh -c '<command>'`, because a prefix would only
reach the first part of it. A command of several lines cannot be shown on
one line; the message then says `Rerun it through: OFFLOAD sh -c '<the
command>'`. With no offload command configured, `loadgate capped --` takes
its place.

The gate denies and explains; it does not silently rewrite the command to
run remotely (owner decision). A silent rewrite would surprise an agent
whose test needs the local display or GPU.

Hook output shape (Claude Code hooks reference): JSON on stdout, exit 0,

```json
{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": "..."}}
```

The model receives the reason as the tool result, marked as an error,
with a fixed prefix: `PreToolUse:Bash hook error: <reason>`. The command
does not run. The deny holds in `--dangerously-skip-permissions` sessions
(confirmed by the spike). In the spike a model that had been told to make
one call and stop did not rerun the suggested command, saying the
instruction came from a hook and not from the user. Given an ordinary task
("run tools/burn 2 1 and tell me what it printed"), the same model read
the deny, reran through the suggested command, and reported the output
(gate trial, 2026-11-13).

A command is looked up by each of its non-exempt segment signatures and,
when it has several, by the whole chain; the worst class found decides.
Denies, overrides and advisories are appended to `gate.log` in the state
directory.

### Local override

A command that begins with `LOADGATE=local ` is allowed and logged. It is
for work that cannot leave the machine: anything needing the display, the
local GPU, a local device, or local-only services. The override is an
ordinary environment assignment, so the command still runs unchanged.

If the offload command reports that no host is available (see exit codes in
the Vapula spec), the agent's fallback is `loadgate capped -- CMD`.

### Cost budget

The hook runs before every Bash call in every session, including
subagents. Budget: 15 ms at the 95th percentile, no network, no tokens when
it allows. It reads one small ledger file and one `/proc` file.

Language: Rust, one static binary with no runtime dependency (decided
2026-11-13; the owner left the choice open). Measured on this machine at
load 15: a minimal Python hook (`python3 -S -I`, reading JSON from stdin)
takes 18 ms median and 20 ms at the 95th percentile, already over budget,
against 2 ms for a process that does no interpreter start-up. The hook runs
twice per Bash call (before and after) in every session, and it matters
most when the machine is overloaded, which is when interpreter start-up is
slowest. Rust 1.99 and cargo are installed. The implementing session must
report the measured latency of the finished hook.

## Signatures

A signature identifies "the same kind of command" across runs. It is
computed from the command text and the repository:

1. Split the command on `&&`, `||`, `;` and `|` into segments.
2. In each segment drop leading environment assignments and wrappers
   (`nice`, `timeout N`, `time`, `env`, `stdbuf ...`).
3. Drop trivial segments (`cd`, `echo`, `export`, `sleep`, `git` plumbing,
   and similar; the list is configurable).
4. A segment's signature is its program plus its subcommand words up to the
   first option or path-like argument: `dotnet test`, `cargo test`,
   `tools/validate`, `godot --headless` (a short table names the options
   that count as part of the signature for specific programs).
5. The key is `(repository root, segment signature)`. The repository root is
   the main worktree's top level, so every worktree of a repository shares
   one entry.

A command is heavy if any of its segments is heavy. Measured cost is
credited to a segment only when the command has exactly one non-trivial
segment; otherwise it is credited to the whole normalized command. This
avoids blaming `git status` for the cost of the `dotnet test` it was
chained to.

The same signature can be cheap or expensive depending on arguments
(`dotnet test --filter OneTest` versus a full sweep). The ledger therefore
keeps the last several runs and classifies on a high percentile, not the
mean, and a deny message must show the evidence so the agent can judge.
Expect false positives here; the override exists for them.

## The meter

Requirement: for each Bash tool call, record wall-clock seconds and CPU
seconds (user plus system) including child processes, at near-zero cost.

Claude Code hooks do not report CPU use. `PostToolUse` gives only
`duration_ms`. The meter is therefore a `CLAUDE_CODE_SHELL_PREFIX` wrapper
(chosen by the spike of 2026-11-13, Claude Code 2.1.325, zsh; evidence in
"Verified by experiment" below).

### How the prefix behaves

With `CLAUDE_CODE_SHELL_PREFIX=/path/to/wrapper` set, Claude Code runs the
wrapper with exactly one argument for every process it would otherwise
start through a shell:

- **Bash tool calls.** The argument is the whole shell invocation:

  ```
  source ~/.claude/shell-snapshots/snapshot-zsh-….sh 2>/dev/null || true && { … setopt … ; } >/dev/null 2>&1 || true && … && eval '<the command, shell-quoted>' < /dev/null && pwd -P >| /…/claude-XXXX-cwd
  ```

  Without the prefix Claude Code runs this text as `/usr/bin/zsh -c TEXT`.
  The wrapper must do the same; running it with `sh` would silently change
  the shell the agent's commands run in.
- **Hook commands.** The argument is the hook's command string.
- **Stdio MCP servers.** The argument is the server's command line.

Working directory tracking is done by the `pwd -P >| …-cwd` at the end of
the invocation, inside the shell the wrapper starts, so running that shell
as a child of the wrapper loses nothing: a `cd` in one call is still in
effect for the next.

### The wrapper

`loadgate shell INVOCATION` (a subcommand of the same binary; the scaffold
binary starts in about 2 ms, and the throwaway `sh` wrapper used in the spike added about
9 ms per call because of its `date` and `sed` children):

1. If the argument does not have the shape `… && eval WORD < /dev/null &&
   pwd -P >| <path>-cwd` (taking the first ` && eval ` and the last tail,
   since the command itself may contain either), it is not a Bash tool
   call: `exec /bin/sh -c "$1"` and do nothing else. This keeps
   hooks and MCP servers unmetered, cannot loop (the wrapper never starts
   anything through the prefix), and leaves no extra process beside a
   long-lived MCP server.
2. Otherwise start `$SHELL -c "$1"` as a child with stdio inherited, wait
   for it, and read the CPU time of waited-for children
   (`getrusage(RUSAGE_CHILDREN)`), which covers every descendant the shell
   waited for. Signals sent to the wrapper by another process (TERM, INT,
   HUP, QUIT) are passed on to the shell.
3. Append one line to `runs.log`: session id (`CLAUDE_CODE_SESSION_ID` is
   in the wrapper's environment), working directory at start, the command
   text (the shell-quoted word after `eval`, unquoted), start time, wall
   seconds, user and system CPU seconds, exit status.
4. Exit with the child's status. If anything in steps 2 to 3 other than
   the command itself fails, still run the command and exit with its
   status; the meter fails open like the gate.

The wrapper's record is complete without the hooks: it has the command
text, the directory and the session. The `PostToolUse` hook is not needed
to measure anything; it only triggers folding `runs.log` into the ledger.
`tool_use_id` is not visible to the wrapper. Where a record must be tied
to one hook event, join on session id plus command text plus time; two
identical commands running at once in one session have the same signature,
so confusing them does no harm.

The prefix is set in the `env` block of `~/.claude/settings.json`:
`"env": {"CLAUDE_CODE_SHELL_PREFIX": "/path/to/loadgate-shell"}`. The spike
confirmed that the `env` block works as well as the process environment.
It tested only a value that is the path of one executable; whether the
value may contain arguments (`loadgate shell`) was not tested. So the
value points at one file: either a two-line script that runs
`exec loadgate shell "$1"`, or a `loadgate-shell` link to the binary,
which the binary recognises by the name it was started under.

Commands run in the background (`run_in_background`) go through the
wrapper too; their record is written when the shell exits.

Known limits:

- CPU used by processes the command leaves running after its shell exits
  (daemons, `nohup … &` without `wait`) is not counted.
- The recognition of a Bash tool call depends on the shape of the
  invocation text, which is Claude Code's internal format and can change
  with a release. The fallback is to pass the invocation through
  unmetered, which is safe. `loadgate ledger` should show the date of the
  last metered run so a silent stop is visible.

Rejected: an exit trap added through `updatedInput` (shows in every
transcript, defeated by a command's own trap) and wall-clock only (not
needed).

## The ledger

One file per machine: `~/.local/state/loadgate/ledger.json`, replaced
atomically. Raw measurements append to `~/.local/state/loadgate/runs.log`
and are folded into the ledger by `loadgate hook post` and by `loadgate
ledger`. The directory follows `$XDG_STATE_HOME`, and `$LOADGATE_STATE_DIR`
overrides it (used by tests and trials).

The ledger records how many bytes of `runs.log` it has folded, so a fold
reads only what is new. A lock file in the same directory serialises
folds; appends take it shared, so a fold never reads half a line and can
rotate the log (to `runs.log.1`, once it passes 8 MB). A command whose
segments are all trivial is logged but gets no ledger entry. The class is
not stored; it is computed from the kept runs and the current thresholds
whenever the ledger is read.

Per signature it holds the last 8 runs (CPU seconds, wall seconds, date)
and a derived class:

- **heavy**: 90th-percentile CPU seconds at least `heavy_cpu_seconds`
  (default 120) and average cores at least `heavy_cores` (default 3).
- **saturating**: heavy, and average cores at least `saturate_cores`. (A
  short burst on every core is not saturating; it must also reach the
  heavy thresholds.)
- **light**: otherwise.

"Average cores" is total CPU seconds over total wall seconds across the
kept runs. It is weighted by time, so quick filtered runs do not hide one
full sweep. The 90th percentile is nearest-rank; with 8 runs that is the
largest.

Entries not seen for 30 days are dropped. A seed file shipped with loadgate
marks a few obvious signatures heavy before any measurement exists
(`dotnet test`, `cargo test`, `godot --headless`, `pytest -n`). A
repository may add its own in `.loadgate.toml` at its root, which can also
mark a signature as always light:

```toml
heavy = ["tools/full-sweep"]
light = ["cargo test"]
```

Strongest first: the repository's `light` list; measurements, once a
signature has 3 kept runs; the repository's `heavy` list and the seed
list; measurements from fewer runs. So a seed is cleared by three light
runs, an unlisted command is classed from its first run, and `light`
overrides everything. A seeded signature whose first runs already fill the
machine is reported as saturating. A repository file that cannot be parsed
is ignored by the gate. A `ledger.json` that exists but cannot be read
makes the gate allow everything, seeds included; a missing one is an empty
ledger, and the seeds apply.

A denied seeded command that is rerun through `loadgate capped` or the
offload command is recorded under that wrapper's signature, so the seed is
cleared only by runs made directly, while the machine is not loaded.

`loadgate ledger` prints the table; `loadgate ledger forget SIGNATURE`
removes an entry. The owner must be able to see why a command was denied.

`loadgate ledger report` answers a different question: what used the CPU
over a time window. Frequent commands push their older runs out of the
ledger, so it reads `runs.log` and `runs.log.1` instead, under the shared
lock so a rotation cannot fall between the two. It sums the runs started in
the window under the signature each record was credited to, the same one
the ledger folds under, grouped by signature, repository root or session.
The window reaches back only as far as the older log, about 16 MB of
records. The meter records the harness's own tool calls, not the processes
they start, so a wrapper script and what it runs are one record and nothing
is counted twice, unless a recorded command itself runs `loadgate metered`.

## The capped runner

`loadgate capped [--cores N] -- CMD` runs the command locally at `nice 19`
inside a transient systemd scope with a CPU quota of N cores (default 4).
It streams output and returns the command's exit status. It is the fallback
when nothing remote is available and for work that must stay local but
should not take the whole machine. With the builds slice on, its scope runs
in that slice, under the shared memory limit (see "Builds slice").

## The backstop

The gate cannot catch the first run of an unknown heavy command. The
backstop makes that run slow instead of harmful.

Facts on this machine: every Claude session started from tmux lives in its
own scope under `user@1000.service/app.slice` (for example
`tmux-spawn-<uuid>.scope`), and the `cpu` controller is delegated to the
user manager, so per-slice CPU settings work without root.

Design: a user slice `agents.slice` with a low `CPUWeight` (default 20,
against 100 for everything else). A weight only matters under contention:
on an idle machine agents still get every core, and when the desktop wants
CPU it wins. Agent sessions are started inside that slice
(`systemd-run --user --scope --slice=agents.slice claude ...`, behind a
shell wrapper so the owner types the same thing as today). An optional
`AllowedCPUs` setting can reserve cores for the desktop outright.

`loadgate install-backstop` writes the slice unit and prints the wrapper;
it changes nothing else. This part has no dependency on the gate or on
Vapula and can ship first.

## Agent slices

Not every agent is started through the wrapper. An IDE or harness may put
its agent processes in user slices of its own, directly under the user
manager beside `app.slice`, and some of those slices carry a new name each
time their daemon starts (for example `ide_ptys_daemon_<uuid>.slice`). Such
slices have the default weight of 100, so `agents.slice` never reaches
them and the desktop loses the backstop.

A unit file or drop-in cannot fix this. A name that changes needs a
pattern, and systemd drop-ins only match prefixes that end at a dash
(`foo-.slice.d/`). These names have underscores, so they are not nested.
Instead, `loadgate slices watch` runs as the small user unit
`loadgate-slices.service`, which `loadgate slices install` writes and
enables.

- Every 3 seconds it lists the slices in the user manager's cgroup
  directory. For each one matching a pattern in `[agent_slices]`, it runs
  `systemctl --user set-property --runtime NAME CPUWeight=N` when the
  weight differs.
- A new slice gets the weight within one round.
- The properties are runtime ones, so no drop-in is left behind for each
  daemon id. The watcher starts at login and applies them again then.

The shared limit is optional, and unset by default. It caps all matching
slices together at `max_cores`. Sibling slices cannot share one
`CPUQuota`: each slice's quota counts only for that slice. `AllowedCPUs`
would be shared, but it needs the cpuset controller delegated to the user
manager, which takes root. A common parent slice would need the program
that creates the slices to name them under it.

So the watcher is a small controller. Each round it does the following:

1. It reads each matching slice's CPU use since the last round
   (`cpu.stat`) and smooths it: the new reading counts for a third, the
   earlier smoothed rate for the rest.
2. It splits `max_cores` across the slices: each gets its smoothed use plus
   half again and one core, and the rest is spread over the busy ones.
3. It sets a share as a runtime `CPUQuota` only when it differs from the
   current quota by at least one core, or a tenth of the quota when that is
   larger. Without this step and the smoothing, the quotas of two busy
   slices moved by several cores almost every round, with a `systemctl`
   call each time.

The controller keeps these guarantees:

- The shares never add up to more than `max_cores`.
- Every slice keeps `min_cores` (default 1), so no agent session stalls. If
  the slices cannot all have that much, they split the limit evenly.
- A slice that matches an entry in `slice_max_cores` never gets more than
  that entry.
- A slice seen for the first time gets a fair share at once.
- Decreases are applied before increases. A slice with no quota, or one
  above its ceiling, is always set. A decrease smaller than the step is
  made anyway, largest first, when an increase would otherwise take the
  sum over the limit. Increases smaller than the step are made too, largest
  first, while a whole core of the limit would otherwise stay unused, as
  after the limit is raised.
- When the watcher stops, the last quotas stay in force, and they still
  add up to no more than the limit. A slice created while it is stopped
  has no quota until it runs again (`Restart=always`).

### Away from the desktop

`[agent_slices.away]` gives the shared limit a second, higher value for the
time nobody is at the desktop. It is off unless the table is there.

- `idle_command` prints how many milliseconds ago the keyboard or mouse was
  last used, as the last word of its output. Once that reaches
  `idle_minutes`, each of `in_use_commands` is asked whether something shows
  that a person is there all the same (a film, a game, a call): exit status
  0 means yes, 1 means no.
- Only when the idle time is long enough and every command says no does
  the limit become `away.max_cores`.
- Whatever cannot be told counts as somebody being there: a command that
  fails, prints something else, or takes longer than `command_seconds`, and
  a check that stopped running.
- While the higher limit is in force the idle time is read every
  `check_seconds`, on a thread of its own. Input wakes the controller, which
  lowers the quotas in that same round. The in-use commands run every 10 s
  then.
- `max_cores` stays the limit everything else is measured against. A
  reservation is admitted against it, so one made while nobody is there
  still fits when the limit drops, and it keeps exactly its cores through
  both changes. `slice_max_cores` and the memory limit of the builds slice
  do not change either.

The commands are configuration because every desktop answers differently.
logind's `IdleHint` is not enough by itself: a desktop that never blanks
its screen may never set it. On GNOME, the compositor has the idle time of
the real session, and private displays that agents use do not count in it:

```toml
[agent_slices.away]
max_cores    = 15
idle_minutes = 10
idle_command = "busctl --user call org.gnome.Mutter.IdleMonitor /org/gnome/Mutter/IdleMonitor/Core org.gnome.Mutter.IdleMonitor GetIdletime"
in_use_commands = ["$HOME/.config/loadgate/desktop-in-use.sh"]
```

`docs/examples/desktop-in-use.sh` is such an in-use command for PipeWire or
PulseAudio and Steam. It has options for programs that hold a sound stream
open without playing, and for a wallpaper that asks for the screen to stay
on.

`slices status` shows the limit in force and the reason; the watcher logs
each change.

`loadgate slices` (or `slices status --json`) shows the matching slices
with their weight and quota, and the reservation in force. `loadgate
slices apply` sets the weights once.

## Reserved runs

A timed run, such as a game benchmark, cannot be measured inside the
shared limit: its slice's quota follows its use and that of the others, so
it changes during the run. `loadgate reserve --cores N [--minutes M]
[--json] -- COMMAND` gives one run a fixed share of the limit.

The command runs in the slice `<reserve_slice_prefix>_<pid>.slice`
(default prefix `loadgate_reserve`). The watcher scans slices with that
prefix whatever the patterns say. While the reservation is live it holds
that slice at exactly N cores and shares only `max_cores - N` among the
others with the usual controller, so the sum never goes above
`max_cores`. The reserved slice keeps the default CPU weight of 100: a
quota is only a ceiling, and the low agent weight would let other desktop
work take the cores the run was given.

With the builds slice on, the reserved run's slice lies inside it, as
`builds-<reserve_slice_prefix>_<pid>.slice` (systemd puts `a-b.slice`
under `a.slice`), and all other builds run beside it in
`builds-work.slice`. A cgroup sits in one place in the tree, so this is
the one arrangement in which the run has cores of its own and still counts
under the one memory limit for all builds. It works because the outer
slice has only the memory limit and a weight: a quota there would be
shared by the run and the builds, so the watcher gives each slice inside
it its own part of `max_cores` and takes off a quota an older version left
on the outer one. While the reservation is live, the outer slice has the
default weight and the run's slice weight 10000 inside it, so the builds
beside it cannot take its cores either; after it the outer slice goes back
to the low weight. The builds keep at least `builds.min_cores` (default 2)
beside a reservation, and that much is kept free even when no build runs
yet. The free-memory check runs before the reservation is made, so a run
waiting for memory holds no cores.

Until 2026-12-29 the reservation was for the builds slice as a whole. Every
other build then ran inside the reserved cores: the builds of all agents
were squeezed into them, and the measured run had to share them.

The two processes share three files in `<state dir>/reserve/`:

- `reservation.json`, written by `loadgate reserve`: id, process, slice,
  cores, deadline and command.
- `lock`. `loadgate reserve` holds an open-file-description lock on it
  (`F_OFD_SETLK`) while the reservation lasts. The kernel drops the lock
  when that process dies, however it dies. A reservation is live only
  while the lock is held and the deadline is ahead, and only one can be
  live. The watcher looks at the lock with `F_OFD_GETLK` and never takes
  it, so it cannot turn a new reservation away.
- `watcher.json`, written by the watcher every round: its process, the
  time, its interval, the id of the reservation it has put in force, and
  the last reservation it ended, with the reason.

`loadgate reserve` works as follows:

1. It checks the request against `reserve_max_cores` (default two thirds
   of `max_cores`) and `reserve_max_minutes` (default 15). It refuses
   without a shared limit or without a fresh watcher heartbeat. An older
   watcher writes none.
2. It takes the lock, or names the reservation already running. It
   counts the other slices and refuses when they could not each keep
   `min_cores`, and the builds `builds.min_cores`, beside N cores.
3. It writes the reservation and waits for the watcher. In its next round
   the watcher lowers the others, decreases first, and then sets the
   reserved slice to N. `set-property` works before the slice exists.
   The watcher then reads the quotas back, and acknowledges the
   reservation only if the others add up to no more than `max_cores - N`
   and the reserved slice reads N.
4. It starts the command as its child,
   `systemd-run --user --scope --slice=<slice> -- COMMAND`. The child
   inherits the terminal, environment, display and working directory.
   Signals a process sends to `loadgate reserve` are passed on. Signals
   from the terminal (Ctrl-C, hangup) already reach the command. The exit
   status is the command's, or 128 plus the signal that killed it.
5. Five times a second it checks for an end: the time limit, the command
   ending, a hangup (the terminal closed), the watcher ending the
   reservation, or a heartbeat older than three intervals and five
   seconds (the watcher stopped). It also reads the slice's `cpu.max`. A
   quota other than N, seen twice in a row while the reservation is live,
   marks the measurement as not counting.
6. At an end it records the slice's `cpu.stat`, removes the reservation and
   drops the lock. A command still running goes on as an ordinary member
   of the shared limit. When the command exits, an empty slice is stopped
   and its runtime drop-ins removed (`systemctl --user stop` and
   `revert`). The watcher does the same for an empty reserved-run slice
   that is not live, for example after `loadgate reserve` was killed.

If `loadgate reserve` is killed, the lock goes with it. The watcher's
next round finds the reservation dead, removes the file and shares the
limit as usual; the command keeps running at a normal share. If the
watcher is restarted during a reservation, the new process reads the
file and the lock and keeps the reservation. If the watcher stays away,
the quotas stay as they were, still adding up to no more than the limit,
and the reservation ends. If a new agent slice appears and the others
can no longer keep `min_cores`, the watcher ends the reservation and
says why. It writes that reason before it changes any quota.

The closing report goes to stderr; `--json` makes it one JSON object. It
covers the reserved time and the rest of the run separately. For each, it
gives the share of the slice's 100 ms CPU periods in which it was
throttled (`nr_throttled / nr_periods`), the throttled time, and the
average cores used. It also says whether the share stayed fixed. A run
throttled at its fixed quota is still comparable with other runs at that
quota; one whose quota moved is not.

Exit status: the command's own; 2 for bad arguments or configuration; 75
when the reservation cannot be made now (another one is running, no room,
or no watcher), so the command did not run; 126 when the command could not
be started.

Checked on 2026-12-28 with a second watcher on its own configuration and
state directory (`LOADGATE_CONFIG`, `LOADGATE_STATE_DIR`). It ran with a
3-core limit, `min_cores` 0.5 and two scratch slices each running one
busy loop. A sampler read the summed `cpu.max` twice a second, and the sum
never went above the limit. The cases checked:

- A whole run, and a run throttled at its quota (60 of 62 periods).
- The time limit running out while the command went on.
- A second reservation turned away, with exit status 75.
- No room for the others, with exit status 75.
- Limits from the configuration exceeded, with exit status 2.
- A signal passed on to the command (exit status 143), and Ctrl-C on a
  pseudo-terminal (exit status 130).
- A closed terminal while the command ignored the hangup.
- `loadgate reserve` killed with SIGKILL.
- The watcher restarted mid-reservation: the reservation held, and the
  report said the measurement counts.
- The watcher stopped for good.
- A new slice appearing that left no room for `min_cores`.
- The environment, display and working directory reaching the command.

## Builds slice

Requirement (owner, 2026-12-29): all builds together may use at most a
fixed amount of memory, so one build can no longer fill the machine and get
the agents' servers killed. On 2026-12-29 a build used all 64 GB of the
desktop and the out-of-memory handler killed the OpenCode server. The slice
limits are on the builds, never on the agent slices: a limit there would
throttle or kill the agents' own servers along with the builds.

The `[builds]` table switches it on (`memory_max_gb` set). Then:

- **Which commands.** A command is a build when one of its segments has a
  signature from the `build` list in `src/seeds.toml` (`cargo build`,
  `cargo test`, `dotnet build`, `msbuild`, `./gradlew`, `make`, `cmake`, and
  so on), or a longer signature beginning with one, or one listed in
  `builds.signatures`. Segments sent elsewhere (the offload command, `ssh`)
  or run through `loadgate` itself do not count.
- **Where it runs.** The meter starts the build with
  `systemd-run --user --scope --slice=<builds>-work.slice --unit=loadgate-build-<pid>-<time>.scope`.
  Build servers the build starts (VBCSCompiler, MSBuild nodes, Gradle and
  Kotlin daemons) are children of that scope and stay in the slice after
  the command ends, under the same limit. A server already running
  elsewhere is not moved.
- **The slice.** `MemoryMax` (`memory_max_gb`) is the only memory limit
  and the hard one for all builds together. Near it the kernel first
  reclaims page cache; past it the OOM killer acts inside the slice only,
  and systemd stops the scope it hit. There is no `MemoryHigh`, and the
  slice is set to `MemoryHigh=infinity` so an older value is taken off
  (owner decision, 2026-12-29: a build that crawls for hours is worse than
  one stopped with a clear message). Measured on a Linux desktop: with a
  `MemoryHigh` below `MemoryMax`, a build of anonymous memory that cannot be
  swapped stalls at `MemoryHigh` under heavy pressure and never reaches
  `MemoryMax`. `memory_high_gb` in an older configuration is accepted and
  ignored. `MemorySwapMax` (`swap_max_gb`) keeps builds from filling swap.
  The meter sets the limits with `systemctl --user set-property
  --runtime` before a build when the slice does not show them, and the
  slice watcher puts them back while the slice runs. The watcher also keeps
  the low CPU weight on it. The builds themselves run in a slice inside it,
  `builds-work.slice` for `builds.slice`, which gets a share of
  `agent_slices.max_cores` like an agent slice and at least
  `builds.min_cores`, so moving builds there does not take them out of the
  CPU limit; a reserved run has a second slice beside it (see "Reserved
  runs"). A `slice_max_cores` entry for builds names the inner slice. When
  the inner slice does not exist yet, the meter starts it empty
  (`systemctl --user start`), so the watcher sees it at once.
- **Checking the limit took effect.** systemd accepts `MemoryMax` even
  when the user manager has no memory controller (it is not listed in
  `cgroup.controllers` of the user manager's cgroup, because it was not
  delegated). Then the slice has no `memory.max` file and nothing limits
  the builds. So the meter and the watcher read `memory.max` back after
  setting it. When it is missing or shows another value, the meter says
  `running this build outside the builds slice: the builds slice has no
  memory limit` and runs the build as before, and the watcher logs the
  change as failed. To fix it, delegate the memory controller to the user
  manager (systemd does by default; check
  `cat /sys/fs/cgroup/user.slice/user-$UID.slice/user@$UID.service/cgroup.controllers`).
- **The slice must be its own.** `builds.slice` may not match any of
  `agent_slices.patterns`: the limit would then hold the agents' own
  servers, and the watcher would treat builds there as already placed. The
  configuration is refused with a message naming the pattern.
- **When the limit stops a build.** The scope runs without `--collect`, so
  a scope the kernel stopped for memory stays as a failed unit with result
  `oom-kill`. While the build runs, the meter samples the scope's
  `memory.events`; when the build's process has ended by a signal, it also
  reads the unit's result (waiting up to 2 s for systemd to settle) and
  then resets the failed unit. Either way, when the memory limit stopped
  the build it prints that the build was stopped at the builds slice's
  limit, shared by all builds on the machine, and names the offload
  command. The exit status stays the command's (143 when systemd stopped
  the scope).
- **Capped and reserved runs.** `loadgate capped` and `loadgate reserve`
  are what agents use for their heaviest jobs, builds or not, so with the
  builds slice on, every command they run counts as a build: same memory
  check, and its scope runs in the builds slice. `loadgate capped` keeps
  its CPU quota and `nice 19` on the scope, and stays the command's parent
  instead of replacing itself, so it can report the memory limit. `loadgate
  reserve` runs its command in a slice of its own inside the builds slice
  (see "Reserved runs"). The meter does not wrap `loadgate capped` or `loadgate reserve` again.
- **Before it starts.** The meter reads `MemAvailable` from
  `/proc/meminfo` and `some avg10` from `/proc/pressure/memory`. It starts
  the build at once with at least `start_free_gb` available and pressure at
  most `pressure_limit`. Otherwise it prints that it is waiting, with the
  free memory, checks every `check_seconds` for up to `wait_seconds`, then
  starts it, unless less than `refuse_free_gb` is available: then it
  refuses with exit code 75 and a message naming the free memory and the
  offload command. `LOADGATE=local` in front of the build skips the check,
  not the slice and not the shared limit (see "Shared memory limit"). Unknown memory starts the build.
- **Failing open.** The meter passes the scope a pipe;
  `loadgate scope-started FD -- SHELL -c COMMAND` (internal) writes one
  byte to it inside the scope and then becomes the shell, so the process id,
  signals and exit status stay the command's. Without that byte, the scope
  was not made and the build runs as before, with a one-line note on
  stderr. `systemd-run` gets `--expand-environment=no`: systemd 254 and
  later would otherwise expand `$VAR` in the command text before the shell
  sees it. An older systemd rejects the option, and its builds run outside
  the slice. A command that already runs inside the builds slice is not
  wrapped again.
- **Peak memory.** Every run records `max_rss`, the largest resident
  memory of one of its processes (`getrusage`). A build in the slice also
  records `memory_peak`, the scope's `memory.peak` sampled every 250 ms
  while it lives. The ledger keeps the larger of the two per run and shows
  the largest of the kept runs as `PEAK MEM`.
- **Every harness.** Claude Code reaches the meter through its shell prefix
  (`loadgate shell`). Codex, OpenCode, Gemini CLI and Antigravity reach it
  through `loadgate metered`, which their before-tool hooks rewrite
  commands into; that rewrite runs in record-only mode too, so no deny hook
  has to be on.
- **Other systems.** The machine-specific parts (free memory, pressure,
  the slice, the scope) sit behind the `Host` trait in
  `src/slices/builds.rs`. Linux implements it; on other systems there is no
  host and builds run as before. On Linux without a systemd user manager
  only the free-memory check applies.

- **Builds the meter does not see.** Most game-project builds start
  inside a script (`chk.sh`, then `flock`, `bash -c`, `cargo`), so the
  command the meter sees names only the script. Build servers are started
  before the slice existed or by programs outside the meter. For these,
  the slice watcher runs a mover on a thread of its own every
  `move_every_seconds` (0.5 s). It lists the processes in the agent slices
  (the `[agent_slices]` patterns, not reserved-run slices) from their
  `cgroup.procs`. A process is a build process when its kernel name
  (`comm`, the executable or script name cut to 15 bytes) and, for entries
  with a second word, one of its arguments match `builds.processes`
  (`cargo`, `rustc`, compilers and linkers, `dotnet build`,
  `dotnet MSBuild.dll`, `dotnet VBCSCompiler.dll`, `java ...GradleDaemon`,
  and so on). The mover moves every process in an agent slice that is a
  build process or runs under one. The processes above the topmost build
  process (the agent, its shell, the script, `flock`) stay where they are.
  A process with a `builds.never_move` program at or above it is never
  moved: language servers (`rust-analyzer`, so its `cargo check` stays
  with it), editors, Godot, Steam and terminals. Programs outside the agent
  slices are never looked at; the owner's own programs run in `app.slice`
  and `session.slice`. Each group moves into a new scope
  `loadgate-moved-<pid>-<time>.scope` in the builds slice through systemd's
  `StartTransientUnit` with a `PIDs` property, so systemd makes the move
  and owns the scope. A group refused because a process ended meanwhile is
  tried again with the live ones. `loadgate slices status` lists the groups
  it would move now. A process's name and parent are read from
  `/proc/PID/stat` every round while it is under 5 s old, since a new
  process usually execs its program a moment after it starts, and every
  5 s after that. A process that execs into a build later is caught within
  5 s; exec has freed what it used before. On the workstation, with about
  550 processes in the agent slices, the mover costs about 16 ms of CPU per
  second (32 ms when every process is read every round).
- **What a move does not catch.** cgroup v2 does not move memory with a
  process: pages a process used before its move stay charged to the group
  it came from until they are freed. So the builds slice's limit misses
  what a build used before the mover reached it. A cargo build is caught
  well: cargo itself is small, and the compilers and linkers it starts
  after the move are born in the builds slice. A process caught while
  growing leaves up to one round of its growth behind. On a test VM, a
  process growing at about 1 GB/s left 28 to 604 MB behind (10 runs). A
  build server that is already large when moved (a VBCSCompiler or
  Gradle daemon running for hours) leaves all its memory behind, and only
  what it grows afterwards counts. A build the mover stops at the limit is
  stopped like any scope in the slice, but nobody waits for it, so no
  message is printed: the agent sees the build's processes end (SIGTERM).
- **Why not catch builds at exec.** Putting `cargo`, `dotnet` and the
  like first on `PATH` would catch builds inside scripts before they use
  any memory. But Claude Code sources its shell snapshot before each
  command, which sets `PATH` again. That would mean rewriting the command
  text, and it would still miss absolute paths, `./gradlew` and build
  servers that are already running. The kernel's exec notifications
  (proc connector, fanotify) need privileges a user service does not have.
  The mover covers all of these at the cost of what one round of growth
  leaves behind.

Not covered: build processes outside the agent slices (an editor or
terminal the owner started) stay where they are.

## Shared memory limit

Requirement (owner, 2027-01-01): all agents together, builds included, stay
under one amount of memory, a smaller one while the desktop is used and the
smallest while a game runs. On that day a desktop of 64 GB ran out of memory
during a game: agent sessions and their files in /tmp held 16 GB, a build
in a script added more, and the out-of-memory guard ended 183 helper
windows of the game launcher before it ended the build.

`[agent_memory]` switches it on. It needs `[builds]` and agent slice
patterns. Then, every round, the slice watcher (`src/slices/shared.rs`):

- **Picks the limit.** `game_max_gb` while `game_command` exits 0,
  `away_max_gb` while `[agent_slices.away]` says nobody is there, `max_gb`
  otherwise. An answer that cannot be had counts as a game. The heartbeat
  carries the limit to jobs about to start; without a running watcher they
  use the lowest.
- **Measures what is held.** For each slice `anon + shmem + kernel -
  slab_reclaimable` from `memory.stat`. Files in a tmpfs such as /tmp are
  `shmem` of the group that wrote them, also after the session has ended.
  Page cache does not count: the kernel drops it when needed.
- **Limits the jobs only.** The slices are siblings with changing names, so
  no kernel limit spans them, and a limit on a session slice would end or
  stall the sessions. The builds slice gets what the sessions leave as
  `MemoryMax`, at most `builds.memory_max_gb` and at least 1 % of the limit.
  Sessions and /tmp files alone above the limit therefore end nothing; they
  only keep jobs from starting.
- **Lets running jobs finish.** When the limit drops, jobs that use the
  processor keep the one they started under until they have been quiet for
  30 s. The builds slice is never set below what its jobs hold. So for a
  while the total can be above the new limit; the guard below is for that.
- **Marks the processes.** `oom_score_adj` is raised to `job_oom_score`
  (1000) in the builds slice and `session_oom_score` (400) in the agent
  slices. The kernel, earlyoom and similar guards go by the score it leads
  to, so jobs go first, then sessions, and only then what the person at the
  desktop started. Raising needs no privileges. A guard that adds points by
  program name (`earlyoom --prefer`, `--avoid`) can undo this order: give it
  only names it must never end (`--ignore`).

**Starting a job.** Besides the check of free memory (see "Builds slice"), a
job needs `job_start_gb` of room under the limit. It waits up to
`builds.wait_seconds` and is then refused with exit code 75 and a message
with the amounts and the offload command. It is never started all the same,
also not with `LOADGATE=local`. A job started by a script is checked when
it starts, through the stand-ins (`offload.stand_ins`, see "Offload"), which
the meter puts in the `PATH` with `[agent_memory]` on, whatever
`offload.mode` says. What has no stand-in, or is started by its full path
in a script, is still moved into the builds slice and limited there.

`loadgate slices status` shows the limit, its reason, what is held and what
is left. Without the table everything works as before; the watcher then puts
`builds.memory_max_gb` back by itself. The raised scores stay until a
process ends.

What was looked at first: systemd-oomd ends whole groups by memory pressure
and would take sessions; nohang can match groups but replaces the guard a
distribution ships; earlyoom only knows names. Scores work with all three.

`tests/memory-limit-proof.sh` proves it on a real systemd with made-up
sessions and a made-up hog. Run it on a test machine or in a container.

## Offload

A heavy test or lint run does not belong on the machine somebody works at
when a server can run it from a copy of the working tree. loadgate refuses
it here and names the command that runs it there. It does not send it by
itself: the agent sees where its job runs, and a job that cannot run there
is reported and not started here in secret.

It is off by default. `mode = "record"` writes down what would have been
refused and runs every command here as before. `mode = "refuse"` refuses.
loadgate knows nothing about the servers; `command` is what an agent is told
to put in front of its words.

### Where a check is seen

An agent starts most checks from scripts, loops and variables, so the text
of its command does not say what will run. loadgate looks at a program when
it starts, with its final words:

- **Stand-ins.** For each name in `stand_ins` (default none) the state
  directory holds a link, `stand-ins/cargo` for example, that leads to
  loadgate. The meter puts that directory first in the PATH of the agent's
  command, so the links are found by its scripts too, and by nobody else: the
  user's terminals, services and CI do not have that PATH. A stand-in started
  outside a running agent command (a build tool kept its path) is the real
  program at once.
- **New shells.** A user's startup files often put a directory in front of
  the PATH again, before the stand-ins. Shells that an agent's command starts
  therefore read loadgate's files in the state directory (`shells/`, through
  `ZDOTDIR` and `BASH_ENV`). These read the user's files first and then put
  the stand-ins in front. The user's files are not changed, and a shell
  outside a running agent command gets its own settings back.
- **In front.** A listed program that the command text calls by its path
  (`.venv/bin/pytest`) gets `loadgate offload run -- ` in front of it, and
  so does a Python interpreter running a listed module
  (`python3 -m unittest`), by path or by name. There is no stand-in for
  `python3`: a build tool that follows the link to its end would take
  loadgate for the interpreter. One called inside a script or in `$(...)` is
  not seen; the limits of the builds slice still hold for it. In
  a command that changes the PATH itself, for example by activating a virtual
  environment, programs called by name are treated the same way.
- **Runners.** `uv run`, `uvx`, `npx`, `npm exec` and their like count as the
  tool they run. Name them in `stand_ins` to see them in scripts as well.

A program that is not a listed check, or not in a git working tree, is replaced by the real program at once: the next one of that
name in PATH. The same happens after any error on the way. When loadgate is
gone, the links lead nowhere and the shell's search passes them over. Taking
the names out of `stand_ins` turns all of it off, for running commands too.
The cost is about 3 ms per start of such a program and under 1 ms per command.

### What is decided

The first line that fits decides:

1. The agent named a reason of the settings, and it still holds:
   `LOADGATE_HERE=display cargo test`. It runs here. Of the heavy ones only
   one runs at a time; the next waits for up to `game_wait_seconds`.
2. The command has such a reason by itself: it is one of the reason's
   `commands`, or has one of its `words`. It runs here.
3. It is not expected to be heavy. An entry of `heavy` in the settings
   makes a whole suite heavy from its first start and whatever it cost
   before: `cargo test`, not `cargo test one_name`; with ` *` at its end it
   does so for any words (`blender *`). A kind on the repository's `light` list
   is never heavy. For the rest `min_cpu_seconds` decides against the median of the
   last five runs with the same words in this repository. Runs of the same
   kind do not count, since `cargo test` is a single test as well as a whole
   suite. Words that never ran here run here once, unless the repository's
   `heavy` list names their kind; the compiled-in list does not count.
4. A git hook started it: it runs here, so that a commit or a push does not
   fail for where its checks run.
5. It is heavy and not in a git working tree: it is refused, since a server
   gets its files from one. Without a `heavy` list nothing outside a tree is
   looked at.
6. The repository has no `marker` file, so no server knows how to run it. It
   runs here with a line that names the missing file, and is refused from the
   day in `marker_needed_from`.
7. Something ties it to this machine: a word of `never_words` (options that
   write files wanted here or change sources), a path out of the working tree,
   a file git ignores, a variable of the agent's command with such a path or a
   name that looks like a secret, or an untracked file that looks like one
   (`secret_files`). It runs here while a reason with `for_files` holds.
8. It is refused with exit code 75.

The refusal says why the command is heavy, gives the exact command for a
server with its directory and variables, says to wait or to stop but never to
start it here in another way, and lists the reasons that hold today.
`LOADGATE=local` changes nothing. Every decision goes to `offload.log` in the
state directory with its reason, and with what the command cost if it ran. A
command with a refused part teaches the ledger nothing.

### Reasons

Each `[[offload.reasons]]` is one exception the user grants: a name, a text,
and if wanted the last day it holds. loadgate has none of its own. An agent
names one in front of a command; a name that is unknown or over is refused.

A reason with `waits_for_game` is for jobs that need the graphics card or a
display. While `agent_memory.game_command` says that a game runs, such a job
waits, whatever memory is free, and says so. It starts when the game has
ended, or is refused after `game_wait_seconds`. When the text of an agent's
command names such a reason, the whole command waits, so a program loadgate
has no stand-in for waits too. A graphics program that a script starts is
seen only when it is in `stand_ins` or the reason was named.

A repository says what its checks need in an `[offload]` table of its
`.loadgate.toml`:

```toml
[offload]
prefix = "tools/on-the-pool"            # in front of the words there; a path counts from the top of the tree
commands = ["tools/check-format"]       # more check commands, as signatures
never_words = ["--nocapture"]           # more words that keep a check here
variables = ["RUST_TEST_THREADS"]       # go along although they are local_variables
program_directories = [".venv/bin"]     # programs the other host has by name, after the prefix
```

`loadgate offload [report]` lists what belongs on a server, marks the picks
that turned out to be light, and counts why the others stayed. `loadgate
offload replay` decides again for the commands in `runs.log`, from their text
and today's settings; use it to see what a changed setting would do. It does
not see into scripts.

## Configuration

`~/.config/loadgate/config.toml`:

```toml
load_threshold     = 24          # 1-minute load average; deny heavy commands at or above this
heavy_cpu_seconds  = 120
heavy_cores        = 3
saturate_cores     = 12          # default: 0.75 × cores; advisory only, never a deny by itself
offload_command    = "vapula run --"   # omit to suggest only `loadgate capped`
capped_cores       = 4

[agent_slices]                   # see "Agent slices"; no patterns: nothing is matched
patterns   = ["agents.slice", "ide_agents.slice", "ide_ptys_daemon_*.slice"]
cpu_weight = 20                  # default 20
# max_cores = 12                 # one limit for all matching slices together; unset: none
min_cores  = 1                   # each slice keeps at least this under the limit

# reserve_max_cores = 8          # most one `loadgate reserve` may take; default two thirds of max_cores
reserve_max_minutes = 15         # longest reservation; the command then goes on at a normal share
reserve_slice_prefix = "loadgate_reserve"   # reserved runs get <prefix>_<pid>.slice; underscores, no dashes

[agent_slices.slice_max_cores]   # optional ceilings inside the shared limit
"agents.slice" = 8

# [agent_slices.away]            # see "Away from the desktop"; no table: off
# max_cores       = 15           # the shared limit while nobody is there
# idle_minutes    = 10
# idle_command    = "..."        # prints milliseconds since the last input; needed
# in_use_commands = []           # each exits 0: somebody is there, 1: not
# check_seconds   = 1            # how often input is looked for while away
# command_seconds = 2            # longest one command may take

[builds]                         # see "Builds slice"; no memory_max_gb: off
slice          = "builds.slice"  # letters, digits and underscores, then .slice
# memory_max_gb  = 30            # MemoryMax for all builds together (GB = 1024^3 bytes)
# swap_max_gb    = 2             # MemorySwapMax; unset: no limit
start_free_gb  = 16              # start at once with this much available
refuse_free_gb = 8               # after waiting, refuse below this (exit 75)
pressure_limit = 10              # wait while memory pressure (some avg10, %) is above this
wait_seconds   = 60              # longest wait before starting or refusing
check_seconds  = 5
signatures     = []              # build signatures besides the compiled-in list
move_running   = true            # the watcher moves build processes from agent slices
move_every_seconds = 0.5         # how often it looks
min_cores      = 2               # cores builds keep, also beside a reserved run
processes      = ["cargo", "rustc", "dotnet build", "dotnet MSBuild.dll", "..."]  # default: config.rs DEFAULT_PROCESSES
never_move     = ["rust-analyzer", "godot", "steam", "..."]                       # default: config.rs DEFAULT_NEVER_MOVE

[agent_memory]                   # see "Shared memory limit"; no table: off
max_gb         = 26              # agent slices and builds together, desktop in use; needed
# game_max_gb    = 20            # while a game runs; unset: max_gb
# away_max_gb    = 30            # while nobody is there ([agent_slices.away]); unset: max_gb
# game_command   = "..."         # exits 0 while a game runs, 1 while none does
game_check_seconds = 3
job_start_gb   = 4               # a job starts only with this much left
job_oom_score  = 1000            # oom_score_adj of jobs and of sessions, only raised
session_oom_score = 400

[offload]                        # see "Offload"
mode           = "off"           # or "record", or "refuse"
# command        = "pool run --"  # runs a command on a server; unset: offload_command
# marker         = "pool.toml"   # a repository with this file can run on a server; needed
# marker_needed_from = "2027-01-31"  # from this day one without it is refused; unset: never
min_cpu_seconds = 120
heavy          = []              # heavy from the first start: ["cargo test", "blender *"]
game_wait_seconds = 600          # how long a job that needs the screen waits for a game to end
stand_ins      = []              # program names to watch in scripts too: ["cargo", "flock", "pytest"]
commands       = ["cargo test", "cargo fmt --check", "pytest", "..."]     # these lists: defaults in config.rs
never_words    = ["--fix", "--ignored", "..."]
secret_files   = [".env", "*.pem", "*secret*", "..."]
local_variables = ["PATH", "CARGO_TARGET_DIR", "..."]
program_directories = ["/usr/bin", "~/.cargo/bin", "..."]

[[offload.reasons]]              # why a heavy command may run here; default: none
name           = "display"       # LOADGATE_HERE=display
text           = "it needs the graphics card or a display"
waits_for_game = true            # not while a game runs ([agent_memory] game_command)
words          = ["gpu", "bench"]  # in a listed command: has the reason without naming it
commands       = ["my-viewer"]   # so do these commands

[[offload.reasons]]
name           = "missing"
text           = "the servers lack a program or file it needs"
until          = "2027-01-31"    # the last day it holds
for_files      = true            # also for what loadgate finds tied to this machine
```

Hook registration in `~/.claude/settings.json` (user level, so it applies
to every project and to subagents): `PreToolUse` with matcher `Bash`
running `loadgate hook pre`, and `PostToolUse` plus `PostToolUseFailure`
with matcher `Bash` running `loadgate hook post`. `loadgate install` prints
the JSON to add; it does not edit the settings file itself.

## The seam with Vapula

The whole interface is the `offload_command` string and three exit codes
that `vapula run` reserves for "the infrastructure failed, not your
command" (defined in the Vapula spec). loadgate does not call Vapula, read
its token, or know its hosts.

## Other harnesses

Researched 2026-11-13 on this machine: Codex CLI 0.167.2, OpenCode 2.2.7,
Antigravity CLI 1.5.8 (`agy`), Gemini CLI 0.64.0. All four can run a
program before each shell command, deny it with a reason the model reads,
and replace the command text. None has a shell-prefix setting like Claude
Code's, so the meter works differently: the before-hook rewrites the
command to `loadgate metered [--session ID] '<command>'`, which runs it in
a shell, measures it and appends to `runs.log` exactly as the Claude
wrapper does. The gate decision, ledger, seeds and messages are shared.

`loadgate hook pre --harness NAME --meter [--record-only]` reads the
harness's event and prints its answer in that harness's format:

| | Codex | Gemini CLI | Antigravity | OpenCode |
|---|---|---|---|---|
| Registered in | `~/.codex/hooks.json` | `~/.gemini/settings.json` | `~/.gemini/config/hooks.json` | `~/.config/opencode/plugin/loadgate.ts` |
| Before / after | `PreToolUse` / `PostToolUse` | `BeforeTool` / `AfterTool` | `PreToolUse` / `PostToolUse` | `tool.hook("execute.before" / "execute.after")` |
| Matcher | `Bash` | `run_shell_command` | `run_command` | tool `shell` (or `bash`) |
| Command in input | `tool_input.command` | `tool_input.command` | `toolCall.args.CommandLine` | `event.input.command` |
| Deny | Claude's `permissionDecision: deny` | `{"decision":"deny","reason"}` | `{"decision":"deny","reason"}` | plugin throws an `Error` |
| Rewrite | `permissionDecision: allow` + `updatedInput.command` | `hookSpecificOutput.tool_input.command` | `{"decision":"allow","overwrite":{"CommandLine"}}` | plugin assigns `event.input.command` |
| Advisory | `additionalContext` | not sent | not sent | not sent |

The OpenCode plugin is a thin shim: it sends `loadgate hook pre --harness
opencode` an event in Claude's shape and applies the reply.

In record-only mode the before-hook stays registered, since it is what
meters; it is passed `--record-only` and never denies. A command that
already starts with `loadgate` is not wrapped again. `loadgate metered`
runs the command with `$SHELL`; for Gemini CLI and Antigravity, which use
bash, the rewrite adds `--shell /bin/bash`.

Known limits and open points:

- The agent sees the rewritten command (Antigravity tells it a hook
  changed the arguments; Codex and OpenCode show it in the transcript).
- Codex and Antigravity accept a rewrite only beside an explicit "allow".
  Whether that also skips their own approval prompt for the command is not
  yet tested. If it does, metering by rewrite must stay off for sessions
  that rely on approval prompts.
- Codex skips a new hook until the owner trusts it in `/hooks`.
- The OpenCode plugin runs inside the `opencode serve` process, so it sees
  that process's environment, not the client's.
- A command the harness runs in the background is measured until the
  wrapper exits, like any other.

A harness sandbox may forbid writing to the state directory (Codex
`workspace-write` does). The meter then leaves the record in a spool
directory under the temporary directory (`loadgate-spool-<uid>-<hash of
the state directory>`, mode 0700), and the next fold, which runs from the
after-hook outside the sandbox, moves it into `runs.log`.

Status (2026-11-13), each checked with one real session running a metered
command and a seeded `cargo test` under load:

- OpenCode 2.2.7 (local model): metered under the OpenCode session id;
  denied, and the model quoted the reason.
- Codex 0.167.2 (`codex exec`, `workspace-write` sandbox): metered through
  the spool; denied as `Command blocked by PreToolUse hook: <reason>.
  Command: cargo test`. Codex runs the rewritten command with `zsh -lc`.
- Antigravity CLI 1.5.8 (`agy -p`): metered; the agent is told "A pre-tool
  hook changed the arguments of this tool call"; denied as `tool call
  denied by pre-tool hook: <reason>`.
- Gemini CLI 0.64.0: not tested. The CLI refuses to start on this account
  ("no longer supported ... migrate to the Antigravity suite"), so the
  adapter is unit-tested against the documented format only.

Does the "allow" that carries the rewrite weaken the harness's own
protections? Checked 2026-11-13 by running each harness headless with its
protections on, once with `LOADGATE_OFF=1` and once with the hooks active:

- Antigravity (`agy -p`, permissions on): the command needed the
  "command" permission and was auto-denied in both runs. The hook's allow
  does not grant the permission.
- Codex (`codex exec`, `approval_policy="on-request"`, `workspace-write`):
  a write outside the workspace failed with "Read-only file system" in
  both runs. The hook's allow does not lift the sandbox. Codex's
  interactive approval prompt cannot be raised in `codex exec`, so whether
  the allow skips that prompt is still unchecked.

`LOADGATE_OFF=1` in a harness's environment makes the before-hook do
nothing (no deny, no rewrite); it is the switch for comparisons like
these and for a session that must run without loadgate.

## Verified by experiment

Spike of 2026-11-13 (bead lg-dr6.3): Claude Code 2.1.325, headless
sessions (`claude -p --dangerously-skip-permissions --setting-sources
project`, Haiku 5.5) in a scratch directory with its own
`.claude/settings.json`, zsh as the shell.

| Question | Answer | Evidence |
|---|---|---|
| Is a `PreToolUse` deny honoured in bypass mode? | Yes. | Hook input had `"permission_mode":"bypassPermissions"`; the command `echo DENYME-ran > denied-proof.txt` was denied and the file was never created; the session result listed the call under `permission_denials`. |
| Is `tool_use_id` the same in `PreToolUse` and `PostToolUse`? | Yes, and in `PostToolUseFailure`. | Three calls, three matching ids in the two hook logs (for example `toolu_01J22WNov3ERDCwe1yzCFLFu` before and after `echo ADVISEME-one`). |
| What does the model see for a JSON deny? | A tool result with `is_error: true` and content `PreToolUse:Bash hook error: <permissionDecisionReason>`. | Tool result in the session stream. |
| Can an allowing hook attach context? | Yes: `{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","additionalContext":"…"}}`. The model sees `PreToolUse:Bash hook additional context: <text>`; the command's own output is unchanged. | The model quoted the line back; the tool result was the plain command output. |
| Which meter mechanism? | The `CLAUDE_CODE_SHELL_PREFIX` wrapper. | Below. |

Shell prefix checks, with zsh:

- **Does not loop on hooks.** Hook commands do go through the wrapper (one
  argument, the hook command), and ran normally when passed to
  `exec /bin/sh -c`.
- **Does not disturb stdio MCP start-up.** A test stdio server went through
  the wrapper, reported `connected`, and answered a tool call.
- **Exit status preserved.** `sh -c "exit 5"` gave the model `Exit code 5`
  and fired `PostToolUseFailure`.
- **`cd` preserved.** `mkdir -p sub && cd sub` then `pwd` in the next call
  printed `…/sub`. (A `cd` to a directory outside the session's working
  directories is reset by Claude Code itself, with or without the prefix.)
- **Same shell.** `ps -o args= -p $$` inside a call shows `/usr/bin/zsh -c
  source …snapshot-zsh…` both with and without the prefix, provided the
  wrapper runs the invocation with `zsh -c`.
- **CPU is measurable.** Three one-second busy loops in one call: the
  wrapper recorded 2.95 s user and 0.03 s system for children over 1.02 s
  of wall time; `PostToolUse` reported `duration_ms` 1149 for the same
  call.
- **Joinable.** The wrapper sees `CLAUDE_CODE_SESSION_ID`, equal to the
  hooks' `session_id`, and the command text inside the invocation. It does
  not see `tool_use_id`.
- **Background commands** pass through the wrapper and are recorded when
  they end (2.02 s wall for `sleep 2; echo bg-done`).
- **Settings `env` block works** for setting the prefix.

Hook input fields seen: `PostToolUse` carries `tool_response` (`stdout`,
`stderr`, `interrupted`) and `duration_ms`; `PostToolUseFailure` carries
`error` (for example `Exit code 3`), `is_interrupt` and `duration_ms`.
All three events carry `session_id`, `cwd`, `permission_mode`,
`tool_input.command` and `tool_use_id`.

## Build order

1. Backstop (`agents.slice`, wrapper). Independent; protects the desktop on
   day one.
2. Spike: bypass-mode deny, and the meter mechanism.
3. Meter and ledger, recording only. Run for a few days and read the ledger
   before any command is denied.
4. Gate, deny path, override, `loadgate capped`.
5. Seed file and per-repository `.loadgate.toml`.

Each step ends with a test the owner can run by hand. For the gate that is:
start a CPU burner that holds load above the threshold, run a seeded heavy
command in a Claude session, and see the one-line deny with the rewritten
command; stop the burner and see the same command allowed.

## Open questions for the owner

- Tune `load_threshold` after the recording-only period (build step 3).
- Should a denied command count against the agent in any report, or is the
  log enough?

## Repository

`/data/fast/Projects/Tech/AI/loadgate`, a git repository with a beads
workspace (epic lg-dr6).
