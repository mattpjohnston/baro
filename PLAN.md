# Baro Implementation Plan & Architecture

## 1. Tech Stack & Workspace Structure

Baro is organized as a **Rust workspace** (targeting Rust `1.100+` / 2024 edition) where telemetry collection, historical ring buffers, workload grouping, and lens evaluation live once in shared libraries and power both the TUI and native GUI.

```text
baro/
├── Cargo.toml
├── crates/
│   ├── baro-core/         # Snapshot schema, HistoryStore, workload grouper, action registry, lens engine
│   ├── baro-collectors/   # OS-gated telemetry backends (Linux, macOS, Windows) behind Collector trait
│   ├── baro-tui/          # Ratatui + crossterm terminal UI (primary local & SSH binary)
│   ├── baro-gui/          # Standalone GPUI (Metal/Vulkan/DX12) + GPUI Kit 120 fps desktop app
│   └── barod/             # Always-on collector & mesh stream daemon (Unix socket / SSH stdio / Tailscale)
```

### Crate Responsibilities

#### `crates/baro-core`
- **Normalized Snapshot Schema (`SystemSnapshot`):** Typed, allocation-lean structs for host metadata, CPU (aggregate + per-core/cluster), Memory (active, cached, wired, compressed, swap, pageouts, OS pressure), GPU/Accelerators (compute %, VRAM, power, temp, clocks, throttle flags, ECC, per-PID VRAM/engine ms), Frame Pacing (frametime, GPU Busy, 1%/0.1% lows), Storage I/O, Network, and raw Process records.
- **Lock-free Ring Buffer (`HistoryStore`):** Pre-allocated circular buffer storing 5–15 minutes of 1 Hz snapshots (`300`–`900` frames) in a few megabytes of RAM, enabling zero-copy time-travel scrubbing (`Space`, `[` / `]`, or GUI drag).
- **Workload & Process-Tree Grouper:** Collapses flat PIDs into logical workloads by parent session, generic pane/session metadata (`session_tag` from `BARO_WORKLOAD`, `TMUX_PANE`, `ZELLIJ_SESSION_NAME`, or `REX_BLOCK`), working directory (`cwd`), or cgroup/container. Maintains anti-jitter hysteresis and state classification (`Pressured`, `Active`, `Idle`).
- **Lens & Anomaly Evaluator:** Computes Brendan Gregg USE states, Linux dataloader-starvation rules (`GPU util dip` + `CPU/IO PSI rise`), macOS swap-thrashing alerts, and Windows CPU-bound vs. GPU-bound frame-time deltas.

#### `crates/baro-collectors`
OS-gated telemetry implementations (`#[cfg(target_os = "...")]`) hidden behind a clean `Collector` trait so downstream crates compile cleanly anywhere:
- **Linux (`target_os = "linux"`):**
  - Direct `/proc` parsing (`/proc/stat`, `/proc/meminfo`, `/proc/diskstats`, `/proc/net/dev`, `/proc/<pid>/*`) with reused scratch buffers—zero subprocess spawning.
  - `/proc/pressure/{cpu,memory,io,irq}` for kernel PSI (`some` / `full` avg10/avg60/avg300).
  - **AMD / Intel GPUs without root:** Direct DRM `fdinfo` (`/proc/<pid>/fdinfo/<fd>`) for per-process engine time & VRAM, plus `sysfs` (`drm/card*/device/*`, `gpu_metrics`) and `hwmon` for edge/junction temps, power, clocks, and fans.
  - **NVIDIA GPUs:** `nvml-wrapper` with dynamic `libnvidia-ml.so` loading so binaries run identically on machines without NVIDIA drivers.
