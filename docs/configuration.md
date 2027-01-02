# Configuration reference

Every setting loadgate reads, where its files live, and the environment
variables that change its behaviour at run time. The short version is in the
[README](../README.md); design decisions are in [design.md](design.md).

## Files and locations

| What | Where |
|---|---|
| Configuration | `~/.config/loadgate/config.toml`, or `$XDG_CONFIG_HOME/loadgate/config.toml`; `$LOADGATE_CONFIG` names another file |
| State | `~/.local/state/loadgate/`, or `$XDG_STATE_HOME/loadgate`; `$LOADGATE_STATE_DIR` names another directory |
| Per-repository rules | `.loadgate.toml` at the repository root (the main worktree's root, when worktrees are used) |

A missing file, or a missing key, means the default. A `.loadgate.toml` that
cannot be parsed is ignored, and `loadgate ledger` run in that repository says
so.

## State files

| File | Contents |
|---|---|
| `runs.log` | one line per measured run: CPU and wall time, signature, repository, session, peak memory. `runs.log.1` is the previous file |
| `ledger.json` | the last 8 runs per signature; entries not seen for 30 days are dropped |
| `gate.log` | denies, overrides and advisories, one JSON object per line |

## Configuration keys

```toml
load_threshold     = 24          # 1-minute load average; deny heavy commands at or above this
heavy_cpu_seconds  = 120
heavy_cores        = 3
saturate_cores     = 12          # default: 0.75 × cores; advisory only, never a deny by itself
offload_command    = "pool run --"   # names the server command suggested in refusals; omit to suggest only `loadgate capped`
capped_cores       = 4

[agent_slices]                   # low CPU weight and a shared limit for agent slices; no patterns: nothing is matched
patterns   = ["agents.slice", "ide_agents.slice", "ide_ptys_daemon_*.slice"]
cpu_weight = 20                  # default 20
# max_cores = 12                 # one limit for all matching slices together; unset: none
min_cores  = 1                   # each slice keeps at least this under the limit

# reserve_max_cores = 8          # most one `loadgate reserve` may take; default two thirds of max_cores
reserve_max_minutes = 15         # longest reservation; the command then goes on at a normal share
reserve_slice_prefix = "loadgate_reserve"   # reserved runs get <prefix>_<pid>.slice; underscores, no dashes

[agent_slices.slice_max_cores]   # optional ceilings inside the shared limit
"agents.slice" = 8

# [agent_slices.away]            # a higher shared limit while nobody is at the desktop; no table: off
# max_cores       = 15           # the shared limit while nobody is there
# idle_minutes    = 10
# idle_command    = "..."        # prints milliseconds since the last input; needed
# in_use_commands = []           # each exits 0: somebody is there, 1: not
# check_seconds   = 1            # how often input is looked for while away
# command_seconds = 2            # longest one command may take

[builds]                         # one slice with a memory limit shared by all builds; no memory_max_gb: off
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

[agent_memory]                   # one memory limit for agent sessions, their files and their jobs; no table: off
max_gb         = 26              # agent slices and builds together, desktop in use; needed
# game_max_gb    = 20            # while a game runs; unset: max_gb
# away_max_gb    = 30            # while nobody is there ([agent_slices.away]); unset: max_gb
# game_command   = "..."         # exits 0 while a game runs, 1 while none does
game_check_seconds = 3
job_start_gb   = 4               # a job starts only with this much left
job_oom_score  = 1000            # oom_score_adj of jobs and of sessions, only raised
session_oom_score = 400

[offload]                        # find heavy checks that belong on a server
mode           = "off"           # or "record", or "refuse"
# command        = "pool run --"  # runs a command on a server; unset: offload_command
# marker         = "pool.toml"   # a repository with this file can run on a server; needed
# marker_needed_from = "2030-01-31"  # from this day one without it is refused; unset: never
min_cpu_seconds = 120
heavy          = []              # heavy from the first start whatever it cost before: ["cargo test", "blender *"]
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
until          = "2030-01-31"    # the last day it holds
for_files      = true            # also for what loadgate finds tied to this machine
```

`offload.heavy` lists commands that are heavy from their first start, whatever
they cost before. An entry counts as a whole suite — `pytest` is heavy,
`pytest a.py` is not — and an entry ending in ` *` (`blender *`) covers any
words. A kind on the repository's `light` list is never heavy. A heavy command
outside a git working tree is refused, because a server gets its files from
one; with an empty list, nothing outside a tree is looked at.

`docs/examples/desktop-in-use.sh` is an example for the `in_use_commands`
script (it checks PipeWire, PulseAudio and Steam).

## Seeds and per-repository rules

Four signatures count as heavy before they have ever been measured: `dotnet
test`, `cargo test`, `godot --headless` and `pytest -n`. Once one of them has
3 measured runs in a repository, the measurements decide.

A repository can set its own rules in `.loadgate.toml` at its root:

```toml
# Heavy here until measured 3 times, like a seed.
heavy = ["tools/full-sweep"]
# Never denied here, whatever was measured.
light = ["cargo test"]
```

Each item is a signature as `loadgate ledger` prints it. Strongest first: the
`light` list, then 3 or more measured runs, then the `heavy` list and the
seeds, then fewer measured runs. The `FROM` column of `loadgate ledger` shows
which of these gave each entry its class: `measured`, `seed` or
`repository file`.

## Environment variables

| Variable | Effect |
|---|---|
| `LOADGATE=local` | in front of any command: skips the load gate and the pre-build memory check only; the server offload rule still applies (override that with `LOADGATE_HERE=<reason>`); the command still runs in the builds slice |
| `LOADGATE_OFF=1` | in a harness's environment: the before-hook does nothing (no deny, no rewrite) |
| `LOADGATE_HERE=<reason>` | in front of a command: name an `[offload.reasons]` entry so it may run locally; each use is logged |
| `LOADGATE_CONFIG` | path of the configuration file |
| `LOADGATE_STATE_DIR` | path of the state directory |

## Hook registration

Claude Code (`~/.claude/settings.json`, user level, so it applies to every
project and to subagents): `PreToolUse` with matcher `Bash` running
`loadgate hook pre`, and `PostToolUse` plus `PostToolUseFailure` with matcher
`Bash` running `loadgate hook post`, plus the `env` entry
`CLAUDE_CODE_SHELL_PREFIX` pointing at the `loadgate-shell` link.
`loadgate install` prints and (`--apply`) makes these changes; it keeps what
is already in the file and saves the old one beside it.

The other harnesses register the hooks in their own files; see
[reference.md](reference.md) for the table.