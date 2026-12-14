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
│   ├── baro-gui/          # Standalone pure-GPUI (Metal/Vulkan/DX12) 120 fps desktop app
│   └── barod/             # Always-on collector & mesh stream daemon (Unix socket / SSH stdio / Tailscale)
```

### Crate Responsibilities

#### `crates/baro-core`
- **Normalized Snapshot Schema (`SystemSnapshot`):** Typed, allocation-lean structs for host metadata, CPU (aggregate + per-core/cluster), Memory (active, cached, wired, compressed, swap, pageouts, OS pressure), GPU/Accelerators (compute %, VRAM, power, temp, clocks, throttle flags, ECC, per-PID VRAM/engine ms), Frame Pacing (frametime, GPU Busy, 1%/0.1% lows), Storage I/O, Network, and raw Process records.
- **Lock-free Ring Buffer (`HistoryStore`):** Pre-allocated circular buffer storing 5–15 minutes of 1 Hz snapshots (`300`–`900` frames) in a few megabytes of RAM, enabling zero-copy time-travel scrubbing (`Space`, `[` / `]`, or GUI drag).
- **Workload & Process-Tree Grouper:** Collapses flat PIDs into logical workloads by parent session, generic pane/session metadata (`session_tag` from `BARO_WORKLOAD`, `TMUX_PANE`, `ZELLIJ_SESSION_NAME`, or `REX_BLOCK`), working directory (`cwd`), or cgroup/container. Maintains anti-jitter hysteresis and state classification (`Pressured`, `Active`, `Idle`).
- **Lens & Anomaly Evaluator:** Computes Brendan Gregg USE states, cross-platform dataloader-starvation rules (`GPU util dip` + host CPU/IO/storage pressure rise), swap/memory-pressure thrashing alerts, and CPU-bound vs. GPU-bound frame-time deltas across all three operating systems.

#### `crates/baro-collectors`
OS-gated telemetry implementations (`#[cfg(target_os = "...")]`) hidden behind a clean `Collector` trait so downstream crates compile cleanly and power all four lenses (`Auto`, `Agents`, `ML & Compute`, `Gaming`) anywhere:
- **Linux (`target_os = "linux"`):**
  - Direct `/proc` parsing (`/proc/stat`, `/proc/meminfo`, `/proc/diskstats`, `/proc/net/dev`, `/proc/<pid>/*`) with reused scratch buffers—zero subprocess spawning.
  - `/proc/pressure/{cpu,memory,io,irq}` for kernel PSI (`some` / `full` avg10/avg60/avg300) and `session_tag` / `cwd` / cgroup agent tree rollups.
  - **AMD / Intel GPUs without root:** Direct DRM `fdinfo` (`/proc/<pid>/fdinfo/<fd>`) for per-process engine time & VRAM, plus `sysfs` (`drm/card*/device/*`, `gpu_metrics`) and `hwmon` for edge/junction temps, power, clocks, and fans.
  - **NVIDIA GPUs:** `nvml-wrapper` with dynamic `libnvidia-ml.so` loading so binaries run identically on machines without NVIDIA drivers.
  - **Frame Pacing (`FrameMetrics`):** Opt-in lightweight Vulkan/OpenGL present-timing layer (`baro-frame-layer` / MangoHud-compatible shm/pipe using `vkQueuePresentKHR`, `VK_EXT_present_timing`, and Wayland `wp_presentation`) delivering `Frametime`, `GPU Busy`, and `1%` lows to Gaming Lens identically on Linux.