- **macOS (`target_os = "macos"`):**
  - **Sudoless Apple Silicon telemetry:** `macmon` / `IOReport` (`AppleCLPC`) + `SMC` + `IOKit` for P-core/E-core cluster frequencies and residency, GPU & ANE wattage, DRAM bandwidth, fan RPM, and die temperatures without `sudo`.
  - **Real Memory Pressure:** `mach` `vm_statistics64` for active, wired, compressed RAM, swap usage, pageout velocity, and kernel memory pressure level.
  - **Process Trees & Footprints:** `libproc` (`proc_pidinfo`, `proc_pid_rusage`) for true `ri_phys_footprint`, parent PID chain, working directory (`cwd`), and open FD/socket counts.
- **Windows (`target_os = "windows"`):**
  - **Frame Pacing & Gaming Telemetry:** Intel `PresentMonAPI2` SDK via FFI (`libloading` over `PresentMonAPI2Loader.dll` / `PresentMonAPI2.dll`) for per-frame `Frametime (ms)`, `GPU Busy (ms)`, sliding-window `1%` & `0.1%` lows, and GPU sensor telemetry.
  - **Fallbacks & Hardware:** DXGI / `D3DKMT` + dynamically loaded `nvml-wrapper` when PresentMon Service is absent.
  - **System & Processes:** Win32 / PDH APIs (`GetSystemTimes`, `GlobalMemoryStatusEx`, process snapshots, disk/network counters).

#### `crates/baro-tui`
- Built on **`Ratatui`** + **`crossterm`** with differential cell rendering (fast over SSH and local terminals).
- Responsive breakpoints: Full (`>= 100×30`), Compact (`80×24`), and Narrow Split (`< 70 cols`) for terminal split panes.
- `inherit-terminal` default theme plus `baro-dark` / `baro-daylight` and **Ghostty / iTerm2-compatible theme file import**.
- Optional Kitty graphics / Sixel enhancement for high-DPI Pressure Ribbon rendering in supported terminals (such as Ghostty or Kitty), falling back automatically to crisp Unicode block characters.

#### `crates/baro-gui`
- Built on standalone **`GPUI`** (`gpui.rs`, Apache-2.0) and **`GPUI Kit`** (`gpui-component` for virtualized `DataTable`, GPU-rendered line/area charts, and command palette).
- Native Metal (macOS), Vulkan (Linux), and DirectX 12 (Windows) rendering targeting a locked 120 fps.
- Implements the collapsible Hosts/Lenses rail, interactive time-scrubbing Pressure Ribbon, anti-jitter virtualized workload table with hover-freeze, detail inspector drawer, **`comfortable` vs. `compact` density**, inactive window dimming, Ghostty/iTerm2 theme import, a global-hotkey **Quick-Glance floating layer**, and a translucent click-through Gaming HUD overlay window on Windows.

#### `crates/barod` & Cross-Host Transport
Like Rex, `baro` treats localhost and remote machines identically through a unified **`HostSource`** trait in `baro-core`, backed by `barod` (the always-on collector and history daemon):
- **Always-on background capture (`--autostart`):** `baro` starts a missing local `barod` automatically on first launch (`--autostart`, default `true`), or runs persistently at boot via `baro server install`. `barod` maintains a continuous **15–60 minute `HistoryStore`** even when zero UI windows are open, so spikes are already recorded when you open the app.
- **Ordered multi-endpoint resolution & Home-synced host registry:** `baro hosts add LABEL ENDPOINT... --icon NAME` stores your peer list on a designated home server so every device sees the same hosts, queues offline edits when away, lets local host definitions override home, and resolves endpoints in order (`unix://` skipped when absent on a host → Tailscale node → `ssh://` stdio).
- **Zero-friction transports:**
  - *Local Unix socket / named pipe:* Shared `barod` socket so multiple GUI and TUI instances reuse one collector.
  - *SSH stdio (`barod --stdio`) & bootstrap:* Zero open ports or firewall changes; `baro server install ssh://HOST` deploys/enables `barod` remotely.
  - *Tailscale / QUIC + mTLS mesh:* Built-in node lifecycle (`baro server tailscale on|pair|login` with QR pairing or `--auth-key-file`), roaming smoothly across laptop sleep/wake.
