# Baro product principles

Baro is a local-first system monitor for people and software agents. It shows what changed on a machine and which workloads were involved across Linux, macOS, and Windows through three equal interfaces: the native GPUI desktop app (`baro-gui`), the Ratatui terminal UI (`baro`), and the scriptable CLI (`baro --once --json`, `baro history`, `baro query`, `baro events`, `baro capabilities`, `baro server`, `baro hosts`, `baro lenses`).

## Core promise

- Same monitoring engine (`baro-core`, `baro-collectors`, `barod`) behind GUI, TUI, and CLI, with matching units, defaults, settings, and error semantics.
- Calm overview pairing utilization with saturation/pressure and errors, plus workload grouping by process tree and optional session tags.
- Historical spike investigation using recorded samples only, reproducible by exact Unix millisecond timestamps.
- Local-first operation offline with no account, cloud backend, model, or subscription required.

## Explicit non-goals

- Not a cloud observability SaaS, hosted telemetry sink, or APM agent.
- Not an autonomous remediation tool or process killer; Baro never executes model-generated commands or terminates workloads automatically.
- Not a replacement for a profiler or packet sniffer; local drop/error counters cannot prove end-to-end packet loss or culpable processes.
- Not a model router, quota tracker, or workload admission governor (those responsibilities live in separate tools).

## Quality and honesty bar

- Distinguish missing readings (dash or gap, empty `gpus` array) from measured zero values (0% idle).
- Never invent denominators or fabricate baselines; label short-history fallbacks and incomplete process coverage explicitly (see `baseline_period` in JSON comparisons).
- Keep correlation distinct from causation: workload deltas show what coincided with a spike, not proof of root cause.
- Verify shared changes across all affected interfaces (GUI, TUI, CLI) and disclose untested platforms or hardware gaps explicitly in PRs.
- No fake metrics, placeholder telemetry, or silent fallbacks from failed remote queries to the local machine.