- **macOS (`target_os = "macos"`):**
  - **Sudoless Apple Silicon telemetry:** `IOReport` (`AppleCLPC`) + `SMC` + `IOKit` for P-core/E-core cluster frequencies and residency, GPU & ANE wattage, DRAM bandwidth, fan RPM, and die temperatures without `sudo`.
  - **Real Memory Pressure:** `mach` `vm_statistics64` for active, wired, compressed RAM, swap usage, pageout velocity, and kernel memory pressure level.
  - **Process Trees, Compute & Frame Pacing:** `libproc` (`proc_pidinfo`, `proc_pid_rusage`) for true `ri_phys_footprint`, parent PID chain, working directory (`cwd`), and open FD/socket counts, paired with zero-TCC `IOAccelerator` `AppUsage` (`accumulatedGPUTime` / `lastSubmittedTime`) + opt-in Metal drawable/HUD pacing for ML & Compute and Gaming lenses without triggering Screen Recording permissions.
- **Windows (`target_os = "windows"`):**
  - **Frame Pacing & Gaming Telemetry:** Intel `PresentMonAPI2` SDK via FFI (`libloading` over `PresentMonAPI2Loader.dll` / `PresentMonAPI2.dll`) for per-frame `Frametime (ms)`, `GPU Busy (ms)`, and sliding-window `1%` lows.
  - **Compute, Fallbacks & Hardware:** DXGI / `D3DKMT` + dynamically loaded `nvml-wrapper` for per-process VRAM/utilization across ML & Compute and Gaming fallbacks.
  - **System & Agent Trees:** Win32 / Job Object / PDH APIs (`GetSystemTimes`, `GlobalMemoryStatusEx`, process snapshots, `WorkingSetPrivate`, commit pressure, disk/network counters) powering Agents and Auto lenses.

#### `crates/baro-tui`
- Built on **`Ratatui`** + **`crossterm`** with differential cell rendering (fast over SSH and local terminals).
- Responsive breakpoints: Full (`>= 100×30`), Compact (`80×24`), and Narrow Split (`< 70 cols`) for terminal split panes.
- `inherit-terminal` default theme plus `baro-dark` / `baro-daylight` and **Ghostty `key = value` theme file import**.
- Optional Kitty graphics / Sixel enhancement for high-DPI Pressure Ribbon rendering in supported terminals (such as Ghostty or Kitty), falling back automatically to crisp Unicode block characters.

#### `crates/baro-gui`
- Built on standalone pure **`GPUI`** (`gpui` / `gpui_platform` `0.3.0`, Apache-2.0) primitives with zero browser/WebView runtime or third-party widget-kit dependency.
- Native Metal (macOS), Vulkan (Linux), and DirectX 12 (Windows) rendering targeting a locked 120 fps. Defaults to `runtime-shaders` (`gpui_platform/runtime_shaders`) so Command Line Tools Macs compile Metal shaders cleanly without requiring full Xcode (`--no-default-features` remains available for AOT `.metallib` release packaging).
- Implements the collapsible Hosts/Lenses rail, interactive time-scrubbing Pressure Ribbon, anti-jitter workload table with hover-freeze, detail inspector drawer, **`comfortable` vs. `compact` density**, inactive window dimming (with immediate background-peer alert wakeup), Ghostty theme import, and `Cmd/Ctrl+K` command palette in **M2a**, plus a global-hotkey **Quick-Glance floating layer**, native cross-platform **Menu Bar / System Tray integration** (`NSStatusItem` on macOS, `StatusNotifierItem` / D-Bus on Linux, `Shell_NotifyIcon` on Windows), and the **cross-platform translucent click-through Gaming HUD overlay** (Wayland `zwlr_layer_shell_v1` / X11 shape on Linux, `NSPanel` with `ignoresMouseEvents` on macOS, `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE` on Windows) in **M2b**.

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
- **Rex-style automatic updates, channels & rolling compatibility:** Supports three release channels (`stable`, `preview`, `snapshot`) and configurable client automation (`notify`, `download`, `install`) switchable via GUI Settings, Command Palette, `config.toml`, or CLI (`baro update`). Clients display a calm, non-modal update indicator when a verified build is ready for one-click restart and relaunch (Sparkle on macOS; Ed25519-signed atomic self-update on Linux and Windows). Idempotent `install.sh --channel ...` (Linux/macOS), `install.ps1` / WinGet (Windows), native packages, and `baro server update [ssh://HOST]` upgrade and auto-restart `barod` (`systemd` / `launchd`) while checkpointing and reloading the recent `HistoryStore` ring (`0o600`) for gapless Pressure Ribbons. Clients and peers negotiate protocol revision ranges (`min_protocol_version..=max_protocol_version`) on `Hello` so rolling updates never drop active streams.