- **Delta framing & zero-gap backfill:** Streams compact binary deltas (`postcard` / `rkyv`) at **~1–3 KB/s steady-state per peer at 1 Hz** (~600 KB–2 MB RAM per peer locally). Reconnecting clients send `RequestBackfill { since_ts }` so the Pressure Ribbon stays continuous across sleep/wake.
- **Self-documenting RPC, NDJSON events & safety policy:** `barod` exposes dynamic schemas (`baro api`), line-flushed anomaly events (`pressure_entered`, `dataloader_starved`, `cpu_bound_stutter`, `oom_risk`, `throttle_started`), and an explicit **`baro server policy`** safety boundary where remote peer streams are **read-only telemetry by default** (`allow_remote_signals = false` unless explicitly opted in).

### CLI & Control Surface (Rex-Inspired Grammar)

```text
baro                              # Open TUI on localhost (--autostart barod if missing)
baro gui                          # Open native 120 fps GPUI desktop app
baro -S linux-ml                  # Open TUI focused directly on peer host linux-ml
baro hosts [list|add|edit|remove|check]
baro server [start|stop|status|install|uninstall|tailscale|policy|logs]
baro api [list|describe|call]     # Self-documenting server RPC introspection
baro events [--json] [-S HOST]    # Line-buffered NDJSON anomaly & state stream
baro actions [--json]             # Unified server + client action catalog
baro -C <client> do <action>      # Drive a running GUI/TUI window programmatically
baro config [check|reload]        # Declarative config.toml + Ghostty/iTerm2 theme reload
```

---

## 2. Performance & Resource Footprint Budgets

A system monitor must never measurably perturb the workloads it observes:

| Metric | Target Budget | Notes |
| :--- | :--- | :--- |
| **Collector CPU Overhead** | `< 0.5%` of 1 core at `1 Hz` | Default `1 Hz` tick; optional `5 Hz` / `10 Hz` burst rate in Gaming Lens |
| **TUI Memory Footprint** | `< 15 MB` RSS | Includes 5-minute (`300`-frame) `HistoryStore` |
| **GUI Memory Footprint** | `< 40 MB` RSS | Native GPUI + Vulkan/Metal/DX12 buffers, no browser engine |
| **Peer Mesh Bandwidth** | `~1–3 KB/s` per peer | Delta-compressed binary snapshots at `1 Hz` |
| **Peer Ring Memory** | `~600 KB` RAM per peer | Pre-warmed 5-minute history for `< 8 ms` instant host switch |
| **TUI Startup to First Paint** | `< 30 ms` | Immediate first frame before optional sensor enrichment completes |
| **GUI Startup to Window Paint** | `< 150 ms` | Cached font atlas and immediate initial snapshot render |

---

## 3. Phased Milestones & Verification Plan

### M0 — Workspace & Core Schema
- Initialize Cargo workspace (`Cargo.toml` + crate stubs).
- Define `SystemSnapshot`, `HistoryStore` ring buffer, workload tree grouper, hysteresis/attention state classifier, `HostSource` trait, and lens view-models in `baro-core`.
- **Verification:** `cargo test -p baro-core` covering ring-buffer wraparound, time-scrubbing lookups, multi-process agent tree grouping, and hysteresis stability.

### M1 — Linux Collector + `Ratatui` TUI MVP
- Implement Linux `/proc`, `/proc/pressure/*` (PSI), `hwmon`, AMD `sysfs` + DRM `fdinfo`, and dynamic `nvml-wrapper` collectors in `baro-collectors` behind `HostSource`.
- Build `baro-tui` with the calm borderless theme, Ghostty-compatible theme file importer (`--theme-file`), responsive breakpoints, `Auto`, `Agents`, `ML & Compute`, and `Gaming` lenses, `Space` / `[` / `]` time-travel scrubbing, and generic multiplexer/terminal `session_tag` grouping.
- **Verification (Live on Local Linux Box):** Run on the local **AMD Ryzen 7 5800X3D + Radeon RX 6800 / 6800 XT / 6900 XT** workstation under synthetic CPU, disk I/O, and GPU compute loads; confirm real PSI readings, AMD GPU VRAM/power/junction temps, per-process DRM attribution, and `< 0.5%` CPU / `< 15 MB` RSS overhead.

