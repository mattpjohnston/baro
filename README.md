# Baro

**Baro** helps you see what changed on a machine and which workloads were involved. It groups applications, services, builds, coding agents and their child processes. Workloads can be monitored without a terminal or agent session. The native desktop, terminal and command line share the same Rust monitoring engine.

| Interface | Start here | Current capabilities |
| --- | --- | --- |
| Desktop GUI | `baro-gui` | Inspect workloads, scrub history, manage hosts and lenses, open Quick-Glance and the HUD |
| Tray helper | `baro-tray` | Ambient non-GPU system tray / menu bar indicator launching `baro-gui --no-tray` on demand |
| Interactive TUI | `baro` | Monitor from a terminal, filter workloads, inspect history and edit hosts and lenses with the keyboard |
| Scriptable CLI | `baro --once --json` | Capture a snapshot without a display, manage hosts and lenses, and control the local daemon |

A busy machine can still be healthy. Baro shows utilization, waiting and errors alongside the workloads that were active at the time. Compare two samples to see what changed.

Local and remote machines share the same workspace. Background telemetry and historical backfill let you switch hosts and investigate past spikes, subject to the available history on each peer.

## Install

Choose Homebrew, a checksum-verified installer script, or a manual archive from [GitHub Releases](https://github.com/mattpjohnston/baro/releases).

### Homebrew (macOS Apple Silicon and Linux x86-64)

```sh
brew tap mattpjohnston/tap
brew install --cask mattpjohnston/tap/baro   # macOS desktop app plus baro and barod
brew install mattpjohnston/tap/baro          # Linux x86-64 binaries
```

Until Apple Developer ID signing lands, clear quarantine once on macOS before opening Baro from Finder.

```sh
xattr -dr com.apple.quarantine /Applications/Baro.app
```

### Installer scripts

Linux x86-64 and macOS Apple Silicon (verifies SHA-256 and installs `baro`, `barod`, `baro-gui`, `baro-tray`, and the bundled `baro-net-pair` pairing helper):

```sh
curl -fsSL https://raw.githubusercontent.com/mattpjohnston/baro/main/install.sh | sh
```

Pass `--no-desktop` on Linux to skip installing the `.desktop` launcher and icon, or `--install-service` to enable and start the per-user background `barod` service immediately.

Starting after `0.1.0-alpha.8`, Linux x86-64 releases also ship native `.deb`, `.rpm`, and `.AppImage` bundles on [GitHub Releases](https://github.com/mattpjohnston/baro/releases) (each with `baro`, `barod`, `baro-gui`, `baro-tray`, `baro-net-pair`, `baro.desktop`, and `baro.svg`, verified in `SHA256SUMS.txt`).

Windows 11 x64 (verifies SHA-256, installs `baro.exe`, `barod.exe`, `baro-gui.exe`, `baro-tray.exe`, and `baro-net-pair.exe` to `%LOCALAPPDATA%\Programs\Baro`, adds User `PATH`, and creates a Start Menu shortcut; set `$env:BARO_INSTALL_SERVICE="1"` to register the per-user logon task):

```powershell
irm https://raw.githubusercontent.com/mattpjohnston/baro/main/install.ps1 | iex
```

Windows builds are currently unsigned, so SmartScreen may warn on first run.

## Release status

Baro is in development. The [first downloadable alpha](https://github.com/mattpjohnston/baro/milestone/5) targets local monitoring on Linux, macOS and Windows. Each package should let someone use the desktop, terminal or command line independently. See the [release plan](PLAN.md#3-release-roadmap) for what still needs verification.

## First run and recovery

| Task | Desktop | Terminal | Command line |
| --- | --- | --- | --- |
| Check the version | Open **Search** with Ctrl+K (Cmd+K on macOS), type `about` and press Enter. | Press `?`. Use the arrow keys or Page Down to read the rest of the help. | Run `baro --version`, `baro-gui --version` and `barod --version`. |
| Check the local daemon | Press Ctrl+, (Cmd+, on macOS). Compare saved and active values. Escape discards edits. | Press `,` for Settings and `g` to reload. | Run `baro server status`. If the daemon is stopped, run `baro server start`. |
| Check a remote host | Open **Manage**, choose **Manage hosts** and select **Test connection**. | Press `h`, then `m` to check the saved connection. | Run `baro hosts check lab` with your host name. |

In the main desktop window, use Ctrl+= to enlarge text, Ctrl+- to reduce it and Ctrl+0 to reset it. Use Cmd on macOS. The adjustment lasts for this session. The sidebar folds away when the enlarged readings need room. Tab and Shift+Tab move between controls. Escape returns to the previous control or cancels an edit.

Baro checks the system contrast and motion preferences at launch and when the main window regains focus. Windows and Wayland also supply a text scale when available.

If Baro cannot connect at launch, it can sample locally. If the daemon stops, the last readings can stay on screen while Baro reconnects. Open local daemon settings with Ctrl+, (Cmd+, on macOS) on the desktop or `,` in the TUI. In either interface, press `s` to start, `x` to review a stop, or `r` to review a restart. Enter confirms and Escape cancels. Stopping or restarting clears the local daemon’s buffered history, including when you are looking at another host.

In a script, use `baro server start`, `baro server status`, `baro server stop`, `baro server restart`, `baro server install` (`--print` or `--json`), and `baro server uninstall` (`--json`). Restart requires a running daemon. `baro server install` configures a per-user `systemd --user` unit on Linux, a `launchd` LaunchAgent on macOS, or a non-elevated Task Scheduler logon task (`\Baro\barod` launching `baro-gui.exe --ensure-daemon`) on Windows; TUI Settings (`,`, `i`/`u`) and GUI Daemon settings (`Ctrl+,`/`Cmd+,`, **Enable at login** / **Disable service**) manage the same service.

In a terminal, `NO_COLOR=1 baro` keeps a marker beside the selected workload. For scripts and pipes use `baro --once` or `baro --once --json`. Diagnostics go to stderr.

A dash or gap means Baro has no reading. Check that the host provides the sensor and that the account running the collector has access. For example, an empty `gpus` array in a JSON snapshot means Baro has no GPU measurements. A reported utilization of 0% means the device was idle at that sample.

## Investigate a stall

Try the same simulated workload in all three interfaces. The example captures a storage stall during model training.

| Interface | Start | Investigate |
| --- | --- | --- |
| Desktop | `baro-gui --demo --demo-scenario ml` | Choose **Investigate peak** or press `X`. Right-click a trace to compare a particular moment. For an exact pair, pause on an earlier sample, press `P`, move right and press `C`. |
| Terminal | `baro --demo --demo-scenario ml` | Press `c` for the peak from live mode. For an exact pair, scrub back with `[`, pin with `p` and step forward with `]`. The comparison follows the cursor. Clear it with `P`. |
| CLI | `baro history --demo --peak --json` | Replay the same pair with `baro history --demo --from 1765320066000 --to 1765320080000 --json`. |

The peak comparison chooses a recorded sample representative of up to 30 seconds of preceding unconstrained activity. A Notice can be part of that period when investigating pressure. For a Notice alone, Baro looks for Healthy readings. With fewer than three eligible samples, it labels the fallback and uses the latest one. Check `baseline_period` for the range and count in automatic JSON comparisons. Manual pins and explicit timestamps always compare the exact pair.

For real data, run `baro history` to list samples retained by the local daemon. For a saved host, run `baro history --host lab --json`. A failed remote query never falls back to this machine. Use exact Unix millisecond timestamps from the listing. An unavailable timestamp, an empty history or a failed connection returns exit 1. Invalid option combinations return exit 2. Errors go to stderr. The comparison uses Default for a consistent baseline. A positive CPU delta means an increase in percentage points. A workload can span multiple cores. Changes show what coincided with the stall and cannot establish its cause. When process history is incomplete, only groups with matching retained members are compared.

### Automate with scripts and agents

`baro capabilities --json` describes the versioned automation contract: schemas, units, scopes, error codes and exit codes. `baro query --window 300 --json` returns `baro.query.v1` for a bounded range on one host, and `baro events` streams `baro.events.v1` NDJSON with resumable cursors, explicit gaps and a bounded buffer for slow readers. Both are read-only, accept `--host` and `--demo`, and include standalone workloads by default. `--session <tag>` or `--session self` narrows the scope and reports how each session was attributed (declared, inherited, inferred, standalone or unknown) and with what confidence. A filter that cannot be resolved explains why and exits 3 instead of widening. `baro --once --json` and `baro history --json` are unchanged.

Open **Getting started** in the desktop window and press `E` to explore an example stall without changing your history or pins. Press `?` in the terminal for keys or run `baro --help` for examples. **Appearance** controls light and dark palettes, density, glass and cursor feedback. Choose **Off** for instant transitions or launch with `BARO_REDUCE_MOTION=1`. Quick-Glance shows up to 60 readings ending at the selected sample.

## Reading the dashboard

- **Memory** shows the share of RAM in use. A machine can have 55% used and almost no memory pressure. On Linux, **Wait** shows the share of the last 10 seconds when some or all runnable work stalled for memory. The **pressure score** runs from 0 to 100. In JSON, `memory.used_pct` reports usage and the existing `memory.pressure_pct` field carries that score.
- **CPU** in the overview covers the whole machine. Workload CPU uses one logical core as 100%, so a parallel build can reach 240%.
- **Power** names the components reporting watts. A reading of `GPU 6W` covers only the GPU.
- **Network** adds receive and transmit rates. Isolated drops or errors produce a Notice. Sustained degradation on a known physical link can become Pressured. Inspect `network.evidence` for the interface, direction, interval counters and duration. The local counter fraction cannot establish end-to-end loss.
- **History** shows each trace and its peak over the retained span. The network peak is the higher of the drop and error rates because those counters can overlap. Read the resource rows for current values or the selected time while scrubbing. Missing GPU readings leave gaps.
- **Workloads** pair familiar names with project context, such as Codex · Baro. Where process metadata is readable, launching a VM with `BARO_WORKLOAD="Windows verification"` gives QEMU an explicit label. Without a label Baro cannot infer a VM's purpose. Inspect the workload for the underlying processes and path.

Readings update immediately. Live workload order tolerates small fluctuations and brief spikes so that rows are easier to follow. Pause to inspect a fixed sample.

## Workload lenses

Baro starts in **Default**, a stable general-purpose monitoring view. **Auto** adapts the view to the current workload. Optional presets for Development, Compute, Gaming and Server provide starting points for custom lenses. Use the desktop sidebar or command palette, or press `v` in the TUI to open the picker and `V` to cycle. Digits select the first nine visible lenses.

Choose **Manage** on the desktop. In the terminal, press `v` then `m` for lenses or `h` then `m` for hosts. Use `baro lenses` and `baro hosts` in scripts. All three edit the same local files and reload in running monitors without restarting. Unchanged connections stay active; editing a saved host’s endpoints reconnects that peer automatically, and removing the active saved host falls back cleanly to `local`. See [Editing lenses](LENSES.md#editing-lenses) for previews, shortcuts and per-host defaults.

All views consume the same normalized telemetry schema on Linux, macOS and Windows. Available metrics depend on OS APIs, hardware, drivers and process permissions. The Gaming HUD can operate with CPU and GPU telemetry while waiting for game frame timing.

## Diagnose a daemon and missing metrics

Read-only diagnostics (`baro.diagnostics.v1`) inspect a local or remote `barod` daemon and explain why metrics are missing, distinguishing available readings, unreachable daemons, stale cached data, unsupported sensors, insufficient permissions, and disabled providers. Diagnostics show daemon version, uptime, last sample age, collector errors, missing permissions, bounded redacted Baro logs, and recovery guidance. They never change settings or grants and never restart a service.

- **Desktop** — Choose **Diagnose host** from the command palette, the host switcher, or an unavailable metric detail. Filter logs live or refresh without leaving the view.
- **Terminal** — Press `d` in the host switcher (`h`) or inspector (`i`). Scroll with `j`/`k` or arrows, press `/` to filter logs, `r` to refresh, and Escape to close.
- **Command line** — `baro diagnose [<host>] [--json] [--socket <path>] [--tcp <addr>] [--demo] [--demo-scenario <scenario>]`. Exit `0` means healthy, `3` means degraded/stale/missing/partial, `1` means unreachable or denied, and `2` means usage error.

## Explain the current bottleneck

A shared deterministic 6-tier verdict (`baro.explain.v1`) checks OOM kills, RAM exhaustion/thrashing (or leaf cgroup memory pressure), storage saturation with read/write mix, CPU saturation (or leaf cgroup CPU throttling), and GPU bottlenecks before falling back to `Healthy headroom`. All surfaces share one effective health state and headline (`banner_verdict`: `OOM kill` first, then any higher-severity or specialized lens anomaly, then the 6-tier verdict). It stays strictly read-only and never starts `barod`.

- **Desktop** — The header health banner, Quick-Glance popover, and HUD render the active verdict alongside specialized frame-pacing, I/O-limited GPU, GPU throttling, IRQ, and network alerts.
- **Terminal** — The fixed single-line status banner renders the same verdict across wide, compact, and narrow split panes while keeping healthy baselines quiet.
- **Command line** — `baro explain [<host>] [--socket <path>] [--tcp <addr>] [--demo [--demo-scenario ml|agents|gaming] [--peak]] [--one-line | --json]`. `--one-line` and the first text line match the TUI/GUI banner (appending `(stale)` for samples older than 10s), and full text adds a `Verdict` line when a higher-severity or specialized anomaly leads. Exit `0` emits a verdict, `1` indicates an unreachable daemon or collection error, and `2` indicates invalid arguments or an unknown host.

## Read-only MCP access (opt-in)

Baro ships an opt-in, strictly local, read-only stdio MCP adapter exposing exactly four redacted tools: `baro.diagnose`, `baro.history_summary`, `baro.hardware_sizing`, and `baro.cgroup_top`. Zero grants exist by default, zero network listeners open, `barod` is never autostarted, and no shell, write, process-control, grant-mutation, or remote-host operations exist. Only salted SHA-256 token hashes are stored in `mcp_grants.json` (`0o600`, symlink-rejected, excluded from `baro.settings_backup.v1`), and revocation takes effect on the next MCP request even on an already-running stdio session.

- **Desktop** — Press `M` or choose **MCP read-only access** from the Command Palette to create scoped grants (one-time token copy), revoke grants, or prune inactive entries.
- **Terminal** — Press `M` to manage grants (`1`-`4` toggle tools, `e` label, `t` TTL, `n` create, `x` revoke, `X` revoke all, `p` prune, `Esc`/`M` close).
- **Command line** — `baro mcp status [--json]`, `baro mcp grant create --label <name> [--tools diagnose,history_summary,hardware_sizing,cgroup_top] [--ttl-secs <secs>] [--json]`, `baro mcp grant list|revoke <id>|revoke-all|prune`, and `BARO_MCP_TOKEN="..." baro mcp serve` (or `--token-file <0600-path>`).

## Hardware sizing and 30-day history

When running as the default local daemon (or when passed `--rollup-db <path>`), `barod` persists bounded 30-day rollups (`10s` for 48h, `1m` for 7d, `5m` for 30d, top leaf cgroups, and pressure/OOM events) in a local SQLite WAL database (`0o600`, 32 MiB cap). Pass `--no-rollup-db` to disable persistence. All three interfaces render the same `baro.sizing.v1` report:

- **Desktop** — Click **Sizing** in the toolbar, press `S`, or choose **Hardware sizing report** from the command palette. Switch between `48h`, `7d`, and `30d` or refresh without leaving the workspace.
- **Terminal** — Press `S` to open Hardware sizing (`2` `48h`, `7` `7d`, `3` `30d`, `j`/`k` scroll, `r` refresh, `Esc`/`S` close).
- **Command line** — `baro sizing [--window 48h|7d|30d | --from <MS> --to <MS>] [--cgroup <PATTERN>] [--db <PATH>] [--demo] [--demo-scenario ml|agents|gaming] [--json]`. Use `--from`, `--to`, and `--cgroup` (exact path, substring, or `*` glob) to correlate a workload or run against host pressure.

## Back up and move settings

A versioned backup (`baro.settings_backup.v1`) carries client preferences, lenses, per-host lens choices and the saved hosts you pick. It never carries daemon settings, pairing keys or `pair://` trust, access grants, device policy, tokens, `unix://` socket paths or telemetry. Importing writes local files only and marks newly restored hosts inactive until you enable them (`baro hosts enable <label>`, `c` in TUI Manage hosts, or **Connect** in GUI Manage hosts). Editing, renaming or pairing over an imported route keeps the host inactive. Importing never runs remote operations or imports device trust. Pair again on the new machine for `pair://` routes.

- **Desktop** — Choose **Back up or restore settings** in the command palette or the **Manage** window. Pick sections and hosts, enter a file path, preview changes and conflicts, then confirm or cancel.
- **Terminal** — Press `b`. Tab moves between rows, Space toggles the mode, sections and hosts, Ctrl+U clears the file path, Enter exports or loads and previews, `p` changes the conflict policy, `y` restores and Escape cancels.
- **Command line** —
  - `baro backup export --file <path> [--include <sections>] [--hosts <labels>] [--force] [--json]`
  - `baro backup validate --file <path> [--json]`
  - `baro backup preview --file <path> [--include <sections>] [--hosts <labels>] [--on-conflict fail|skip|overwrite] [--json]`
  - `baro backup restore --file <path> --yes [--include <sections>] [--hosts <labels>] [--on-conflict fail|skip|overwrite] [--json]`
  Exit 3 means conflicts or missing lenses block the restore and nothing changed.

## Daemon settings

This development revision uses protocol v4 for network evidence. Install matching clients and daemon on each peer. If upgrading from v3, stop the old daemon with the old client when ready to lose its in-memory history.

The sampling interval and history capacity belong to the local `barod`, even while you view a remote host. All three interfaces use the same settings. Saving leaves the current daemon running. **Restarting clears its in-memory history** and applies the saved values.

- **Desktop** — Press Ctrl+, (Cmd+, on macOS) or choose Local daemon settings in the command palette. Edit the fields, save, then choose Restart daemon and confirm. Open **Appearance and motion** from the toolbar, Settings menu or command palette for shared client presentation preferences and desktop window density.
- **Terminal** — Press `,` to open Settings. Tab switches fields, Ctrl+U clears a field, Enter saves and Escape cancels. Press `r` to review the restart warning and Enter to confirm. Press `p` inside Settings (or `a` from the dashboard) to edit shared client preferences and independent terminal colors.
- **Command line** — Start the daemon if needed with `baro server start`. Inspect the saved and active values before and after a restart. Inspect, edit or reset shared client preferences with `baro prefs show`, `baro prefs set` and `baro prefs reset` (supporting `--json`).

```sh
baro server config show --json
baro server config set --tick-ms 500 --history-frames 900
baro server restart --json
baro server config show --json
```

At 500 ms per sample, 900 frames hold about 7 minutes and 30 seconds once the buffer fills. To restore 1,000 ms and 900 frames, choose Defaults and save in the desktop, press `d` then Enter in the TUI, or run `baro server config reset`. Restart when ready. If the daemon is stopped, the next start uses the saved settings.

Direct `barod --tick-ms` and `--history-frames` arguments override the saved values for one run. The client’s `--tick-ms` does not change the daemon. If `daemon.json` is invalid, repair the file at the reported path or move it aside to restore defaults. Baro preserves the file on errors.

**Remote hosts.** Use `baro -S lab --once --json` for a snapshot from a configured host named `lab`. Monitoring options such as `-S` and `--peer` cannot precede `server`, `hosts` or `lenses`. Use `baro hosts add lab tcp://lab:47621` to save an endpoint. To change an existing label, repeat the command with `--replace` and the full ordered list of endpoints. Use `baro hosts list` to inspect the registry and `baro hosts remove lab` to forget a connection.

The host commands accept `--json`. The registry listing and add response include the configured endpoints. Treat them as private. Run `baro hosts check lab --json` to see the responding host ID, transport, round-trip time and retained sample count. Omit the label to check every enabled host. Restored hosts that are still inactive are listed as skipped. If a probe fails, the command still prints the results and returns exit 1. Invalid arguments return exit 2.

Post-quantum peer pairing (`baro pair`) and remote daemon configuration (`#31`) work across Linux, macOS, and Windows using the bundled `baro-net-pair` helper managed automatically by `barod` (zero outbound connections when idle). Grants default to read-only monitoring; opt into `remote-config` explicitly when pairing to manage a remote daemon:

```sh
baro pair open --scope remote-config
baro server status --host lab --json
baro server config set --host lab --tick-ms 500 --history-frames 900 --json
baro server restart --host lab --confirm-restart --json
```

In the desktop app, choose **Manage hosts -> Daemon settings** (or press `c` in the TUI host switcher `h`) and toggle scope with `t` under Pair & access grants. Unauthenticated `tcp://` and `ssh://` endpoints remain read-only and reject remote configuration. Beta 1 adds remote installation and updates. Host lists and lenses are local by default.

## Planned workflows

Alpha 2 adds a fleet overview, remote diagnostics, portable settings backups, workload queries with optional session filters, scoped events and redacted incident reports. Beta 1 lets terminals, IDEs and automation tools associate workloads with sessions through a [shared interface](ARCHITECTURE.md#session-associations). It also adds optional settings sync, alerts, capacity advice and an optional read-only MCP adapter. Beta 2 compares repeated runs and delegated work across hosts. Local monitoring stays usable offline without a model. Version 1.0 adds separately authorized local and remote process controls. The [roadmap](PLAN.md#later-releases) covers the desktop, terminal and command-line workflows for each.

## Platform support

| Platform | Native GUI | Native collector | Remaining verification and gaps |
| :--- | :--- | :--- | :--- |
| Linux | wgpu (Vulkan preferred, GL fallback) | procfs, PSI, DRM/sysfs/hwmon for compatible GPUs, optional NVIDIA NVML | Opt-in game frame timing, additional GPU/driver coverage, compositor-specific HUD behavior |
| macOS | Metal | Mach memory/CPU, libproc process trees and physical footprint, IOReport/SMC/IOKit for Apple Silicon power, thermals and GPU metrics | Opt-in Metal game frame timing |
| Windows | Direct3D 11 | Win32/NT CPU, memory and processes, PDH, IP Helper, DXGI, optional NVIDIA NVML and PresentMon | Windows 11 VM for alpha workflows, physical desktop for beta graphics, GPU and PresentMon checks |

The Windows collector has passed its native CI contract test, including process metadata collection on a real Windows runner. The unpublished alpha.4 ZIP passed the scoped Windows 11 VM checks. Changes since that build still need clean-machine verification. Both alphas require working desktop, terminal and scripted workflows in a clean Windows 11 VM. Beta adds physical graphics and gaming tests. Stable requires both environments. Linux and macOS game frame providers are planned.

See the [technology and target policy](PLAN.md#technology-choices-and-release-targets) and [planned builds](PLAN.md#native-regression-and-qualification) for the first release.

## Documents

- [docs/DESIGN.md](docs/DESIGN.md) — Product principles, visual system, layouts, and interaction design.
- [ARCHITECTURE.md](ARCHITECTURE.md) — Workload identity, evidence, agent integration and privacy boundaries.
- [PLAN.md](PLAN.md) — Architecture, implementation status, outstanding milestones and verification goals.
- [LENSES.md](LENSES.md) — View configuration and management.
- [Interaction study](INTERACTION_STUDY.md) — Workspace decisions, settings previews and cursor experiments.
- [desktop-study.html](desktop-study.html) — Approved desktop design. Open locally to try the history cursor, appearance and lens controls with sample data.
- [mockup.html](mockup.html) — Earlier desktop, terminal and Gaming HUD exploration.

## Development

Enable the repository git hooks once on a fresh clone, then run the full verification gate.

```bash
git config core.hooksPath .githooks
./scripts/check
```

The check builds all four executables under `target/release`. To run a local Linux build from any directory, install them together in a directory on your `PATH`. The following commands replace any previous copies in that directory.

```bash
install -d "$HOME/.local/bin"
install -m 755 target/release/{baro,barod,baro-gui,baro-tray} "$HOME/.local/bin/"
```

Try the desktop, interactive terminal and CLI with simulated telemetry without installing them.

```bash
cargo run --release -p baro-gui -- --demo-multi-host
cargo run --release -p baro-tui -- --demo-multi-host
cargo run --release -p baro-tui -- --demo --once --json
```
