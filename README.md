# loadgate

Keeps heavy agent commands off a busy workstation. It sits in front of
Claude Code's Bash tool; when a command is known to be heavy and the machine
is already loaded, it refuses the command and tells the agent how to rerun
it elsewhere. It learns which commands are heavy by measuring them.

The design and its decisions are in [docs/design.md](docs/design.md).

Status: the backstop, the capped runner, the meter, the ledger and the gate
work. The gate acts only when its `PreToolUse` hook is registered.

## Build

Needs Rust and cargo (developed with 1.99).

```bash
cargo build --release
./target/release/loadgate --help
```

## Install

```bash
cargo install --path .
```

This puts `loadgate` in `~/.cargo/bin`.

## Test

```bash
cargo test
```

The full check for a change:

```bash
cargo test && cargo build --release && ./target/release/loadgate --help
```

## Commands

| Command | What it does |
|---|---|
| `loadgate hook pre [--harness NAME] [--meter] [--record-only]` | Before-command hook; NAME is claude (default), codex, gemini, antigravity or opencode |
| `loadgate metered [--session ID] COMMAND` | Run COMMAND and record its CPU use (what the other harnesses' hooks rewrite commands into) |
| `loadgate hook post` | `PostToolUse` hook for the Bash tool |
| `loadgate ledger` | Print measured command costs and their classes |
| `loadgate ledger forget SIGNATURE` | Remove a signature from the ledger |
| `loadgate ledger report [--since 24h] [--by signature\|project\|session] [--json]` | CPU used per group over a time window, from `runs.log` |
| `loadgate shell INVOCATION` | Meter one shell invocation; this is what `CLAUDE_CODE_SHELL_PREFIX` points at |
| `loadgate capped [--cores N] -- CMD` | Run CMD locally at low priority on a few cores |
| `loadgate reserve --cores N [--minutes M] [--json] -- CMD` | Run CMD with exactly N cores of the shared agent-slice limit, for timed runs |
| `loadgate offload [report\|replay] [--since 24h] [--json]` | Check commands that would have run on a free host (`[offload]`) |
| `loadgate install [--apply [--record-only]]` | Print, or make, the Claude Code settings changes |
| `loadgate install-backstop [--max-cores N] [--cpu-weight N] [--allowed-cpus LIST]` | Write the `agents.slice` unit and print the session wrapper |
| `loadgate slices [status\|apply\|watch\|install] [--json]` | Keep the low CPU weight, and an optional shared core limit, on agent slices of any name |

## Setting it up

```bash
cargo install --path .
loadgate install --apply --record-only   # measure only
loadgate install --apply                 # measure and deny
```

`--apply` creates the `loadgate-shell` link beside the binary and merges
the hooks and the shell prefix into `~/.claude/settings.json`. Everything
already in that file is kept, and the old file is saved beside it as
`settings.json.before-loadgate-<time>`. It is safe to repeat, and switching
between the two modes is the same command with or without `--record-only`.
Sessions that are already running pick the change up too.

`loadgate install` with no option changes nothing and prints the same
steps to do by hand, with a sample `config.toml`. The sections below
explain each part.

### Other harnesses

```bash
loadgate install --apply --record-only --harness opencode
loadgate install --apply --record-only --harness codex
loadgate install --apply --record-only --harness antigravity
loadgate install --apply --record-only --harness gemini
```

| Harness | File changed | State |
|---|---|---|
| OpenCode | `~/.config/opencode/plugin/loadgate.ts` (a plugin) | verified in real sessions |
| Codex | `~/.codex/hooks.json` | verified in a real session; new hooks must be trusted in Codex with `/hooks` |
| Antigravity | `~/.gemini/config/hooks.json` | verified in a real session |
| Gemini CLI | `~/.gemini/settings.json` | built from the documented format; not run live |

These harnesses have no shell-prefix setting, so their before-command hook
rewrites each command to `loadgate metered '<command>'`, which measures
it. The agent sees that rewritten command. Drop `--record-only` to also
deny heavy commands under load. `docs/design.md`, "Other harnesses", has
the formats and the open points.

To run one session without loadgate's before-hook (no deny, no rewrite),
start the harness with `LOADGATE_OFF=1` in its environment.

## Recording

Recording measures the CPU every Bash tool call uses and keeps a ledger of
what each kind of command costs. It denies nothing.

1. Install the binary and give it a second name. Claude Code's shell prefix
   setting holds the path of one executable, and the binary meters when it
   is started as `loadgate-shell`:

   ```bash
   cargo install --path .
   ln -s ~/.cargo/bin/loadgate ~/.cargo/bin/loadgate-shell
   ```

2. Add this to `~/.claude/settings.json` (merge it with what is there; use
   full paths, `~` is not expanded):

   ```json
   {
     "env": {
       "CLAUDE_CODE_SHELL_PREFIX": "/home/YOU/.cargo/bin/loadgate-shell"
     },
     "hooks": {
       "PostToolUse": [
         {"matcher": "Bash", "hooks": [{"type": "command", "command": "/home/YOU/.cargo/bin/loadgate hook post"}]}
       ],
       "PostToolUseFailure": [
         {"matcher": "Bash", "hooks": [{"type": "command", "command": "/home/YOU/.cargo/bin/loadgate hook post"}]}
       ]
     }
   }
   ```

   To try it in one project first, put the same block in that project's
   `.claude/settings.json`.

3. Start a new Claude Code session, let it run a few commands, then:

   ```bash
   loadgate ledger
   ```

   ```
   CLASS  FROM      P90 CPU s  CORES  RUNS  LAST CPU / WALL s  LAST RUN          SIGNATURE   REPOSITORY
   heavy  measured        140    7.0     1  140 / 20.0         2026-11-13 20:21  tools/burn  /home/you/project
   ```

How it works: Claude Code starts `loadgate-shell` in place of the shell for
each Bash tool call. It runs the call in your shell as before, measures CPU
and wall time, and appends one line to `runs.log`. Hook commands and MCP
servers pass through unmeasured. The post hook merges new lines into
`ledger.json`. Commands made only of trivial steps (`cd`, `ls`, `echo`,
`git status`, ...) are logged but get no ledger entry.

Files are in `~/.local/state/loadgate/` (or `$XDG_STATE_HOME/loadgate`, or
`$LOADGATE_STATE_DIR`): `runs.log` holds every measurement, `ledger.json`
the last 8 runs per signature. Entries not seen for 30 days are dropped.
Because the ledger keeps so few runs, it cannot say what used the CPU
yesterday; `loadgate ledger report` can. It sums every run started in the
window (default the last 24 hours) from `runs.log` and `runs.log.1`, by
signature, repository or session, most CPU first.

Measured cost on a 16-core machine at load 33: the wrapper adds about 1 ms
to a Bash call, and each hook takes 4 ms (median) to 8 ms (95th percentile).

If recording ever gets in the way, remove the `env` entry; nothing else
depends on it.

## The gate

The gate is the `PreToolUse` hook. Add it beside the recording hooks:

```json
"PreToolUse": [
  {"matcher": "Bash", "hooks": [{"type": "command", "command": "/home/YOU/.cargo/bin/loadgate hook pre"}]}
]
```

For each Bash tool call it looks the command up in the ledger:

| Ledger says | Machine | Result |
|---|---|---|
| unknown or light | any | allowed |
| heavy | not loaded | allowed |
| heavy | loaded | denied |
| saturating | not loaded | allowed, with a one-line note to the agent |
| saturating | loaded | denied |

"Loaded" means the 1-minute load average is at `load_threshold` (default
24), or twice that many tasks are runnable right now. Nothing is ever
denied on an idle machine.

A deny is one line that the agent reads as the tool's result:

```
loadgate: `dotnet test` used 8 cores for 11 min in its heaviest of 2 recorded runs and this machine is busy (load 31, limit 24). Rerun as: vapula run -- dotnet test tests/Foo (must run here? prefix with LOADGATE=local)
```

- With no `offload_command` configured, the suggestion is
  `loadgate capped -- ...`.
- A compound command is suggested as `... sh -c '<command>'`, because a
  prefix would only reach its first part.
- `LOADGATE=local dotnet test ...` is always allowed. Use it for work that
  needs the local display, GPU or devices.
- Commands that start with the offload command, `loadgate` or `ssh` are
  always allowed.
- If the hook cannot read its input, configuration, ledger or the load, it
  allows the command and prints nothing.

Denies, overrides and advisories are appended to `gate.log` in the state
directory, one JSON object per line.

Measured on a 16-core machine at load 32: the hook takes 4.0 ms (median)
and 5.8 ms (95th percentile) for an unknown command, and 4.3 ms and 6.5 ms
for a deny. A process that only starts and exits takes 3.2 ms and 5.1 ms
there. The budget is 15 ms at the 95th percentile.

## Seeds and per-repository rules

Four signatures are heavy before they have ever been measured: `dotnet
test`, `cargo test`, `godot --headless` and `pytest -n`. Once one of them
has 3 measured runs in a repository, the measurements decide.

A repository can set its own rules in `.loadgate.toml` at its root (the
main worktree's root, when worktrees are used):

```toml
# Heavy here until measured 3 times, like a seed.
heavy = ["tools/full-sweep"]
# Never denied here, whatever was measured.
light = ["cargo test"]
```

Each item is a signature as `loadgate ledger` prints it. Strongest first:
the `light` list, then 3 or more measured runs, then the `heavy` list and
the seeds, then fewer measured runs. A file that cannot be parsed is
ignored, and `loadgate ledger` run in that repository says so.

The `FROM` column of `loadgate ledger` shows which of these gave each
entry its class: `measured`, `seed` or `repository file`.

## The backstop

```bash
loadgate install-backstop
```

writes `~/.config/systemd/user/agents.slice` with `CPUWeight=20`, reloads
the systemd user manager, and prints a `claude` shell function to add to
your shell rc file. Sessions started through that function run inside the
slice. Under contention they yield CPU to the desktop; on an idle machine
they still get every core. The command edits no other file and needs no
root.

- `--cpu-weight N` sets another weight (1 to 10000; desktop applications
  have 100).
- `--allowed-cpus 0-11` also confines agent sessions to those cores. This
  needs the `cpuset` controller delegated to the user manager, which takes
  a one-time root change; the command says so when it is missing.

To check it by hand: start a session through the function, then

```bash
cat /proc/<claude pid>/cgroup        # contains agents.slice
systemd-cgtop                        # under load, agents.slice gets the smaller share
```

To remove it: delete the unit file and the function, then run
`systemctl --user daemon-reload`.

### Hard cap

`CPUWeight` alone is weak: in a test, a burner inside the slice still took
6 to 7 of 16 cores from busy applications. `--max-cores N` adds
`CPUQuota`, so all agent sessions together never use more CPU time than N
cores, even on an idle machine:

```bash
loadgate install-backstop --max-cores 8
```

Measured: 16 busy loops inside the slice used 7.9 cores. Sessions only
count if they are started inside the slice, so every way of starting one
(the `claude` function above, aliases, launchers) has to go through
`systemd-run --user --scope --slice=agents.slice`.

### Agent slices of other programs

Some IDEs and harnesses start agents in user slices of their own, and the
name of one may change each time its daemon starts. Name them with
patterns in the configuration, then install the watcher:

```toml
[agent_slices]
patterns = ["agents.slice", "ide_agents.slice", "ide_ptys_daemon_*.slice"]
# max_cores = 12            # one limit for all of them together; unset: none

[agent_slices.slice_max_cores]
"agents.slice" = 8          # optional ceiling for one slice inside the limit
```

```bash
loadgate slices install     # writes and starts ~/.config/systemd/user/loadgate-slices.service
loadgate slices             # matching slices, their weight and quota
```

The watcher sets `CPUWeight` (default 20) on each matching slice within
3 seconds of it appearing. When `max_cores` is set, it also splits that
many cores across the slices by their smoothed recent use, and changes a
quota only when it moves by at least a core (or a tenth). Every slice
keeps at least `min_cores` (default 1), and the quotas never add up to
more than the limit. A quota on each slice alone could not do this,
because sibling slices do not share one. `docs/design.md`, "Agent slices",
has the details. To remove it: `systemctl --user disable --now
loadgate-slices.service`, then delete the unit file.

The limit can be higher while nobody is at the desktop
(`[agent_slices.away]`, off by default): after some minutes without
keyboard or mouse, and with no film, game or call running, it becomes
`away.max_cores`, and it is back at `max_cores` about a second after the
next input. What counts is decided by commands you configure;
`docs/examples/desktop-in-use.sh` is one for PipeWire, PulseAudio and
Steam. See `docs/design.md`, "Away from the desktop".

### Checks a free host could run

`[offload]` (off by default) finds the heavy test, lint and format-check
commands that another machine could run from a copy of the working tree, and
only while this one is busy with agent work. With `stand_ins` it also sees
the checks that scripts start: links named `cargo`, `pytest` and so on, first
in the PATH of agent commands only. It can only record them (`mode = "record"`): every command still runs here, and
`loadgate offload` lists what would have been sent, to which host, and which
picks were wrong. With `mode = "send"` it runs them there for the
repositories you list, says so in one line, and falls back to this machine
when the pool fails. `loadgate offload replay` works the list out from past runs. A
file you name marks the repositories that are set up, and two commands you
configure say whether a host is free. See `docs/design.md`, "Offload".

### A fixed share for one timed run

The shared limit moves each slice's quota with its use, so a benchmark or a
timed game run inside an agent slice gets a quota that changes as it goes.
`loadgate reserve` gives one run a fixed share instead:

```bash
loadgate reserve --cores 4 -- ./my-game --benchmark
loadgate reserve --cores 4 --minutes 5 -- sh -c 'make bench'
```

The command runs in a slice of its own that the watcher holds at exactly
N cores, while the other agent slices share the rest of `max_cores`. The
watcher lowers them first; then the command starts in this terminal, with
its environment, display and working directory. Signals reach it and the
exit status is its own. One reservation runs at a time, for at most
`reserve_max_cores` (default two thirds of `max_cores`) and
`reserve_max_minutes` (default 15); after that the command goes on at a
normal share. The reservation also ends when the command ends or is
killed, when the terminal closes, or when the watcher stops. It is refused,
with exit status 75, when the other slices could not each keep
`min_cores`, and builds `builds.min_cores`.

At the end it prints, on stderr, how much of the reserved time the run was
throttled and whether the share stayed fixed:

```
loadgate reserve: 2 cores held for the whole run (20s).
  The run was throttled in 2 of 200 CPU periods (1.0%), 0.0 s in all; 1.98 cores used on average.
  The share stayed fixed for the whole run, so the measurement counts.
```

### One memory limit for all builds

Agent slices get no memory limit, since a limit there would also throttle or
kill the agents' own servers. Builds get one instead. With a `[builds]` table
in the configuration, every build the meter starts runs in one slice
(`builds.slice` by default) that has a memory limit for all builds together:

```toml
offload_command = "vapula run --"   # named when a build is refused

[builds]
memory_max_gb  = 30    # hard limit for all builds together; a build over it is stopped
swap_max_gb    = 2
```

A build is a command with a signature such as `cargo build`, `cargo test`,
`dotnet build`, `msbuild`, `./gradlew`, `make` or `cmake` (the `build` list
in `src/seeds.toml`, plus `builds.signatures`). It runs in its own scope
inside the slice, so build servers it starts stay there after it ends. This
covers every harness: Claude Code through `loadgate shell`, and Codex,
OpenCode, Gemini CLI and Antigravity through `loadgate metered`. Their
record-only hooks already rewrite commands into that form. Commands run
through `loadgate capped` or `loadgate reserve` run in the builds slice too,
whatever they are. A reserved command has a slice of its own in there: it
counts under the memory limit, and the builds beside it keep at least
`builds.min_cores` (default 2) and take none of its cores.

Before a build starts, loadgate checks free memory. It starts at once with
16 GB available and calm memory pressure. Otherwise it says it is waiting
and checks again every 5 seconds for up to a minute. If less than 8 GB is
still free after that, it refuses with exit code 75:

```
loadgate: build not started: memory is low (5.2 GB free, memory pressure 30.0%; a build needs at least 8 GB) after waiting 60 s. Wait and try again, or run it on the compute pool: vapula run -- cargo build
```

Builds the meter cannot see, such as a `cargo test` started from inside a
script or a build server that is already running, are found by the slice
watcher. Twice a second it looks for build processes by name
(`builds.processes`: cargo, rustc, linkers, dotnet and MSBuild builds,
VBCSCompiler, the Gradle and Kotlin daemons, and so on) running in an agent
slice. It moves each one, with everything under it, into the builds slice.
It never moves the agent, its shell or the script above the build. It never
moves anything under `builds.never_move` (language servers, editors, Godot,
Steam, terminals), and never anything outside the agent slices. Memory a
process used before its move stays charged to where it came from; see
docs/design.md, "Builds slice".

There is no slowdown before the limit: when all builds together reach it,
the kernel stops the build that went over, and loadgate says so:

```
loadgate: the build was stopped because the builds slice reached the 30 GB memory limit, shared by all builds on this machine. Run fewer builds at once, use fewer build jobs, or run it on the compute pool: vapula run -- cargo build
```

`LOADGATE=local cargo build` skips the check, but not the slice. Every run
also records its peak memory. `loadgate ledger` shows it as `PEAK MEM`. On
systems other than Linux, builds run as before. `loadgate slices status`
lists the builds slice with the agent slices: the watcher keeps it inside
the shared core limit and puts its memory limits back if they change. See
docs/design.md, "Builds slice".

## The capped runner

```bash
loadgate capped -- dotnet test            # at most capped_cores (default 4)
loadgate capped --cores 2 -- cargo build  # at most 2 cores
```

runs the command at `nice 19` inside a transient systemd scope with a CPU
quota of that many cores. Output streams as usual, Ctrl-C and other signals
reach the command, and the exit status is the command's own. A compound
command needs a shell: `loadgate capped -- sh -c 'make && make test'`.

## Configuration

`~/.config/loadgate/config.toml` (or `$XDG_CONFIG_HOME/loadgate/config.toml`;
`$LOADGATE_CONFIG` names another file).
A missing file, or a missing key, means the default.

```toml
load_threshold     = 24          # 1-minute load average; deny heavy commands at or above this
heavy_cpu_seconds  = 120
heavy_cores        = 3
saturate_cores     = 12          # default: 0.75 × cores; advisory only
offload_command    = "vapula run --"   # omit to suggest only `loadgate capped`
capped_cores       = 4
```