### M2 — `GPUI` Native Desktop App
- Build `baro-gui` with the Dark Instrument (`#121417`) and Daylight (`#F5F6F8`) token systems, Ghostty/iTerm2 theme import, `comfortable`/`compact` density, inactive dimming, Quick-Glance floating layer, collapsible left rail, interactive high-DPI Pressure Ribbon, virtualized anti-jitter workload table, detail inspector drawer, and `Cmd/Ctrl+K` command palette.
- **Verification:** Launch natively via Vulkan on Linux (Wayland/X11); verify smooth 120 fps scrubbing, hover-freeze behavior, resize responsiveness, and `< 40 MB` RSS.

### M3 — macOS Collector & Agents Lens
- Implement sudoless `IOReport` (`AppleCLPC`) + `SMC` + `IOKit` + `vm_statistics64` + `libproc` collectors on macOS.
- Enable the **Agents Lens** (P/E cluster + GPU + ANE watts, compressed/pageout memory pressure, session/`cwd`/pane-tag process-tree rollups, one-key kill-tree).
- **Verification:** Test on Apple Silicon MacBook running 10–15 concurrent coding agent trees; verify zero `sudo` prompts, accurate `phys_footprint` sums, and Metal GPUI rendering.

### M4 — Windows Collector, Gaming Lens & Cross-Host Mesh (`barod`)
- Implement Windows Win32/PDH + DXGI/`nvml-wrapper` + `PresentMonAPI2` FFI collector and **Gaming Lens** (`Frametime`, `GPU Busy`, `1%` / `0.1%` lows, hotspot thermals, throttle flags, translucent click-through HUD overlay).
- Implement `barod` delta streaming + `RequestBackfill` over SSH stdio (`barod --stdio`) and Tailscale/QUIC, wiring live peer background streams into the GUI left rail and TUI host switcher.
- **Verification:** Test on Windows gaming PC during live DirectX/Vulkan workloads; stream `linux-ml` + `win-gaming` simultaneously into the MacBook GPUI rail and confirm `< 8 ms` instant host switching and zero-gap reconnect backfill.

---

## 4. Key Technical Risks & Mitigations

| Risk | Impact | Mitigation |
| :--- | :--- | :--- |
| **`GPUI` pre-1.0 API churn** | Upstream `gpui.rs` / `gpui-component` breaking changes during active development | Pin exact crate revisions in `Cargo.lock` / workspace deps, and isolate all GPUI types inside `crates/baro-gui` behind pure view-model structs exported by `baro-core`. |
| **macOS private `IOReport` symbol shifts** | OS updates can rename or hide `AppleCLPC` channel IDs or private `dyld` symbols | Resolve symbols dynamically with defensive bounds checks; fall back gracefully to public `mach` (`vm_statistics64`, `host_processor_info`) and `IOKit` sensors so Baro never panics or demands `sudo`. |
| **Windows `PresentMonService` absence** | Target machine may not have Intel PresentMon Service installed or running | Load `PresentMonAPI2Loader.dll` dynamically via `libloading`; when unavailable, fall back cleanly to DXGI/D3DKMT + `nvml-wrapper` + PDH and clearly surface `"PresentMon unavailable (install service for frametime / GPU Busy)"` in the UI. |
| **Multi-platform build dependencies** | Compiling OS-specific FFI (`IOReport`, `PresentMon`, `drm`) breaking cross-platform builds | Strictly gate each backend module with `#[cfg(target_os = "...")]` and zero compile-time C SDK links for optional vendor libraries (always dynamic `libloading`). |