### CLI & Control Surface (Rex-Inspired Grammar)

```text
baro                              # Open TUI on localhost (--autostart barod if missing)
baro gui                          # Open native 120 fps GPUI desktop app
baro -S linux-ml                  # Open TUI focused directly on peer host linux-ml
baro hosts [list|add|edit|remove|check]
baro server [start|stop|status|update|install|uninstall|tailscale|policy|logs]
baro update [check|apply|channel|automation] # Manage release channels and signed self-updates
baro api [list|describe|call]     # Self-documenting server RPC introspection
baro events [--json] [-S HOST]    # Line-buffered NDJSON anomaly & state stream
baro actions [--json]             # Unified server + client action catalog
baro -C <client> do <action>      # Drive a running GUI/TUI window programmatically
baro config [check|reload]        # Declarative config.toml + Ghostty theme reload
```

---

## 2. Performance & Resource Footprint Budgets

A system monitor must never measurably perturb the workloads it observes:

| Metric | Target Budget | Notes |
| :--- | :--- | :--- |
| **Collector CPU Overhead** | `< 0.5%` of 1 core at `1 Hz` | Default `1 Hz` tick; optional `5 Hz` / `10 Hz` burst rate in Gaming Lens |
| **TUI Memory Footprint** | `< 15 MB` RSS | Includes 5-minute (`300`-frame) `HistoryStore` |
| **GUI Memory Footprint** | `< 40 MB` RSS | Native GPUI + Vulkan/Metal/DX12 buffers, no browser engine (M2a baseline: `~100 MB` macOS Metal, `~200 MB` Linux Sway/Vulkan incl. GPU driver/wgpu buffers; profile & trim in M2b) |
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

### M2a — Pure-`GPUI` Core Desktop App (Implemented)
- Build `baro-gui` on pure `gpui` / `gpui_platform` (`0.3.0`) primitives with shared `baro-core` visual tokens (`Dark Instrument #121417`, `Daylight #F5F6F8`, Ghostty theme import), `comfortable`/`compact` density, inactive window dimming with immediate background-peer alert wakeup, collapsible left Hosts/Lenses rail, O(1) multi-host switching (`ActiveMut` disjoint slot swap), interactive drag-to-scrub 4-track Pressure Ribbon, subsystem utilization bars, hover-frozen Attention Workloads table, Detail Inspector drawer, and `Cmd/Ctrl+K` Command Palette.
- **Verification Baseline:** Passes 3-OS CI (`cargo clippy` + `cargo test` on Linux, macOS, Windows), `./scripts/check` on Linux and Command Line Tools macOS (`runtime-shaders`), and live Wayland (Linux Sway/Vulkan) and Aqua/Metal (macOS) `--demo-multi-host` launches. Automated GPUI interactive/visual regression tests and live interactive Windows DX12 launch verification are explicitly tracked in **M2b** and **M4** below.

