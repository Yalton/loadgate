# loadgate

Keeps heavy agent commands off a busy workstation: it measures what each of an
agent's shell commands costs, and when the machine is already loaded it refuses
the known-heavy ones and tells the agent how to rerun them elsewhere.

```text
loadgate: `cargo test` used 8 cores for 11 min in its heaviest recorded run and
this machine is busy (load 31, limit 24). Rerun as: pool run -- cargo test
(must run here? prefix with LOADGATE=local)
```

## Who it is for

You run AI coding agents (Claude Code, Codex, OpenCode and others) on a machine
you also use yourself, and their test and build commands keep eating the cores
you need. loadgate watches those commands, learns which ones are heavy by
measuring them, and moves the heavy work off the desktop when the machine is
busy.

It can also, all off by default, send heavy jobs to a server from their first
start, hold all builds and agent sessions under one shared memory limit, and
share a fixed number of cores among several agent programs.

Do not use it when the machine is dedicated to the agents — a plain systemd
slice limit is simpler there — or when you only want lower priority for agent
sessions, which a `CPUWeight` line does.

## Quick start

Needs Rust and cargo.

```bash
git clone https://github.com/Yalton/loadgate.git && cd loadgate
cargo install --path .          # puts loadgate in ~/.cargo/bin
loadgate install --apply --record-only
```

`--record-only` measures commands but refuses nothing; drop it to also refuse
heavy commands under load. The command merges the hooks into
`~/.claude/settings.json`, keeps what is already there, and saves the old file
beside it as a backup. It is safe to repeat, and running sessions pick the
change up.

Other harnesses take the same command with `--harness`:

```bash
loadgate install --apply --record-only --harness opencode   # or codex, antigravity
```

Start a new agent session, let it run a few commands, then see what it learned:

```bash
loadgate ledger
```

## An example

After a session, `loadgate ledger` shows what each kind of command cost:

```text
CLASS  FROM      P90 CPU s  CORES  RUNS  LAST CPU / WALL s  SIGNATURE
heavy  measured        140    7.0     1  140 / 20.0         tools/burn
```

Later, when that command runs while the machine is loaded, the agent gets the
one-line refusal shown at the top instead of the command running. The load
gate never denies on an idle machine — that is true for the gate only: with
`[offload] mode = "refuse"`, the server offload rule refuses heavy checks at
any load, and a build is refused when memory is low. `LOADGATE=local
<command>` skips the load gate and the pre-build memory check; for a command
the offload rule would refuse, the override is `LOADGATE_HERE=<reason>`.

## Configuration

`~/.config/loadgate/config.toml`. A missing file, or a missing key, means the
default. The knobs people actually set:

| Key | Default | What it does |
|---|---|---|
| `load_threshold` | 24 | 1-minute load average; heavy commands are refused at or above this |
| `heavy_cpu_seconds` / `heavy_cores` | 120 / 3 | what a measured command must exceed to count as heavy |
| `offload_command` | unset | names the server command suggested in refusals; unset suggests `loadgate capped` |
| `capped_cores` | 4 | cores `loadgate capped` allows |

State lives in `~/.local/state/loadgate/`. Full reference — every key, seeds,
per-repository rules, state files, environment variables:
[docs/configuration.md](docs/configuration.md). Commands and gate behaviour:
[docs/reference.md](docs/reference.md).

## Status and known limits

- Linux only: the slice, backstop and builds features use systemd user slices.
- The gate acts only when its `PreToolUse` hook is registered; recording works
  without it.
- The ledger keeps the last 8 runs per signature;
  `loadgate ledger report` sums longer windows from `runs.log`.
- On harnesses other than Claude Code, the agent sees its command rewritten to
  `loadgate metered '<command>'`, and Codex needs new hooks trusted with
  `/hooks`.
- Each hook call costs a few milliseconds (measured numbers:
  [docs/reference.md](docs/reference.md)).

## Development

```bash
cargo test
cargo build --release
```

Design and decisions: [docs/design.md](docs/design.md).

## License

MIT. See [LICENSE](LICENSE).