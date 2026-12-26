# Telemetry snapshots, history & stall investigation

Baro captures structured single-sample telemetry snapshots, lists retained history samples, compares a pressure spike against its preceding unconstrained baseline, replays exact timestamp pairs, and lets a user scrub, inspect workloads, and investigate stalls interactively in both wide and narrow split-pane terminal layouts.

## Sub-features

- `telemetry-once-json` emits structured JSON snapshots for both `ml` (`linux-ml`) and `gaming` (`win-gaming`) synthetic scenarios.
- `history-peak-and-exact` lists all 120 retained samples, computes the automatic peak comparison (`1765320066000` -> `1765320080000`, `Healthy` -> `Stalled`, top workload `train_eval.py`), and reproduces the exact pair via `--from`/`--to`.
- `history-range-guard` rejects invalid `--from >= --to` arguments with exit code `2`.
- `tui-stall-inspector` opens the interactive TUI in a `110x32` PTY, jumps to the peak comparison (`c`), inspects the workload process tree (`Enter`), clears comparison (`P`), returns to live (`l`), opens Help (`?`), and quits cleanly (`q`) without box-drawing borders.
- `tui-narrow-split` renders cleanly at `68x24` (`< 70 cols`) during live and peak-scrubbed modes without wrapping panics or box-drawing corners.

## How to get to it (user POV)

- Run `baro --demo --once --json` or `baro --demo --demo-scenario gaming --once --json` in a terminal.
- Run `baro history --demo --json`, `baro history --demo --peak --json`, or `baro history --demo --from <MS> --to <MS> --json`.
- Launch `baro --demo --demo-scenario ml` in a terminal, press `c` to investigate the peak stall, `Enter` to open the workload Inspector, `P` to clear comparison, `l` to return to live, `?` for Help, and `q` to quit.

## Driving it with verify-baro

Preconditions:

- `VERIFY=.agents/skills/verify-baro/scripts/verify-baro` and `RUN_DIR` point to a launched verification run with fresh workspace binaries.
- `"$VERIFY" doctor --run-dir "$RUN_DIR"` reports `"ok": true`.

- **Capture single-sample ML and Gaming snapshots via CLI.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "host.id=linux-ml" --assert "timestamp_ms=1765320119000" --assert "processes.#=4" --assert "gpus.#=1" --evidence telemetry/cli-once-ml.json -- --demo --once --json` and `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "host.id=win-gaming" --assert "frame!=null" --evidence telemetry/cli-once-gaming.json -- --demo --demo-scenario gaming --once --json`. Both exit `0` with expected host IDs, process/GPU counts, and gaming frame telemetry.
- **List retained history and verify peak comparison matches exact timestamp replay.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "source=demo" --assert "host=linux-ml" --assert "sample_count=120" --assert "first_ms=1765320000000" --assert "last_ms=1765320119000" --assert "samples.#=120" --evidence telemetry/cli-history-list.json -- history --demo --json`, then `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "source=demo" --assert "before_ms=1765320066000" --assert "after_ms=1765320080000" --assert "before_health=Healthy" --assert "after_health=Stalled" --assert "workloads.0.id=tree:1010:train_eval.py" --assert "workloads.0.label=train_eval.py" --assert "baseline_period.sample_count>=3" --evidence telemetry/cli-history-peak.json -- history --demo --peak --json`, and `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "source=demo" --assert "before_ms=1765320066000" --assert "after_ms=1765320080000" --assert "before_health=Healthy" --assert "after_health=Stalled" --assert "workloads.0.id=tree:1010:train_eval.py" --evidence telemetry/cli-history-exact.json -- history --demo --from 1765320066000 --to 1765320080000 --json`. Both peak and exact queries identify the same baseline-to-stall transition and top workload.
- **Confirm invalid timestamp range fails closed with exit 2.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --expect-exit 2 --assert-stderr="--from must be earlier than --to" --evidence telemetry/cli-history-bad-range.json -- history --demo --from 1765320080000 --to 1765320066000`. Invalid ranges fail with exit `2` and an explanation on stderr.
- **Drive interactive peak investigation, Inspector, and Help in a 110x32 TUI.** Run `"$VERIFY" tui --run-dir "$RUN_DIR" --cols 110 --rows 32 --step "wait:Pressure ribbon" --step "assert:Healthy" --step "assert:[q] Quit" --step "capture:telemetry/tui-live-110x32.txt" --step "key:c" --step "wait:Possible I/O-limited GPU workload" --step "assert:Comparison" --step "assert:1765320066000 -> 1765320080000" --step "assert:train_eval.py" --step "capture:telemetry/tui-peak-110x32.txt" --step "key:Enter" --step "wait:Process tree" --step "assert:Inspector:" --step "capture:telemetry/tui-inspector-110x32.txt" --step "key:Escape" --step "key:P" --step "key:l" --step "key:?" --step "wait:Keyboard controls" --step "assert:Local daemon settings" --step "capture:telemetry/tui-help-110x32.txt" --step "key:Escape" --step "wait:[q] Quit" --step "key:q" --assert-no-box-corners --evidence telemetry/tui-stall-investigation.json -- --demo --demo-scenario ml`. All screens render without box corners, show the stall comparison and process tree, and exit `0` on `q`.
- **Verify narrow split-pane TUI layout (68x24).** Run `"$VERIFY" tui --run-dir "$RUN_DIR" --cols 68 --rows 24 --step "wait:Workload" --step "assert:[q] Quit" --step "capture:telemetry/tui-live-68x24.txt" --step "key:c" --step "wait:Stalled" --step "assert:Comparison" --step "assert:[P] Clear" --step "assert:[q] Quit" --step "capture:telemetry/tui-peak-68x24.txt" --step "key:q" --assert-no-box-corners --evidence telemetry/tui-narrow-68x24.json -- --demo --demo-scenario ml`. The narrow split pane stays crisp, keeps footer actions visible, emits zero box corners, and exits `0`.

## Gotchas

- Live OS hardware collectors (`baro --once --json` without `--demo`) depend on host CPU load, PSI availability, and GPU drivers; deterministic synthetic scenarios (`--demo`) are verified here while live NVIDIA NVML, Apple Silicon IOReport/SMC, and Windows PDH/PresentMon collectors are **not covered**.
- Windows and macOS terminal and desktop targets are **not covered** on this Linux workstation.
