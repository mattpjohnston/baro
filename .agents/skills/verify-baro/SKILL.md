---
name: verify-baro
description: "Run and verify Baro locally on Linux across its real interfaces — the scriptable `baro` CLI, the interactive `baro` TUI in an isolated PTY, the `barod` telemetry daemon, and the native `baro-gui` Linux desktop app over headless Wayland/AT-SPI — using deterministic synthetic telemetry and isolated temporary directories. Reach for this skill after changing CLI subcommands, TUI workflows, daemon settings/protocol, lenses, host registry, incident reports, or Linux GUI controls to prove end-to-end behavior with preserved evidence."
---

# Verify Baro

This skill runs the real built Baro executables (`baro`, `barod`, and `baro-gui`) locally on Linux against deterministic synthetic telemetry and disposable empty directories, without touching the user's running `barod` socket, `~/.config/baro`, live desktop session, virtual machines, real accounts, or remote hosts.

All repeated lifecycle, assertion, and evidence steps live in one executable helper:

```bash
VERIFY=.agents/skills/verify-baro/scripts/verify-baro
```

## Launch

Before launching, make sure the workspace executables are built and fresh for the target profile (default `debug`; pass `--profile release` if verifying `target/release`):

```bash
cargo build --workspace --bins --locked
```

On shared workstations, wrap heavy builds with `bg-compute` and check available memory first.

Pick a fresh, nonexistent temporary run directory under `/tmp` (so concurrent runs never collide) and start the isolated synthetic `barod` peer daemon (`--demo --demo-scenario ml` bound to a private Unix socket and a verified-free localhost TCP port):

```bash
RUN_DIR="/tmp/baro-verify-$(date +%s)-$$"
.agents/skills/verify-baro/scripts/verify-baro launch --run-dir "$RUN_DIR"
```

What `launch` guarantees:

- Refuses any non-empty `--run-dir`.
- Refuses missing or stale `target/<profile>/{baro,barod,baro-gui}` builds (comparing each binary with the inputs Cargo recorded for it) and verifies matching `--version` strings across all three binaries. It can't see a dependency change in `Cargo.lock`, so always run the build above first. It takes under a second when nothing changed.
- Allocates a free localhost TCP port (or verifies an explicit `--daemon-port` is free via `/proc/net/tcp{,6}` and `bind`).
- Writes `$RUN_DIR/state.json` atomically **before** waiting for readiness, recording exact PIDs, PGIDs, `/proc/<pid>/stat` start ticks, binary SHA-256 digests, and isolated socket/config paths.
- Writes a fail-closed `device-policy.jsonc` (`{"remote_pairing_enabled": false}`) inside `$RUN_DIR/scratch/config/baro/` so pairing helpers never start or open outbound connections.
- Waits until `baro server status --tcp 127.0.0.1:<port> --json` reports `daemon_running: true`, `host_id: "linux-ml"`, and `history_len >= 120`, **and** confirms via `/proc/net/tcp{,6}` + `/proc/<pid>/fd` that the listening TCP socket is owned by this run's `barod` process group.
- Stops only the processes it started if startup fails or receives `SIGINT`/`SIGTERM`.

