# loadgate

Shared conventions (`base`, `agent-tool`), git authority, and the verify command are declared in `.fleet.json` and auto-loaded by the global `SessionStart` hook.

## Build & Test

```bash
cargo test
```

## Notes

- Rust CLI/tool (`src/`, `adapters/`, `docs/`) for metering and gating agent shell commands.
- See [README.md](README.md) and `docs/` for architecture and usage.