### M2b — Menu Bar / System Tray, Quick-Glance, Cross-Platform HUD Overlay & Automated GUI Verification
Split into 4 sequential tracking issues in `mattpjohnston/baro`:
- **M2b-1 (`#1`) — Automated GPUI interactive regression suite:** Enable `gpui` (`test-support`) in `baro-gui` dev-dependencies and add headless `VisualTestContext` E2E regression tests covering `BaroGuiView` drag-scrub and off-ribbon release, `< 960px` overlay inspector occlusion and mid-drag continuation, hover-freeze lock and empty-host unmount reset, Command Palette layout/keyboard/backdrop interaction, `< 760px` responsive rail collapse and Dark/Daylight/Density controls, and `CloseWindow` dispatch.
- **M2b-2 (`#2`) — Cross-platform translucent Gaming HUD overlay (`Ctrl/Cmd+Shift+O`):** Secondary GPUI overlay view driven by shared telemetry state using `WindowKind::LayerShell` on Wayland (`zwlr_layer_shell_v1`) and floating transparent windows + OS click-through across Linux, macOS (`NSPanel`), and Windows (degrading gracefully when unsupported).
- **M2b-3 (`#3`) — Native Menu Bar / System Tray indicator & Quick-Glance popover:** `NSStatusItem` (macOS), `StatusNotifierItem` over D-Bus (Linux with clean headless/no-watcher fallback), and `Shell_NotifyIcon` (Windows) with ambient peer status dot, left-click Quick-Glance GPUI popover, and context-menu actions (`Open Baro`, `Toggle HUD Overlay`, `Switch Host`, `Quit`).
- **M2b-4 (`#4`) — Memory & GPU buffer profiling pass:** Profile and trim GUI memory footprint from the M2a baseline (`~110 MB` macOS Metal, `~178 MB` Linux Sway/Vulkan) across font atlas loading, surface buffers, snapshot storage, and idle frame throttling toward the `< 40 MB` budget.
- **Verification:** Launch natively on Wayland/X11 and macOS Metal, verifying tray icon status shifts on host pressure, Quick-Glance popover switching, click-through overlay toggle, full GPUI interactive/visual test suite green, and profiled RSS/shader footprint.

### M3 — macOS Collector (Full Lens Parity)
- Implement sudoless `IOReport` (`AppleCLPC`) + `SMC` + `IOKit` + `vm_statistics64` + `libproc` + `IOAccelerator` `AppUsage` collectors on macOS powering **Agents**, **ML & Compute** (Metal GPU + ANE + Unified Memory), and **Gaming** (opt-in Metal frame pacing without triggering Screen Recording permissions).
- **Verification:** Test on Apple Silicon MacBook running 10–15 concurrent coding agent trees, MLX/Metal compute workloads, and Metal gaming; verify zero `sudo` or Screen Recording prompts, accurate `phys_footprint` sums, all 4 lenses working identically, and Metal GPUI + `NSPanel` HUD rendering.

### M4 — Windows Collector, Linux Frame-Pacing Provider, Live Windows DX12 GUI & Cross-Host Mesh (`barod`)
- Implement Windows Win32/Job Object/PDH + DXGI/`nvml-wrapper` + `PresentMonAPI2` FFI collector covering all 4 lenses (`Auto`, `Agents`, `ML & Compute`, `Gaming`), plus the opt-in Linux Vulkan/OpenGL present-timing provider (`baro-frame-layer` / MangoHud-compatible shm stream) for live Gaming `FrameMetrics` parity on Linux.
- Implement `barod` delta streaming + `RequestBackfill` over SSH stdio (`barod --stdio`) and Tailscale/QUIC, wiring live peer background streams into the GUI left rail and TUI host switcher.
- **Verification:** Run **live interactive Windows DirectX 12 verification** of `baro-gui` on Windows during active DirectX/Vulkan gaming workloads (first-paint window creation, drag-to-scrub Pressure Ribbon, `Shell_NotifyIcon` tray + Quick-Glance popover, `WS_EX_TRANSPARENT | WS_EX_TOPMOST` click-through HUD overlay, real DX12 RSS), test live Vulkan/Steam frame pacing on Linux, and stream `linux-ml` + `win-gaming` + `mbp-m4` simultaneously into any host UI confirming `< 8 ms` instant host switching and zero-gap reconnect backfill.