Isolation note: two runs can execute side by side as long as each uses a distinct `--run-dir` (and distinct `--daemon-port` when specified). Every subcommand overrides `HOME`, `XDG_RUNTIME_DIR`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME`, `BARO_HOSTS_PATH`, `BARO_LENSES_PATH`, `BARO_GUI_PREFS_PATH`, `BARO_DEVICE_POLICY_PATH`, and pairing paths, and unsets host Wayland/X11/D-Bus/AT-SPI/tmux variables. Never drive a Baro instance, session, or socket that was not started by the current `--run-dir`.

## Doctor

Run this read-only check before driving features and whenever anything looks off:

```bash
.agents/skills/verify-baro/scripts/verify-baro doctor --run-dir "$RUN_DIR"
```

`doctor` writes nothing to disk and exits `0` only when all seven invariants pass:

- `build_fresh` and `build_sha_matches` (all three binaries are newer than their recorded inputs and match the SHA-256 digests recorded at launch)
- `daemon_alive`, `daemon_port_owned`, and `daemon_socket_exists`
- `daemon_status_ok` (`baro server status --tcp ... --json` reports `daemon_running: true`, `host_id: "linux-ml"`, `history_len >= 120`)
- `evidence_dir_exists` (`$RUN_DIR/evidence` exists)

`doctor` also prints a `diagnostics` block reporting whether `tmux` and the Linux headless Wayland/AT-SPI stack (`sway`, `swaymsg`, `wtype`, `grim`, `dbus-daemon`, `busctl`, `at-spi-bus-launcher`, `at-spi2-registryd`, and `/usr/bin/python3` AT-SPI bindings) are available on this host.

## Drive

Read the maintained feature map in [`features/README.md`](./features/README.md) first, then run the linked feature recipes in order:

- **Scriptable CLI (`baro`):** drive with `"$VERIFY" cli --run-dir "$RUN_DIR" ... -- <baro-args...>`. Placeholders `{daemon_tcp}`, `{daemon_addr}`, `{daemon_sock}`, `{local_sock}`, `{version}`, and `{run_dir}` expand from `$RUN_DIR/state.json`. Use `--expect-exit`, `--assert`, `--assert-text`, `--assert-not-text`, `--assert-stderr`, `--assert-bytes-match`, `--assert-file-mode`, `--save-stdout`, and `--evidence`.
- **Interactive TUI (`baro` in an isolated PTY):** drive with `"$VERIFY" tui --run-dir "$RUN_DIR" --cols <W> --rows <H> --step ... --assert-no-box-corners --evidence <relpath> -- <baro-args...>`. Runs inside a dedicated per-run `tmux -S "$RUN_DIR/scratch/runtime/tmux.sock" -f /dev/null` server, waits on observable screen text (`wait:<text>`), drives real keys (`key:<k>`, `type:<text>`), asserts rendered content (`assert:`, `assert-not:`), verifies zero box-drawing corners, saves plain-text screen captures (`capture:<relpath>`), and confirms clean exit code.
- **Linux desktop GUI (`baro-gui` over headless Wayland/AT-SPI):** drive with `"$VERIFY" gui --run-dir "$RUN_DIR" --step ... --evidence <relpath> -- <baro-gui-args...>`. Starts an isolated headless `sway`, private session `dbus-daemon`, private `at-spi-bus-launcher` + `at-spi2-registryd`, and `wtype` inside `$RUN_DIR/scratch/wayland-*`, invokes the repository's existing [`test/e2e/wayland_accessibility.py`](../../../test/e2e/wayland_accessibility.py) on each `a11y:` step, captures real `grim` PNG screenshots, confirms clean exit and empty stderr, and stops every child process on completion or interrupt.

## Evidence

Every captured proof artifact lives under `$RUN_DIR/evidence/` and survives teardown:

- **CLI proofs (`*.json`):** exact expanded command, exit code, stdout SHA-256, raw stdout/stderr, and checked assertions.
- **TUI proofs (`*.txt` and `*.json`):** terminal frame transcripts at wide (`110x32`) and narrow split-pane (`68x24`) geometries alongside step assertions and exit code.
- **Linux GUI proofs (`gui/*.a11y.txt`, `gui/*.png`, and `gui/*.json`):** AT-SPI control trees returned by `test/e2e/wayland_accessibility.py` and rendered Wayland PNG screenshots from `grim`.

Proof standards:

- Exercise the real built `baro`, `barod`, and `baro-gui` binaries — never unit-test mocks or internal setters.
- Verify both the user action and the resulting state; for mutations (hosts, daemon config, lenses, task markers, incident reports), confirm persistence through a second read-only command or a second interface (CLI -> TUI -> GUI).
- Never claim Windows, macOS, physical GPU/NVML counters, system-tray compositors, or remote post-quantum pairing as verified from a Linux local synthetic run; those boundaries are recorded in each feature's `Gotchas`.

## Cleanup

Always tear down after both passing and failed runs:

```bash
.agents/skills/verify-baro/scripts/verify-baro cleanup --run-dir "$RUN_DIR"
```

`cleanup`:

- Gracefully stops any isolated local `barod` daemon started during the run by sending `baro server stop --socket <local_sock>` strictly to `$RUN_DIR/scratch/runtime/baro/barod.sock`.
- Stops the run's isolated `tmux` server if present.
- Stops only the PIDs/PGIDs recorded in `$RUN_DIR/state.json` after verifying their `/proc/<pid>/stat` process group, session ID, and start ticks match (never kills by process name).
- Removes `$RUN_DIR/scratch/` and `$RUN_DIR/state.json`.
- **Preserves `$RUN_DIR/evidence/`** and prints the preserved file list in JSON.

## Helpers

The single executable helper is [`.agents/skills/verify-baro/scripts/verify-baro`](./scripts/verify-baro) (Python 3 stdlib only, zero extra dependencies). Run `--help` on the root or any subcommand for full flags:

```bash
.agents/skills/verify-baro/scripts/verify-baro --help
.agents/skills/verify-baro/scripts/verify-baro launch --help
.agents/skills/verify-baro/scripts/verify-baro doctor --help
.agents/skills/verify-baro/scripts/verify-baro cli --help
.agents/skills/verify-baro/scripts/verify-baro tui --help
.agents/skills/verify-baro/scripts/verify-baro gui --help
.agents/skills/verify-baro/scripts/verify-baro cleanup --help
```

Every subcommand prints structured JSON to stdout (`{"ok": true|false, ...}`) and exits `0` on success or non-zero with a clear error message on stderr on failure.
