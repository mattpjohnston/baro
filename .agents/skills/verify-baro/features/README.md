# Baro verification map

This directory is the maintained source for verifying user-facing behavior of Baro on Linux across its scriptable CLI (`baro`), interactive terminal UI (`baro` in an isolated PTY), telemetry daemon (`barod`), and native desktop app (`baro-gui` over headless Wayland and AT-SPI). Read this index before driving the app, then run the linked feature files in the exact order listed below.

## Baseline preconditions

- Build fresh workspace executables before launching: `cargo build --workspace --bins --locked` (or pass `--profile release` after `cargo build --workspace --release --locked`).
- Set `VERIFY=.agents/skills/verify-baro/scripts/verify-baro` and pick a fresh, nonexistent temporary run directory, for example `RUN_DIR="/tmp/baro-verify-$(date +%s)-$$"`.
- Launch an isolated synthetic `barod` peer daemon in empty scratch config/runtime directories:
  `"$VERIFY" launch --run-dir "$RUN_DIR"`
- Run `"$VERIFY" doctor --run-dir "$RUN_DIR"` and require `"ok": true` (fresh build, matching binary SHA-256 digests, live `barod`, owned localhost TCP port, Unix socket present, `host_id == "linux-ml"`, `history_len >= 120`, and evidence directory ready).
- Never drive a Baro daemon, socket, desktop window, or virtual machine that was not started by this verification run. Never use real accounts, credentials, production services, or remote hosts.

## Driving conventions

- Start from the baseline launched state and execute the feature files in the order listed under **Features** below (`hosts-and-local-daemon` saves `lab`, `workload-lenses` creates the `Postgres` lens preferred for `lab`, `redacted-incident-reports` exports an offline report, `settings-backup` exports and restores settings, and `linux-desktop-wayland-gui` verifies both native desktop controls and shared `lenses.json` visibility).
- Treat every inline `"$VERIFY"` command in a feature file as literal; keep quoted names, flags, and assertions unchanged.
- Run CLI checks through `"$VERIFY" cli --run-dir "$RUN_DIR" ... -- <baro-args...>`.
- Run interactive TUI checks through `"$VERIFY" tui --run-dir "$RUN_DIR" ... -- <baro-args...>`.
- Run headless Linux desktop GUI checks through `"$VERIFY" gui --run-dir "$RUN_DIR" ... -- <baro-gui-args...>`.
- Always finish with `"$VERIFY" cleanup --run-dir "$RUN_DIR"`. Cleanup stops only this run's processes and removes scratch state; it never deletes `$RUN_DIR/evidence/`.

## Proof and skip reporting

- Capture both the user action and the resulting state, not only a final screen.
- CLI proofs capture exact command, exit code, stdout SHA-256, raw stdout/stderr, and checked assertions in `$RUN_DIR/evidence/*.json`.
- TUI proofs capture terminal transcripts (`*.txt`) and step/exit-code transcripts (`*.json`) at both wide (`110x32`) and narrow split-pane (`68x24`) sizes with borderless (`--assert-no-box-corners`) enforcement.
- Linux GUI proofs capture AT-SPI control trees (`gui/*.a11y.txt`) from `test/e2e/wayland_accessibility.py` and rendered PNG screenshots (`gui/*.png`) from `grim`.
- Mutation proofs always include a second read-only check or a second interface (CLI -> TUI -> GUI).
- Windows, macOS, physical hardware sensors, system-tray compositors, and remote post-quantum pairing are **not covered** here and are recorded explicitly in the feature `Gotchas`.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph describing the user-visible behavior. It then uses exactly four H2 sections in this order:

1. `Sub-features` lists short IDs with one line for each behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with verify-baro` starts with `Preconditions:` and uses labeled bullets pairing each user action with exact runnable single-line `"$VERIFY"` commands and observable results.
4. `Gotchas` lists traps, platform gaps, and current coverage boundaries.

## Features

Run the feature files in this order:

1. [Telemetry snapshots, history & stall investigation](./telemetry-and-stall-investigation.md) covers single-sample CLI snapshots, retained demo history listing, automatic peak-vs-baseline comparison, exact timestamp replay, fail-closed range validation, and interactive wide/narrow TUI stall investigation with Inspector and Help.
2. [Host registry, peer probing & local daemon settings](./hosts-and-local-daemon.md) covers saving, replacing, listing, probing, and removing hosts against the run's synthetic TCP `barod` peer, misplaced-selector guards, isolated local `barod` start/config/restart/reset/stop, and TUI Settings and Host Manager confirmation.
3. [Workload lenses & Auto selection](./workload-lenses.md) covers creating, editing, reordering, preferring, renaming, hiding/showing, deleting/restoring lenses, fail-closed validation, `baro history --explain-auto`, and TUI lens picker and Lens Manager visibility.
4. [Scoped task markers & redacted incident reports](./redacted-incident-reports.md) covers `0o600` NDJSON task markers, strictly redacted offline report export, leak-absence guarantees, byte-exact `report inspect` parity, invalid-range rejection, and the offline TUI report viewer (`--open-report`).
5. [Portable settings backup & restore](./settings-backup.md) covers `0600` allowlisted exports without `pair://` or `unix://` routes, validation, conflict previews that exit `3`, `--yes`-gated restores under `fail` and `overwrite`, restoring a removed host, rejecting non-backup files, and the `58x24` keyboard TUI flow, plus the desktop backup modal over headless Wayland.
6. [Linux desktop GUI over headless Wayland & AT-SPI](./linux-desktop-wayland-gui.md) covers launching `baro-gui` inside an isolated headless Sway + private D-Bus + AT-SPI session, verifying dashboard controls and shared `Postgres` lens visibility, editing and cancelling Daemon settings, opening the Command palette and About Baro dialog via `test/e2e/wayland_accessibility.py`, and capturing `grim` PNG screenshots.
7. [Automation contract: capabilities, bounded queries, sessions & events](./automation-events.md) covers `baro capabilities`, bounded `baro query` across all three demo scenarios and the live peer, explicit and unresolved `--session` filters (including `self`) that never widen, `baro.error.v1` documents, NDJSON `baro events` with cursor replay, and standalone attribution in the TUI and desktop inspectors.
8. [Daemon and missing-metric diagnostics](./diagnostics.md) covers read-only `baro.diagnostics.v1` checks over the local socket, fail-closed unauthenticated TCP denial, unreachable path redaction, demo degraded/stale/legacy/revoked exit codes, interactive wide (`110x32`) and narrow (`58x24`) TUI diagnostics with `/` log filtering, and the native desktop **Diagnostics** dialog over headless Wayland and AT-SPI.
9. [Fleet overview across all monitored machines](./fleet-overview.md) covers `baro fleet` bounded concurrent CLI probing (text and `baro.fleet.v1` JSON, exit codes `0`/`2`/`3`, partial and inactive host visibility), wide (`110x32`) and narrow (`58x24`) borderless TUI Fleet Overview (`F`), and the native desktop Fleet Overview over headless Wayland and AT-SPI.