### M5 — Rex-Style Automatic Updates, Channels & Packaging
- Publish signed multi-channel builds (`stable`, `preview`, `snapshot`) with Ed25519 manifest verification and SHA-256 checksums across Linux, macOS, and Windows.
- Implement client update automation (`notify` | `download` | `install`), channel switching (`client.update.set_channel` / `client.update.set_automation` / `baro update`), calm non-modal in-app update badge + one-click relaunch (Sparkle on macOS, atomic binary swap on Linux/Windows).
- Add protocol revision range negotiation (`min..=max`) on `Hello`, `HistoryStore` checkpoint/reload across `barod` upgrade restarts (`0o600`), idempotent `install.sh` / `install.ps1` installers, native package recipes, and `baro server update [ssh://HOST]`.
- **Verification:** Run an end-to-end signed staging update across channels (`snapshot` -> `preview` -> `stable`), verify a newer client streaming cleanly from an older `barod` peer during a rolling upgrade, and confirm daemon upgrade restart preserves continuous Pressure Ribbon history.

---

## 4. Key Technical Risks & Mitigations

| Risk | Impact | Mitigation |
| :--- | :--- | :--- |
| **`GPUI` pre-1.0 API churn & shader builds** | Upstream `gpui` / `gpui_platform` breaking changes during active development, and CLT-only Macs lacking Xcode's `xcrun metal` compiler | Pin exact crate revisions (`0.3.0`) in `Cargo.lock` / workspace deps, keep UI helpers on pure `gpui` primitives behind view-model structs in `baro-core` and `baro-gui/src/state.rs`, and default to `runtime-shaders` (`--no-default-features` disables it for Xcode AOT `.metallib` builds). |
| **macOS private `IOReport` / `IOAccelerator` shifts & TCC prompts** | OS updates can rename channels, while capture APIs trigger Screen Recording prompts | Resolve `IOReport` and `IOAccelerator` symbols dynamically with defensive bounds checks; avoid `CGDisplayStream` by default in favor of zero-TCC `IOAccelerator` `AppUsage` + `IOReport` / Metal diagnostics, falling back cleanly to public `mach` and `IOKit`. |
| **Linux & Windows external frame-pacing provider availability** | Games launched without `baro-frame-layer` on Linux or `PresentMonService` on Windows lack external present events | Dynamically probe `PresentMonAPI2Loader.dll` (falling back to DXGI/`D3DKMT` + `nvml-wrapper` on Windows) and the opt-in Linux present-timing shm/pipe (falling back to DRM `fdinfo` + calm `"Waiting for active frame stream"` status row when absent). |
| **Click-through overlay differences across compositors** | Wayland compositors without `zwlr_layer_shell_v1` restrict positioning and click-through input masks | Detect compositor capability at runtime: use layer-shell empty input region on Wayland (`zwlr_layer_shell_v1`), XShape + `_NET_WM_STATE_ABOVE` on X11, `NSPanel` (`ignoresMouseEvents`) on macOS, and `WS_EX_TRANSPARENT \| WS_EX_TOPMOST` on Windows, falling back to non-activating floating mode when compositors disallow click-through. |
| **Multi-platform build dependencies** | Compiling OS-specific FFI (`IOReport`, `PresentMon`, `drm`, `wayland-client`) breaking cross-platform builds | Strictly gate each backend module with `#[cfg(target_os = "...")]` and zero compile-time C SDK links for optional vendor libraries (always dynamic `libloading`). |
| **Self-update security, locked Windows binaries & version skew** | Compromised artifacts, Windows refusing in-place overwrite of running `.exe`, or mismatched client/daemon versions dropping peer streams | Enforce Ed25519 signature + SHA-256 verification before staging; use Sparkle on macOS and rename-swap with `.old` cleanup on Windows; negotiate compatible protocol revision ranges (`min..=max`) on `Hello` during rolling upgrades. |
| **Linux desktops without an active `StatusNotifierItem` tray host** | Minimal Wayland compositors (`sway`, `hyprland`, bare `labwc`) may omit `org.kde.StatusNotifierWatcher` on D-Bus | Probe `StatusNotifierWatcher` dynamically on startup and degrade cleanly to normal window + global-hotkey Quick-Glance mode without failing launch or spamming logs. |
