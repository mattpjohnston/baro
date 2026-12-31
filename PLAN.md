# Baro implementation plan and architecture

## 1. Stack and workspace

Baro uses a Rust 2024 workspace (toolchain pinned in `rust-toolchain.toml`). The desktop GUI, interactive TUI and scriptable CLI are equal product interfaces. The GUI and TUI render the same telemetry, history, grouped workloads and lens evaluations. The CLI can capture snapshots and manage persistent state without starting either interactive interface.

```text
baro/
├── Cargo.toml
└── crates/
    ├── baro-core         # Snapshot types, HistoryStore, workload grouper, lens engine, protocol
    ├── baro-collectors   # OS-gated telemetry backends behind Collector
    ├── baro-tui          # Ratatui + crossterm TUI and clap CLI in the baro executable
    ├── baro-gui          # GPUI native desktop, baro-gui executable
    ├── baro-tray         # Non-GPU system tray / menu bar helper and shared tray backends
    └── barod             # Collector daemon, client and mesh transport
```

### Technology choices and release targets

Prefer the latest stable release of each tool and library that meets Baro’s usability, reliability and resource goals. All three interfaces use native Rust. GPUI drives the desktop, Ratatui and crossterm drive the TUI, and clap parses commands. SolidJS with TypeScript is a candidate for a future web interface. The standalone HTML prototype adds no runtime dependency to the app.

Before each release, check the Rust toolchain and Cargo resolver, direct crates, platform SDKs and rendering APIs, telemetry providers, protocol dependencies, CI actions, packaging and signing tools against upstream releases. Keep the toolchain and lockfile reproducible. Test upgrades separately, measure affected budgets, and record the reason and retest point for any deferral. Revisit newer graphics backends when upstream support and measured results justify a change.

Target current supported OS releases first. Record the exact OS build, architecture, runtime dependencies and graphics path that passed. Verify older versions and additional architectures before advertising support. The [alpha target matrix](#native-regression-and-qualification) describes the first builds to qualify.

### Core and views

[Workload investigation and agent integration](ARCHITECTURE.md) defines the boundary between observed telemetry, derived evidence, optional session context and separately authorized actions. One shared Rust query layer serves people and software agents. Keep ordinary monitoring offline and independent of any provider.

`SystemSnapshot` normalizes CPU, memory, GPU, storage, network, process and optional game-frame metrics. `HistoryStore` retains a bounded circular history for both live playback and time scrubbing. Aged client frames compact process records and mark partial history. The daemon and multi-host clients are sized for 900 frames by default (15 minutes at 1 Hz). The single-source TUI ring is sized for 300 frames.

The core groups processes by available session tags and ancestry, using working directory as display context. Hysteresis and hover/selection freeze stabilize the attention table. Shared health evaluation identifies stalls, pressure, thermal throttling and suspected workload bottlenecks using available telemetry.

The lens model uses a stable Default view, optional Auto adaptation, and editable presets/custom lenses with shared configuration. See [LENSES.md](LENSES.md). Lens selection should never change collector behavior or hide unavailable data behind fabricated metrics.

### Collectors

The collectors use native OS APIs without invoking subprocesses. Optional sensors and process metadata depend on hardware, drivers and permissions.

- **Linux:** `/proc` (including `/proc/vmstat` swap/major-fault/OOM counters and `/proc/diskstats` col 13 `queue_depth`), PSI for system/process accounting, two-tier FD-cached cgroup v2 (`cpu.stat`, `memory.current`/`peak`/`pressure`/`events`, `io.stat`, capturing short-lived child CPU bursts and leaf OOM kills), DRM `fdinfo`, AMD-compatible sysfs/hwmon and dynamically loaded NVML for NVIDIA hardware. Linux game frame timing remains planned. The existing collector does not provide a general Intel GPU backend.
- **macOS:** Mach CPU and memory counters, libproc process accounting (including physical footprint), IOKit GPU/storage data, IOReport and SMC for CPU/GPU power and temperatures, and HID sensor fallback. Metal game frame-timing collection remains planned.
- **Windows:** Win32 and NT system/process calls, PDH for queue, disk and GPU counters, IP Helper for network, DXGI and optional NVML. PresentMon API 3.3+ collection is implemented through direct dynamic loading of `PresentMonAPI2.dll`; it needs an available service/library and an active game. Physical GPU and gaming verification remains outstanding.

The shared frame schema currently contains frametime, GPU busy time, 1% low FPS and target name. Additional hardware readings (clock and bandwidth detail, explicit ANE or cluster metrics, GPU error counts and throttle reasons) require schema and collector work. The process schema carries PID, parent PID, name, command line, directory, session tag, CPU, RSS, VRAM and I/O rate. Linux also carries bounded cgroup v2 samples (`CgroupSample`), while FD/socket inspection and Windows Job Object grouping remain future extensions.

### Interactive terminal (TUI)

The terminal uses Ratatui and crossterm with full, compact and narrow layouts, Unicode history charts, inherited colors by default, optional dark/daylight palettes and Ghostty-style theme import. The interface supports filtering, history scrubbing, host switching, workload details, digit shortcuts for visible lenses, a lens picker (`v`) and cycling (`V`). Kitty/Sixel raster enhancements were considered and are outside the current scope.

### Desktop application (GUI)

GPUI 0.3.0 provides native Metal on macOS, wgpu with a Vulkan preference and OpenGL fallback on Linux and Direct3D 11 on Windows. The default `runtime-shaders` feature supports building on Command Line Tools-only macOS installations. Xcode AOT Metal shader builds are checked separately. The native theme tracks OS appearance, with explicit dark/daylight overrides.

The workspace includes the host/lens rail, pressure ribbon, workload table, inspector drawer, density selection, inactive-window dimming and command palette. There are platform-specific native tray/menu-bar indicators and a GPUI Quick-Glance popover. HUD implementation uses Wayland layer shell, X11 shape, macOS NSPanel or Windows layered windows, with an in-window fallback for unsupported detached overlays. Windows composition compatibility and real interactive behavior still require verification.

Prefer hardware acceleration. [Microsoft WARP](https://learn.microsoft.com/en-us/windows/win32/direct3darticles/directx-warp) runs Direct3D rendering on the CPU. It can help exercise compatibility in a VM if GPUI selects a suitable software adapter. Verify the actual device before claiming WARP coverage. A software run cannot establish hardware rendering cost, physical GPU counters or game frame timing. The monitored game can use a different graphics API from Baro.

### Daemon and cross-host transport

- `baro` and `baro-gui` start a missing local daemon by default. Local clients share a Unix socket on Unix platforms and loopback TCP on Windows. Use `--no-autostart` to opt out.
- `barod` persists bounded 30-day multi-tier rollups (`10s` / 48h, `1m` / 7d, `5m` / 30d, top-5 leaf cgroups/bucket, discrete `oom_kill`/`stalled`/`gpu_throttle` events) in a local SQLite WAL store (`rusqlite` bundled in `barod` only, `0o600`, symlink-rejected, `user_version` fail-closed, 32 MiB cap, `--rollup-db` / `--no-rollup-db`). Shared `baro.sizing.v1` hardware sizing and `--from`/`--to`/`--cgroup` correlation queries run identically across CLI (`baro sizing`), TUI (`S`), and GUI (`Sizing` / `S`).
- The local `hosts.json` registry supports an ordered list of Unix, TCP and SSH endpoints per host. Alpha 2 ([#30](https://github.com/mattpjohnston/baro/issues/30), [#24](https://github.com/mattpjohnston/baro/issues/24)) extends this with an authenticated `pair://` (`Endpoint::Pair`) route deduplicated by `host_id` (`unix://` → `tailnet/LAN` → `pair://` → `ssh://`). Optional synchronization and offline conflict resolution are planned for Beta 1.
- SSH stdio (`barod --stdio`) and direct TCP streaming are implemented. SSH may proxy to an existing daemon on Unix. The TCP transport can be used over an existing trusted network such as Tailscale; it currently lacks built-in transport encryption/authentication, so avoid exposing the telemetry socket to untrusted networks.
- **Planned Alpha 2 zero-config pairing (`baro-net-pair`, [#30](https://github.com/mattpjohnston/baro/issues/30), [#24](https://github.com/mattpjohnston/baro/issues/24)):** Keep `barod` lean and synchronous (`std::thread`). Share one standalone, process-isolated Rust pairing helper (`baro-net-pair`, built on `iroh 1.7` pure-Rust strict `X25519MLKEM768` post-quantum QUIC, opt-in LAN mDNS, `netwatch` suspend/resume wake hooks, and blind self-hostable `iroh-relay` v3 fallback with `--relay-url` override). Spawn `baro-net-pair` lazily only when pairing is open or a `pair://` peer exists (zero outbound bytes when idle). Interactive pairing uses a TTY-checked QR + compact invite token, a 6-digit TLS EKM SAS code, strictly local UDS/pipe approval (HTTP 403 remote), default `BaroReadOnly` capability filtering (blocking remote `Shutdown` and administration unless explicitly granted), a single connection supervisor (probe-before-reconnect, make-before-break route upgrades, `alwaysOn: false` laptop awareness), and fail-closed OS-protected `device-policy.jsonc`.
- The wire protocol uses framed postcard messages, full snapshots followed by deltas, and chunked backfill. Reconnect history is limited to frames still available on the daemon. The current wire version is v4. Packet evidence requires matching daemon and client versions. Preserve the running history until the user chooses to restart.
- The existing requests are Subscribe, RequestBackfill, Ping and restricted daemon Shutdown. Process signaling, remote policy configuration, dynamic RPC schemas and anomaly event streams are unimplemented.

### Local daemon configuration

The GUI, TUI and CLI share [local sampling and history settings](README.md#daemon-settings). Each interface can save or reset these values, compare them with the running daemon and explicitly restart it. Saving alone leaves the daemon, remote hosts and network listeners undisturbed. A restart clears the daemon’s in-memory history.

Complete Alpha 1 with independent start, stop, status and recovery controls in each interface. Keep client polling and autostart preferences separate. Apply client preferences live. Show the actual history available to the client separately from the estimated daemon retention. A shorter client cache can exclude samples that the daemon still holds.

### Remote daemon administration

Today a host entry gives the viewing client a list of endpoints. The client can monitor a peer. Editing the entry or choosing a preferred lens changes local preferences only. A collector launched for one SSH session can disappear on disconnect. Determine whether the client has reached a persistent daemon before offering controls.

**Alpha 1** covers local settings and target selection. The CLI rejects top-level monitoring options such as `-S` and `--peer` before management subcommands. For an explicit status probe, choose either `--socket` or `--tcp`. The interactive settings editors must keep a pending change bound to its original machine.

**Alpha 2** lets an authorized user on one machine inspect, edit and reset a provisioned remote daemon and explicitly restart it. Each workflow must be available in the GUI, TUI and CLI. Document how to prepare the target and connect the first client using the alpha packages.

1. The host owner grants or revokes access on the target. Monitoring is read-only by default. Check the authenticated caller, machine identity, permissions and supported operations on every request. Keep the existing unauthenticated TCP stream limited to telemetry.
2. Show the target, active and saved values, sampling interval, history capacity and supported collection options. Validate changes on the target. Refuse stale edits and preserve drafts when another client saves first. Keep edits bound to the original machine through host switches and endpoint changes.
3. Before a disruptive action, show the affected machine and likely history loss. Require confirmation, including an explicit noninteractive choice for scripts. Verify a restart can bring the daemon back. Reconnect to the same machine and confirm effective settings and fresh data.
4. When the target is offline, keep cached history inspectable. Never queue changes for automatic replay. If a reply is lost, check the target state before trying again. Report unknown outcomes, revoked access and unsupported versions distinctly. Never redirect a failed remote action to the local host.

**Beta 1** adds installation and updates from another machine over provisioned SSH access. Verify an absent daemon, upgrades and recovery in all three interfaces. Keep installation privileges separate from permission to edit recording settings. Separate process permissions are planned for 1.0.

### Command line (CLI)

```text
baro
baro-gui
baro -S linux-ml
baro hosts list|add|remove|check
baro server start|stop|status|install|uninstall
baro lenses --help
baro history [--explain-auto | --peak | --from MS --to MS] [--json]
baro explain [<host>] [--socket PATH | --tcp ADDR | --demo [--demo-scenario ml|agents|gaming] [--peak]] [--one-line | --json]
baro mcp status|grant|serve
baro sizing [--window 48h|7d|30d | --from MS --to MS] [--cgroup PATTERN] [--db PATH] [--demo] [--json]
baro --once --json
barod --help
```

Running `baro` without a subcommand opens the TUI. `baro --once --json` prints one snapshot and exits. All three clients edit local lenses, hosts and recording preferences. Use each binary's `--help` for the current commands. The [proposed CLI](ARCHITECTURE.md#proposed-cli-examples) sketches later session, incident, event and capacity queries. General remote control remains outside this query interface.

---

## 2. Performance and resource budgets

These are engineering targets. Measurements vary by platform, process count and GPU driver.

| Metric | Target | Status |
| :--- | :--- | :--- |
| Collector CPU overhead | <0.5% of one core at 1 Hz | Met on macOS Apple M5 (0.392%) and Linux procfs-only baseline (0.467%); Linux with cgroup v2 enabled currently measures 0.794% (+0.264% over 0.530% paired baseline to eliminate 1 Hz short-lived child misses; open for further reduction). Linux `ws` PR 4 paired benchmark (3 interleaved 15s release pairs, distinct SHA-256 `a8ddd0a` vs PR 4 optimized, `vmstat` + `/proc/diskstats` col 13 `queue_depth` + two-tier FD-cached cgroup v2): `0.530% -> 0.794%` median 1-core CPU (`+0.264%`, `collector_duration_us` `4,770 -> 6,975 µs`, RSS `5.25 -> 5.82 MiB`, PSS `3.34 -> 3.95 MiB`, open FDs `540 -> 744`), 10s `strace -c -f` **`644.3 -> 859.5` syscalls/s** (`+215.2/s`, down **`-63.9%`** from unoptimized PR 4's `2,378.0/s` / `1.321%` / `11,981 µs` via leaf-`statx` skip cache, `*.mount` skip, dormant-leaf 5-tick `cpu.stat`, and hot-16 FD-cached secondary reads; `openat` `5,388 -> 1,019`, `statx` `1,771 -> 280`, `pread64` `10,014 -> 5,273`). Short-lived child capture (20 × ~110 ms children in `systemd-run --user --scope` + 1.2s session tail, `2,392.53 ms` actual rusage): 1 Hz `/proc` saw `2/20` children (`0.0 ms`, `0.0%`), cgroup v2 scope captured **`2,416.5 ms` (`101.0%`)**. Pre-PR-4 Linux `ws` (Fedora 44, Ryzen 7 5800X3D, load 16.5 to 20.5, 273–327 procs, 5 interleaved 15s release pairs, 0 errors) improved from **0.667%** median (0.600 to 0.800%, `3fb1fcf`) to **0.467%** median (0.467 to 0.533%, open-FD `pread64` cache; `-30.0%`, `collector_duration_us` `6,533 -> 5,021 µs`, RSS `5.68 -> 5.61 MiB`, PSS `3.77 -> 3.64 MiB`, Anonymous `2.15 -> 1.97 MiB`, open FDs `7 -> 520` within `RLIMIT_NOFILE` budget); separate 10s `strace -c -f` probe cut syscalls `1,135.0 -> 547.6/s` (`-51.8%`: `openat` `356.8 -> 52.8/s`, `close` `356.0 -> 53.0/s`, `read` `359.8 -> 10.4/s`, `pread64` `0 -> 357.7/s`), leaving `pread64` (61.6% syscall time) and `getdents64` (18.4%) as the remaining limiters. macOS `matthews-macbook-pro` (Apple M5, 10C, 24 GiB, macOS 27.3.1, load 15.07 to 5.95, 514–540 reported procs, 5 interleaved 15s release pairs after 5s settle, 0 errors, distinct SHA-256 binaries) improved from **1.121%** median (1.091 to 1.224%, `11.21 ms/tick`, `82.1%` sys, `8abebaf`) to **0.392%** median (**0.350 to 0.425%**, 5/5 runs `<0.43%`, `3.92 ms/tick`, `86.4%` sys; **`-65.0%`**, `collector_duration_us` **`13,839 -> 3,341 µs`**, `-75.9%`, RSS `10.48 -> 10.17 MiB`, `phys_footprint` `6.55 -> 6.27 MiB`) with exact 1 Hz polling across every accessible PID (zero idle staggering) via `RUSAGE_INFO_V2` identity caching, unified single-map `proc_cache`, `cwd_dirty` gating (5s active refresh), busy-only `PROC_PIDTASKINFO` run-queue escalation, 2-tick to 30-tick `EPERM` denied-PID backoff, cached `IOKit` handles + static metadata with atomic refresh, `IOReport` channel subsetting (`169 -> 3`) + ~3s cadence with time-based liveness fallback, ~5s `AppleSMC` temp/fan polling with lockstep power fallback, live `KERN_BOOTTIME`, and `SysctlMib`. Separate 10s `/usr/bin/sample` cut active `barod-collector` frames from `94 / 7,721` (`1.22%`, baseline `v0.1.0-alpha.10`) to **`25 / 7,823` (`0.32%`)**: `__proc_info` `52 -> 16` (64.0%), `IOReportCreateSamples` `12 -> 3` (12.0%), `AppleSMC` `13 -> 1` (4.0%), `IOKit` registry `7 -> 0` (0.0%), `sysctl` `2 -> 1` (4.0%), `host_processor_info` `1` (4.0%), malloc/memmove `2` (8.0%), misc `1` (4.0%). Earlier baselines: Linux `a6734fa` 0.93% median; macOS `e950ae1` 1.53% median. |
| TUI memory footprint | <15 MB RSS | Met on live Linux `ws` (300-frame 100 ms ring fill, 110×32 PTY, `--no-autostart`, ~530 churning procs, distinct SHA-256 pairs) and macOS M5. On `ws`, PR 3 (`CompactProcessRow` 32 B + `StringInterner` + 24 B `ProcessMetaKey` + `CompactScratch` + zero-alloc sparklines/ribbon) cut 300-frame end RSS from **17.95 MiB** (`9.46 -> 17.95 MiB`, `+8.48 MiB`, PSS `7.67 -> 16.15 MiB`, Anon `3.06 -> 11.66 MiB`, `3777687`) to **12.80 MiB** (`9.37 -> 12.80 MiB`, **`+3.43 MiB`**, **`-59.6%`** growth; PSS `7.58 -> 11.01 MiB`, Anon `2.90 -> 6.34 MiB`; `baro` ELF `4.79 MiB`, `[heap]` `3.85 MiB`, `[anon]` `2.21 MiB`, `[stack]` `0.11 MiB`, `libc.so.6` `0.03 MiB`, 7 threads). Earlier baselines: live 30s settle (11.63 MiB RSS, 9.89 MiB PSS), synthetic `profile_history` (13.59 MiB RSS), macOS M5 (12.41 MiB RSS, 7,392 KB `phys_footprint`), 5-minute Linux live soak (17.68 MiB RSS at `t300`, pre-PR-3), and `a6734fa` 300-frame peer ring fill (18.93 MiB RSS). |
| Ambient tray helper (`baro-tray`, Linux) | <10 MiB RSS, 0 GPU/display libs | Met (`4.3 MiB` binary, `ldd`: `libc.so.6` + `libgcc_s.so.1` only, `0` GPU/LLVM/Wayland/X11/fontconfig mappings, `0` `drm-*` fdinfo). Isolated Sway + Waybar + `dbus-daemon` release runs (`ws`, `--no-autostart --tray-readout cpu`, 15s idle): live `barod` **`5.98 MiB` RSS** (`6,124 KiB`; initial `5.89 MiB` / `6,036 KiB` pre-control-pipe) / **`4.26 MiB` PSS** / **`0.93 MiB` Anon** / **`0.067%` CPU**; 900-frame `profile_history` (512 procs, `ManagerConfig::latest_only`) **`6.91 MiB` RSS** (`7,072 KiB`, `VmHWM` `7.28 MiB`) / **`5.05 MiB` PSS** / **`1.81 MiB` Anon** / **`0.067%` CPU** (4 threads, 13 FDs). Context menu omits `Quick-Glance` in helper mode; `Open Baro` launched sibling `baro-gui --no-tray --tray-control-stdin --no-autostart` (`1` window, `sni_count=1`), `Show`/`Hide HUD Overlay` toggled HUD cleanly over the stdin/stdout pipe without closing the main window, duplicate `Open Baro` kept `1` window, `Ctrl+W` exited `baro-gui` completely returning ambient tray to `5.90 MiB` RSS, and `Quit Baro` exited both processes cleanly (`rc=0`, `sni_count=0`). In-process `baro-gui --tray` regression run (`RUNS=1 scripts/profile-gui-wayland --tray`) passed (`tray-settled` `98.09 MiB` RSS / `72.42 MiB` PSS / `32.61 MiB` Anon). |
| GUI anonymous memory (Linux, Mesa RADV) | <35 MiB `Anonymous` (`smaps_rollup`) at 900×512 | Met. 30.06 MiB median (29.75 to 31.35, 5 runs on `a6734fa`, Fedora 44 / RX 6800 XT / RADV, load 38.3 to 42.4). Earlier `0.1.0-alpha.9` baseline measured 29.3 MiB (22.8 MiB unbacked `[heap]`/`[anon]`/`[stack]` plus COW pages, separate from `Private_Dirty`). |
| GUI visible process (Linux, Mesa RADV) | <80 MiB PSS / <105 MiB RSS on GPUI 0.3.0; tighten to <60 MiB PSS / <82 MiB RSS after [GPUI #452](https://github.com/zed-industries/gpui/pull/452) | Met on GPUI 0.3.0. 74.02 MiB PSS median (73.61 to 81.85), 101.98 MiB RSS median (101.80 to 109.81), 0.93% idle CPU (0.80 to 1.00%), daemon peak RSS 10.47 MiB (5 runs on `a6734fa`). `--tray` settled at 93.76 MiB RSS / 65.83 MiB PSS (`RUNS=1`), Labwc `--minimize` and restore held 111.01 MiB RSS / 82.77 MiB PSS (`RUNS=1`, 0.87% CPU), and `--accessibility` passed. Mesa RADV `Graphics+LLVM` mappings form a 48.3 MiB RSS floor; resident VRAM is reported separately. |
| GUI memory footprint (macOS & Windows) | <40 MB ambient tray target; active-window native baselines | Ambient macOS tray mode previously met `<40 MB`; active-window footprints exceed 40 MB and remain open for reduction. Apple M5 `e950ae1` (5 runs, 900×512, no-tray, daylight, comfortable, load 3.84): 103.0 MiB RSS (102.94 to 103.25), 109.0 MiB `phys_footprint` (108.0 to 110.0; 25.0 MiB IOSurface, 41.0 MiB unmapped graphics, 6.23 MiB IOAccelerator, 26.3 MiB malloc dirty). Windows 11 Pro guest `e950ae1` (5 runs, 900×512, software adapter, no-tray): 64.80 MiB working set (64.47 to 67.09), 39.48 MiB private bytes (37.71 to 41.14), 3.44% idle CPU (1.87 to 6.35%, software renderer), tray visible 64.70 MiB WS / 40.02 MiB private. Physical Windows GPU remains deferred to [#25](https://github.com/mattpjohnston/baro/issues/25). |
| Peer mesh bandwidth | ~1–3 KB/s per peer | Improved (open for steady-state delta compression). PR 3 added opt-in raw-deflate compression (`miniz_oxide` level 1, `PROTOCOL_VERSION = 3` backward-compatible `SubscribeSessionCompressed` / `WindowCompressed` / `CompressedBackfill` / `CompressedFull`). On live busy `ws` (~530 procs, loopback TCP, simultaneous 30.13s paired clients on the same candidate `barod`), initial backfill shrank from **245,234 B** to **57,345 B** (**4.28×**, `-76.6%`; cross-build `237,974 -> 56,067 B`, `4.24×`), and 30s total traffic fell from **508,273 B** (`16.87 KB/s`) to **320,384 B** (**10.63 KB/s**, **`-37.0%`**; steady-state 1 Hz uncompressed deltas matched identically at `9,074.5 B` median / `11,740 B` p95 / `8,766.4 B` mean over 30 ticks; cross-build 30.5s total `518,279 -> 317,282 B`, `16.99 -> 10.40 KB/s`). Earlier `a6734fa` baseline measured 9.32 KB/s (9,318.8 B/s; 281,859 B server-to-client + 8 B client-to-server over 30.25s). |
| Peer ring memory | ~600 KB per peer for 5 minutes | Improved (met in `--demo`; reduced `-59.2%` on churning live host). On live `ws` (~530 procs, ~130 short-lived spawns/sec, 300-frame 100 ms ring fill, `t=0.5s -> t=34s`), PR 3 cut `barod`-alone growth from **+7.08 MiB** (`4.80 -> 11.88 MiB` RSS, `3.02 -> 10.09 MiB` PSS, `1.36 -> 8.44 MiB` Anon, `3777687`) to **+2.89 MiB** (`5.04 -> 7.92 MiB` RSS, `3.24 -> 6.13 MiB` PSS, `1.45 -> 4.33 MiB` Anon; `[anon]` `3.36 MiB`, `barod` `1.85 MiB`, `[heap]` `0.77 MiB`, **`-59.2%`** growth), cut `barod` attached to TUI from **+8.50 MiB** (`6.66 -> 15.16 MiB` RSS) to **+3.30 MiB** (`7.54 -> 10.84 MiB` RSS, **`-61.2%`**), and cut `baro` TUI growth from **+8.48 MiB** (`9.46 -> 17.95 MiB` RSS) to **+3.43 MiB** (`9.37 -> 12.80 MiB` RSS, **`-59.6%`**). Deterministic `--demo` 300-frame `barod` growth measured `+0.25 MiB` (`3.78 -> 4.02 MiB`) -> `+0.36 MiB` (`3.70 -> 4.06 MiB`, interner table baseline overhead). Earlier `a6734fa` baseline grew TUI RSS by +4.61 MiB (14.32 to 18.93 MiB) and `barod` RSS by +3.45 MiB (6.33 to 9.78 MiB). |
| Host switching | <8 ms | Open for real-host end-to-end qualification. Loopback `tmux` header check measured 5.07 ms median across 6 `Tab` switches (4.13 to 5.46 ms, 0 errors); a separate raw PTY ANSI-token probe had 2 errors (`linux-b13/summary.json`). `baro query --window 5 --json` took 4.49 ms local (4.07 to 6.87) vs 6.51 ms loopback peer (6.41 to 6.87). |
| CLI snapshot and command cost | Establish a baseline | Baseline established and live-daemon fast path landed on Linux and macOS (non-TTY redirected stdout, 0 errors, valid JSON). Linux `ws` (Fedora 44, load 15.0 to 15.6, 7 interleaved release pairs): with local `barod` running, `baro --once --json` measured **5.50 ms** median (4.95 to 6.74, 7/7 exact daemon `timestamp_ms` matches) via `barod::fleet::probe_fresh_local_snapshot` (200 ms bounded Unix connect + tick-aware freshness check), vs **126.09 ms** median (123.99 to 127.97, no autostart) on the cold `NativeCollector` fallback (**22.93×** faster) and **5.23 ms** median (5.17 to 5.78, 3 runs) for explicit `baro -S unix://<sock> --once --json`. macOS `matthews-macbook-pro` (Apple M5, macOS 27.3.1, `v0.1.0-alpha.11` / `8abebaf`, 5 interleaved release pairs): **8.76 ms** median (8.10 to 8.89, 5/5 exact daemon `timestamp_ms` matches) with live local `barod` vs **146.45 ms** median (144.90 to 197.76, no autostart) (**16.72×** faster). Earlier heavier-load (30.9 to 31.3) Linux v1 A/B against `0.1.0-alpha.9` measured 179.58 ms (156.57 to 219.69) to 14.80 ms (11.00 to 18.73, 12.13×). Earlier `a6734fa` baseline measured `baro query --window 5 --json` at 6.45 ms (4.24 to 11.78, 7.17 MiB peak RSS); macOS M5 `e950ae1` pre-fast-path measured 157.39 ms standalone and 153.21 ms with daemon running. |
| 30-day rollup DB & sizing query | <=16 MiB post-checkpoint, <50 ms 30d query | Met (Rust bundled SQLite 3 / `rusqlite 0.44`, `WAL`, `auto_vacuum=INCREMENTAL`, `STRICT, WITHOUT ROWID`, `cgroup_rollup_*` clustered `PRIMARY KEY (path_id, ts_ms)` + `idx_cg_*_ts` + streaming `CgroupSummaryBuilder` + sample-weighted merge on restart). Full synthetic 30d volume (`17,280` 10s + `10,080` 1m + `50,400` cg1m + `8,640` 5m + `43,200` cg5m + `500` events) on `ws` measured **13.27 MiB** (`13,914,112 B`), **`24.66 ms`** unfiltered 30d `--release` query (down from `57.20 ms` / `41.24 ms` pre-clustering), and **`13.86 ms`** cgroup-filtered 30d `--release` query (`barod --test rollup_store`). |
| TUI startup to first paint | <30 ms | Open. Linux `a6734fa` isolated 110×32 PTY measured 55.42 ms median live (54.71 to 56.53, 5 runs, 0 errors) and 55.07 ms synthetic (54.77 to 55.41, 3 runs, 0 errors). |
| GUI startup to first paint | <150 ms | Open. Fedora Wayland exceeded this target with and without the tray. Repeat on each candidate. |
| GUI animation frame rate | Up to 120 fps when the display supports it | Verified 60 Hz cadence on headless 60 Hz Sway / AMDGPU `radeon` (`profile-gui-motion --scale 1 --runs 3`, 12 animated rows out of 18 total; 6 `Off` rows separate): `Wake` 16.11 to 17.67 ms and `Ripple` 16.17 to 16.50 ms `frame_ms`, 0.91 to 1.85% GPU. Physical 120 Hz display check remains open. |

For [#11](https://github.com/mattpjohnston/baro/issues/11) and [#13](https://github.com/mattpjohnston/baro/issues/13), compare the previous candidate with the changed build on the same hardware, driver, scale and fixture. Record time to first visible pixels and first populated readings separately. Measure input latency, CPU, GPU use and wakeups while visible, idle and hidden. Check growth after repeated investigations, host switches and tray reopens. Report Linux RSS, PSS and private memory, macOS RSS and physical footprint, and Windows working set and private bytes separately.

On Linux with Mesa RADV (Fedora 44, RX 6800 XT, Mesa 26.3.2), `Graphics+LLVM` driver mappings alone account for a measured `48.3 MiB` RSS floor (`libLLVM.so.22.1` `29.4 MiB`, `libgallium` + `libEGL_mesa` `10.0 MiB`, `libvulkan_radeon` + `libvulkan` `5.7 MiB`, `libvulkan_lvp` `2.8 MiB`) before counting the `18.6 MiB` executable or unbacked application mappings (`[heap]`/`[anon]`/`[stack]` `22.8 MiB`), making a single `<40 MB` whole-process RSS cap structurally infeasible for an active GPUI/Vulkan window (and leaving settled in-process tray RSS near `91–98 MiB` because `libLLVM` stays mapped across `dlclose`). The decoupled non-GPU `baro-tray` helper resolves this for ambient monitoring (`5.89 MiB` live / `6.91 MiB` 900-frame RSS, launching `baro-gui --no-tray` on demand). Active Linux desktop windows therefore use the split targets above (`<35 MiB` `smaps_rollup` `Anonymous` and `<80 MiB` PSS / `<105 MiB` RSS on GPUI 0.3.0, tightening to `<60 MiB` PSS / `<82 MiB` RSS after adopting a stable GPUI release containing [#452](https://github.com/zed-industries/gpui/pull/452)), while native macOS and Windows baselines are recorded in the table above.

On Linux `a6734fa` (`ws`, 15s per mode, 0 query errors), persistent-process totals scaled across single-client and combined use (short-lived CLI query subprocess CPU and RSS are excluded from the row totals):

| Configuration | Persistent CPU (% of 1 core) | Persistent RSS | Persistent PSS | Per-process breakdown |
| :--- | ---: | ---: | ---: | :--- |
| `barod` alone | 0.73% | 5.29 MiB | 3.50 MiB | `barod` 0.73% / 5.29 MiB |
| `barod` + `baro-gui` | 1.47% | 110.20 MiB | 80.20 MiB | `barod` 0.73% / 6.58 MiB, `baro-gui` 0.73% / 103.62 MiB |
| `barod` + `baro` TUI | 1.25% | 16.35 MiB | 12.59 MiB | `barod` 0.99% / 6.95 MiB, `baro` 0.26% / 9.41 MiB |
| `barod` + `baro-gui` + `baro` TUI (with `query` every 3s, 5/5 ok) | 1.93% | 115.11 MiB | 83.43 MiB | `barod` 0.87% / 8.34 MiB, `baro-gui` 0.80% / 97.09 MiB, `baro` 0.27% / 9.68 MiB |

Linux HUD checks on `a6734fa` confirmed click-through layer surfaces on Sway and Labwc (`zwlr_layer_surface_v1` layer 3 overlay, anchor top-right, `keyboard_interactivity=0`, empty `wl_region` passed to `set_input_region`). Headless Sway Xwayland (`:99`) lacks DRI3 required by Vulkan/wgpu, so live X11 click-through remains unverified in headless CI. Release `gui_state` `hud` tests passed (8/8), and `baro-gui --lib` fallback/overlay/click_through/hud tests were executed in release mode (count not captured in `linux-hud/summary.json`). Both `profile-gui-motion --verify` runs exited 1: attempt 1 passed 1× then failed `check_parked` at 2× after two post-leave frames (+2 ms in-flight and +35 ms final, then 0 frames for 515 ms) under host load 29.75, and attempt 2 exited 1 at 1× `verify-Reduced` after the script's 1.35s startup sleep elapsed before Vulkan swapchain creation under load 33.89.

The profiling pass [#4](https://github.com/mattpjohnston/baro/issues/4) measured macOS active-window physical footprint falling from 152 MB to 110 MB and Linux Wayland/RADV RSS falling from 170.60 MB to 160.82 MB. It also reduced macOS drawable memory from 49 MB to 25 MB and cut binary sizes. This establishes a measured baseline for further work. The target remains open for active-window mode. Live daemon ring RSS was previously observed at about 141 MB after 45 minutes with over 550 processes, tracked in [#7](https://github.com/mattpjohnston/baro/issues/7).

---

**Desktop effects budget.** Stop requesting animation frames when hidden, settled or motion is disabled. Allow at most one redraw per display refresh while an effect is active. Each gesture gets at most 350 ms after the final input to settle, including the final display refresh after the 300 ms Natural transition. A stationary pin must stay still when data arrives.

For the visible 1 Hz demo, allow at most 0.5 percentage points of additional CPU on one core for the desktop changes, the same allowance as the collector target. Compare medians of three alternating 15-second settled runs at the same size and resolution. Record renderer, hardware and RSS. Qualify GPU cost separately with native tools on each OS before enabling any custom shader. Check hidden, reduced-motion and software-rendered sessions, including WARP if available.

### Desktop memory verification

For [#42](https://github.com/mattpjohnston/baro/issues/42), build the same revision with and without the change using `cargo build --release --workspace --locked`. Save the baseline `baro-gui` outside the build tree. Build the example on the updated revision and use it for both clients. Keep the host, driver, renderer and profile fixed. On Linux use Sway, jq, wtype and grim. The tray check also uses Waybar, dbus-daemon and busctl. The minimize check uses Labwc, wlr-randr and wlrctl. For the optional accessibility run install AT-SPI and the system Python GI bindings. Set `ATSPI_REGISTRY` if the registry executable lives outside `/usr/libexec`. Select the render node for the GPU under test.

```sh
cargo build --release --locked -p barod --example profile_history
export WLR_RENDER_DRM_DEVICE=/dev/dri/renderD128
scripts/profile-gui-wayland /path/to/baseline/baro-gui target/release/baro-gui
RUNS=1 scripts/profile-gui-wayland --tray target/release/baro-gui
RUNS=1 scripts/profile-gui-wayland --minimize /path/to/baseline/baro-gui target/release/baro-gui
RUNS=1 scripts/profile-gui-wayland --accessibility target/release/baro-gui
```

The first command after setup alternates the two builds five times without a tray. Each launch gets a fresh isolated daemon with 900 samples of 512 simulated processes. For daemon changes, build the example on both sides with the same fixture source, save each `examples/profile_history` next to its corresponding client and pass `--paired`. Record the daemon’s initial RSS and high-water mark through the visible sample separately from the window process. Their peaks can occur at different times. Check the screenshots for 14m 59s of history, the selected four-process workload and the comparison. Discard incomplete runs. Record the median and range by build and state. Startup samples the first mapped window. Visible measurements follow five seconds of settling and 15 seconds of idle CPU sampling. Use the saved `.smaps` files to attribute RSS. Report GPU memory separately and count each DRM client ID once.

**Final comparison with `466e61b`.** Five alternating pairs used the same updated fixture on Fedora 44, Radeon RX 6800 XT, RADV and headless Sway at 1280 × 800. Values are medians with ranges. The terminal ran in a 116 × 40 PTY. The GUI memory comparison ran without a tray. The host was shared, so treat small differences cautiously.

| Measurement | Before | After |
| --- | ---: | ---: |
| First mapped window RSS, MiB | 97.3 (93.7–107.7) | 90.4 (86.9–91.3) |
| Settled visible RSS, MiB | 139.2 (139.1–146.9) | 98.4 (98.2–98.6) |
| Visible anonymous memory, MiB | 69.1 (69.1–70.5) | 28.9 (28.9–28.9) |
| Graphics and LLVM mappings, MiB | 48.2 (48.1–54.5) | 48.1 (48.1–48.2) |
| Executable mappings, MiB | 18.4 (18.3–18.6) | 17.7 (17.7–18.1) |
| Resident VRAM, MiB (separate from RSS) | 58.2 (58.2–58.2) | 58.2 (58.2–58.2) |
| Inspector RSS, MiB | 140.2 (140.0–147.9) | 99.4 (99.2–99.8) |
| History comparison RSS, MiB | 140.5 (140.2–148.0) | 99.6 (99.5–100.0) |
| Idle CPU, % of one core | 0.40 (0.27–0.47) | 0.40 (0.33–0.47) |
| TUI RSS, MiB | 50.8 (50.7–50.8) | 11.1 (11.0–11.1) |

Both CLI builds returned identical JSON for the history listing and peak comparison. Both read live processes and resource counters without a display. With the tray enabled, median first paint across five pairs was 187 ms (184–262) before and 184 ms (179–188) after. The ranges overlap and the 150 ms target remains open.

In a separate Sway run with the tray and AT-SPI enabled, the updated window used 108.8 MiB inactive and 108.8 MiB on a hidden workspace. Four quick reopens used 109.0–109.2 MiB. The fifth close settled at 90.2 MiB with no DRM client, then returned to 101.9 MiB when reopened. The same 21 accessibility entries were present initially, after reopening at normal scale and after dismissing Settings. Quick-Glance opened at 2× scale.

In one Labwc pair, minimized and restored RSS were both 147.9 MiB before and 100.4 MiB after. Minimizing keeps the window allocated.

**History compaction.** On Fedora with RADV at 1280 × 800 and comfortable density, packing the retained process rows reduced median visible RSS from 138.9 MiB (138.5–146.4) to 98.4 MiB (98.2–98.8). Anonymous memory fell from 69.1 to 28.8 MiB. Median idle CPU stayed at 0.4% of one core. Graphics and LLVM mappings accounted for about 48 MiB of RSS in both builds (`48.3 MiB` measured on `0.1.0-alpha.9`). The original 40 MB target applied to the whole process; graphics mappings alone exceed that on this driver even before counting the executable and heap, motivating the split Linux targets above. Shared pages count towards RSS.

**History transfer.** The daemon now shares snapshots while it encodes a new client's history. Previously each connection copied every process row. In five alternating desktop pairs on Fedora, median daemon peak RSS through the visible sample fell from 98.2 MiB (98.1–98.3) to 50.6 MiB (50.5–50.7). Median visible GUI RSS stayed at 98.5 MiB and median idle CPU stayed at 0.47% of one core. The daemon savings do not count towards the GUI budget.

**Linux tray startup.** Registration runs in the background. Until a tray is available, closing the last window exits Baro. The Wayland tray check suspends its private Waybar process for a final launch and checks that the window can open and close while registration is pending. On Fedora, ten launches per build with a responsive panel took 186 ms at the median before this change and 182 ms after it. The startup budget remains open.

**Tray behavior on Wayland.** After the last window closes, Baro keeps the display connection for three seconds for quick reopens. It then disconnects while the tray and history stay live. An inherited `WAYLAND_SOCKET` can only be used once, so Baro keeps that connection. The next window may take longer to open when Baro must reconnect.

Across five alternating runs per build with the same packed history, settled tray RSS fell from 101.8 MiB (101.1–110.1) to 89.4 MiB (88.4–91.2). Before the change the driver reported 28.9 MiB of median resident VRAM per client. After disconnect Baro held no DRM client. Shared libraries including LLVM remained mapped.

**Renderer experiment.** GPUI 0.3.0 initializes OpenGL alongside Vulkan on Linux. [GPUI #452](https://github.com/zed-industries/gpui/pull/452) tries Vulkan first and checks whether another backend could take priority. We applied only its renderer changes to a disposable copy of 0.3.0. Across five alternating launches per build on Fedora with the tray disabled, median RSS after three seconds fell from 98.6 MiB (98.4–106.2) to 79.1 MiB (78.7–79.3). LLVM still occupied 24.3 MiB. OpenGL fallback, software rendering and explicit device selection all produced usable windows.

Baro keeps the published renderer. A [temporary Wayland keyboard fix](vendor/gpui_platform_linux/PATCH.md) handles modifier events before the keymap arrives. Recheck the next stable GPUI release containing #452. Repeat the full idle sample and verify hybrid GPU selection, recovery, X11, Wayland and software fallback before adopting it. Keep release builds free of experimental renderer patches and driver overrides.

Measure launch to the first presented frame with Baro content separately from window mapping and history loading. On a private Sway output, capture the blank desktop before launch and use the compositor timestamp of the first frame with both the daylight background and text. Verify that the timestamps share the launch clock. Include the tray command in both quick and post-disconnect reopen measurements. Recheck on physical displays before judging the startup budget.

**Accessibility.** Run `--accessibility` separately from the memory comparison. It enables AT-SPI on a private bus and exercises the full tray sequence. The script relaunches Baro with two virtual keyboards on the same seat to cover early Wayland modifier events. It checks control names at launch and after reconnect. It follows focus through both daemon settings fields, checks a draft edit, then opens About through Search and verifies that Escape restores focus. Check the saved transcripts against spoken feedback, visible focus and interaction on each supported desktop in [#21](https://github.com/mattpjohnston/baro/issues/21).

**Apple Silicon sampling.** Build the same example on macOS and run this from the workspace root. On Linux use the Wayland script above so the isolated runtime directory contains a compositor socket.

```sh
(
    set -eu
    runtime=$(mktemp -d /tmp/baro-profile.XXXXXXXX)
    export HOME="$runtime" XDG_RUNTIME_DIR="$runtime"
    export XDG_CONFIG_HOME="$runtime/config" XDG_CACHE_HOME="$runtime/cache"
    export BARO_GUI_PREFS_PATH="$runtime/gui" BARO_HOSTS_PATH="$runtime/hosts" BARO_LENSES_PATH="$runtime/lenses"
    target/release/examples/profile_history "$runtime/baro/barod.sock" &
    daemon=$!
    cleanup() {
        kill "$daemon" 2>/dev/null || true
        wait "$daemon" 2>/dev/null || true
        rm -rf -- "$runtime"
    }
    trap cleanup EXIT
    for i in $(seq 1 100); do
        test -S "$runtime/baro/barod.sock" && break
        sleep .05
    done
    test -S "$runtime/baro/barod.sock"
    scripts/profile-gui-mem --bin target/release/baro-gui --runs 5 --warmup 6 \
        --json-out results.json -- --no-autostart --no-tray --density comfortable --theme daylight
)
```

On Linux compare total RSS with `smaps_rollup`. Driver mappings are estimates and include shared pages. On Apple Silicon, five launches measured median RSS of 107.3 MiB (95.4–108.0) and median physical footprint of 107 MiB (65–108). Report these separately. Repeat with a fixed window size for comparisons between builds.

For [candidate qualification](https://github.com/mattpjohnston/baro/issues/23), repeat with the downloaded executable. Check four quick reopens and a fifth after the grace period, then Quick-Glance, Enter to open the main window, and Quit from the tray. Compare `tray-5`, `tray-settled` and `reopened-5` against their DRM records. Check the selected workload and live readings after restore. Labwc exercises minimize and restore separately from Sway's hidden workspace. Verify first paint, keyboard focus and screen reader behavior on each supported desktop.

## 3. Release roadmap

**[Alpha 1](https://github.com/mattpjohnston/baro/milestone/5) outcome.** A new user should be able to find a stall, identify the affected work and explain the evidence from the desktop, terminal or CLI. Each interface should let them configure monitoring and recover from an interruption.

The [milestones](https://github.com/mattpjohnston/baro/milestones) group product work. Candidate tags identify individual builds. The fourth unpublished candidate (`v0.1.0-alpha.4`, `1409bbf`) passed scoped checks on Linux, macOS and Windows. Those results apply only to those downloads. The sequence below is the local plan. Publication requires a separate decision.

The existing foundation includes the Rust workspace, telemetry and history protocol, native collectors, terminal layouts, CLI snapshot and management commands, and desktop monitoring with tray and HUD. The earlier component milestones established these capabilities. The desktop and Windows collector work tracked by [#1](https://github.com/mattpjohnston/baro/issues/1) through [#5](https://github.com/mattpjohnston/baro/issues/5) has landed. See the platform notes above for limitations.

### Investigation work in order

| Order | Work | Evidence to move forward |
| --- | --- | --- |
| 1 | Local continuity · [#39](https://github.com/mattpjohnston/baro/issues/39), [#40](https://github.com/mattpjohnston/baro/issues/40), [#41](https://github.com/mattpjohnston/baro/issues/41), [#27](https://github.com/mattpjohnston/baro/issues/27) | Follow the [training example](README.md#investigate-a-stall) through refresh, host changes, disconnection and recovery. Check the source, exact pair, workload and missing evidence across all three interfaces. Keep the baseline period when one was selected automatically. Verify sustained network evidence and recovery separately. |
| 2 | [Native workspace and settings](docs/DESIGN.md#a-desktop-gui-gpui-native-window) | Reach the workload and investigation action in both short windows and a 58 × 24 split. Preserve [stable targets](docs/DESIGN.md#visual-stability), focus and scroll position. Continue from Quick-Glance. |
| 3 | [Portable evidence and offline replay](#portable-evidence-and-offline-replay) · [#44](https://github.com/mattpjohnston/baro/issues/44), [#45](https://github.com/mattpjohnston/baro/issues/45) | Reopen a redacted investigation in another client on a different machine. Establish the query and report format before event subscriptions or task annotations. |
| 4 | Performance and accessibility | Repeat the [resource measurements](#2-performance-and-resource-budgets) and native interaction checks below. Keep [#21](https://github.com/mattpjohnston/baro/issues/21), [#42](https://github.com/mattpjohnston/baro/issues/42) and [#43](https://github.com/mattpjohnston/baro/issues/43) as regression references. Revisit custom shaders only for a demonstrated interaction problem within the [effects budget](#2-performance-and-resource-budgets). |
| 5 | Candidate qualification · [#28](https://github.com/mattpjohnston/baro/issues/28), [#22](https://github.com/mattpjohnston/baro/issues/22), [#23](https://github.com/mattpjohnston/baro/issues/23), [#8](https://github.com/mattpjohnston/baro/issues/8) | Verify the exact packages, reconcile installation instructions with supported platforms and publish only after approval. |

**Restart decision remains open.** Today the running clients keep investigation state per host while samples remain available. The daemon can continue recording after a client closes. Before persisting anything, decide between a fresh start and an opt-in local bookmark. Define retention, deletion and privacy first. A bookmark would need to revalidate the host, recording, exact timestamps and workload. If evidence has gone, explain the gap and offer an explicit return to live data. Export must work independently of that decision.

### Portable evidence and offline replay

Shipped in `#45` / `#56` / `#57`. `baro-core` now provides versioned, read-only `baro.incident_report.v1` exports, redaction receipts, and `TaskMarkerStore` across the GUI, TUI, and CLI (merged via [#56](https://github.com/mattpjohnston/baro/pull/56) and hardened for quoted-qualifier credential labels in [#57](https://github.com/mattpjohnston/baro/pull/57) and NIC-name redaction + chronological pin checks in [#38](https://github.com/mattpjohnston/baro/pull/38)). Reports preserve host and recording identity, source (including simulation), sample times, workload, units, coverage gaps, cadence, collector capabilities, baseline selection rationale, observed deltas, and attribution limits, and reopen offline without a daemon, account, network, or model.

Alpha 1 native packaging and cross-platform CI smoke verification (Linux `.tar.gz`, macOS ARM64 `.app`/`.dmg` with verified retry/force-detach cleanup, and Windows x64 `.zip`) are merged on `main` via [#38](https://github.com/mattpjohnston/baro/pull/38). Candidate tagging, draft release publication, and clean-machine qualification remain tracked in [#22](https://github.com/mattpjohnston/baro/issues/22), [#23](https://github.com/mattpjohnston/baro/issues/23), and [#28](https://github.com/mattpjohnston/baro/issues/28) (Apple Developer ID signing separate).

### Native regression and qualification

Use a clean machine without Paper Mono installed. Check the embedded readings, licence, alignment and clipping at native scales and in both densities. Run the same investigation by keyboard and pointer. Verify menus, shortcuts, cancellation, focus restoration, assistive technology, contrast, reduced motion, first use, About and Quick-Glance. Track the [memory comparison](#desktop-memory-verification) and [motion study](test/experiments/motion/README.md) alongside the results.

During native checks, save and reset [recording preferences](#local-daemon-configuration) in each client and verify the active and saved values in the others. Confirm restart and prove the selected remote peer stayed unchanged ([#19](https://github.com/mattpjohnston/baro/issues/19), [#29](https://github.com/mattpjohnston/baro/issues/29)). Exercise lens and host editing ([#10](https://github.com/mattpjohnston/baro/issues/10), [#20](https://github.com/mattpjohnston/baro/issues/20)), Auto explanations, conflict recovery, undo versus cancellation, connection probes, preferences and CLI replay. Retain the [approved desktop study](docs/DESIGN.md#a-desktop-gui-gpui-native-window) and [shader comparison](INTERACTION_STUDY.md#cursor-rendering-experiment) as references.

**Qualify the actual downloads.** Recheck dependency decisions and record deferrals before tagging. Build the tagged revision on native runners and prepare a draft release. Include the desktop app, `baro`, matching `barod`, launchers, icons, license texts, notices, checksums, release notes and first-use, upgrade and removal instructions. Test those exact downloads on clean systems [#23](https://github.com/mattpjohnston/baro/issues/23). Restore the Windows baseline for the full [#8](https://github.com/mattpjohnston/baro/issues/8) checks. Record the digest, OS, architecture, version and results for each interface. Repeat affected checks for any rebuilt artifact. Advertise only combinations that passed.

| Target | First download | Clean-machine check |
| --- | --- | --- |
| Linux x86-64 GNU | `.tar.gz` | Verify desktop entry, runtime libraries, terminal use and headless commands |
| macOS Apple Silicon | `.app` in a DMG with terminal tools | Verify Finder launch, tool discovery and daemon startup outside a developer shell |
| Windows 11 x64 MSVC | Portable ZIP | Launch from Explorer, use Windows Terminal and run scripts without a global install |

Check the oldest advertised Linux runtime per executable. The fourth candidate referenced glibc symbols up to 2.34 in `barod`, 2.39 in `baro` and 2.43 in `baro-gui`. Verify launch and operation on the claimed minimum. On macOS, Gatekeeper rejected the ad hoc app during assessment. Test a quarantined download before promising a normal Finder launch.

Restore the Windows disk, firmware variables and TPM together. The fourth candidate’s VM left WARP use and the rendering adapter unconfirmed. Keep physical GPU qualification separate. Record the hypervisor, display driver, adapter and Direct3D feature level where available. Check first paint, tray, Quick-Glance, focus, HUD click-through and composition. Verify the in-window fallback when detached overlays are unavailable. Document any gaps. A failed desktop launch blocks Windows qualification even if the TUI and CLI pass.

### Alpha 1 acceptance checks

| Interface | Evidence required for each advertised package |
| --- | --- |
| Desktop GUI | Launch without a shell, inspect history and workload details, open Settings, preview and save a lens, manage a host, verify persistence and recover from an unavailable daemon. Exercise pointer and keyboard access. Verify that closing Settings returns focus and that reduced motion preserves the selected time and readings. |
| Interactive TUI | Use keyboard-only help, settings, host and lens editors. Scrub history, resize to a 58-column split, cancel and save edits, then quit with the terminal restored. |
| Scriptable CLI | Run without a display or TTY. Parse snapshot and settings output, inspect a recorded spike, change a preference, inspect hosts and daemon status, check versions, and verify stderr and exit status on invalid input. |
| Shared outcome | Make an edit in each interface and observe it from the others without relaunching. Edit and reset local daemon settings, check one-run overrides and verify sampling and retention after an explicit restart. Test invalid edits and active-lens fallback. With a full daemon history larger than the client cache, retrieve older samples or explain the local limit without reporting them as expired. Compare a known spike at the same host and timestamp across all three interfaces, including health, units, workload identity and partial or expired history. Test startup, stop, recovery, permissions, privacy defaults, manual upgrade and removal. |

A shared workflow is complete when each applicable path has evidence. The desktop tray, terminal resize behavior and shell pipelines have distinct checks. Missing specialized game telemetry, full mesh qualification and automatic updates can follow alpha 1. State those limitations in the release notes.

### Later releases

| Release | Outcome and verification |
| --- | --- |
| [v0.1.0-alpha.2](https://github.com/mattpjohnston/baro/milestone/6) | **Understand and manage several machines.** Compare hosts [#34](https://github.com/mattpjohnston/baro/issues/34), diagnose failures [#33](https://github.com/mattpjohnston/baro/issues/33) and transfer settings [#32](https://github.com/mattpjohnston/baro/issues/32). Verify authenticated zero-config PQ pairing and access grants via `baro-net-pair` [#30](https://github.com/mattpjohnston/baro/issues/30) and [remote configuration](#remote-daemon-administration) [#31](https://github.com/mattpjohnston/baro/issues/31). Test real peer connections [#7](https://github.com/mattpjohnston/baro/issues/7), GUI memory [#11](https://github.com/mattpjohnston/baro/issues/11), resource costs [#13](https://github.com/mattpjohnston/baro/issues/13) and sustained sleep/wake supervisor recovery [#24](https://github.com/mattpjohnston/baro/issues/24), including the Windows VM. Extend the investigation query with optional session filters and scoped events [#44](https://github.com/mattpjohnston/baro/issues/44) (redacted incident reports and task markers [#45](https://github.com/mattpjohnston/baro/issues/45) are shipped on `main` via [#56](https://github.com/mattpjohnston/baro/pull/56) / [#57](https://github.com/mattpjohnston/baro/pull/57)). |
| [v0.1.0-beta.1](https://github.com/mattpjohnston/baro/milestone/7) | **Use Baro across devices.** Add optional settings sync [#35](https://github.com/mattpjohnston/baro/issues/35) and per-host alerts [#36](https://github.com/mattpjohnston/baro/issues/36). Verify native installers, signing and remote updates [#17](https://github.com/mattpjohnston/baro/issues/17). Test Linux [#6](https://github.com/mattpjohnston/baro/issues/6) and macOS [#12](https://github.com/mattpjohnston/baro/issues/12) game timing, then qualify physical Windows graphics, PresentMon and discrete GPU telemetry [#25](https://github.com/mattpjohnston/baro/issues/25). Verify provider-independent session attribution [#46](https://github.com/mattpjohnston/baro/issues/46), capacity advice and an optional read-only MCP adapter [#47](https://github.com/mattpjohnston/baro/issues/47). |
| [v0.1.0-beta.2](https://github.com/mattpjohnston/baro/milestone/10) | **Compare repeated work.** Record and replay matched runs, trace delegated work across hosts and compare headroom [#48](https://github.com/mattpjohnston/baro/issues/48). Include a noisy result, a missing worker and a stale peer. |
| [v0.1.0](https://github.com/mattpjohnston/baro/milestone/8) | **Stable distribution.** Verify signed releases [#14](https://github.com/mattpjohnston/baro/issues/14), user-controlled updates [#15](https://github.com/mattpjohnston/baro/issues/15), protocol compatibility and history across restarts [#16](https://github.com/mattpjohnston/baro/issues/16), and staged rollback [#18](https://github.com/mattpjohnston/baro/issues/18). Qualify the same Windows build in a clean VM and on physical hardware. |
| [v1.0.0](https://github.com/mattpjohnston/baro/milestone/9) | **Process management and long-term support.** Add optional local and remote process controls [#37](https://github.com/mattpjohnston/baro/issues/37). Validate accessibility, reliability, migrations and support commitments [#26](https://github.com/mattpjohnston/baro/issues/26). |

### How the workflows fit together

- **Alpha 2.** A user moving to another computer can export a versioned backup, review conflicts and restore selected settings without copying credentials or grants. From the fleet overview, find a pressured or stale host, open its timeline and inspect collector failures, missing permissions or recent Baro logs. Bound and redact remote reports. A slow peer must leave the other rows usable.
- **Beta 1 workloads.** Inspect a standalone service and two builds in the same checkout. Keep the service independently visible and count its usage once, even if both builds use it. Explain any session links for the builds. Test an explicit tag, an external session identifier, confirmed absence and unavailable metadata. A terminal, IDE or agent can consume the [shared contract](ARCHITECTURE.md#session-associations) independently. Provider-specific shortcuts and status displays remain optional experiments.
- **Beta 1 settings and alerts.** Reuse the portable settings format for opt-in sync. Reconcile offline edits and deletions, keep machine-specific overrides local and allow devices to leave. Sync never transfers administrative rights or queues remote commands. Persist per-host pressure, temperature, memory and connectivity rules independently of the current lens. Document where rules run and which alerts remain available with the clients closed.
- **Beta 2.** A user or orchestrator can compare two builds and inspect where the time and memory went. Show measurement error, partial attribution and differences between hosts. Leave placement and concurrency decisions to the caller.
- **1.0.** With separate permission, review a live process and confirm a stop request. Recheck machine and process identity at execution, including PID reuse. Refuse stale, historical or disconnected targets. Verify with disposable processes and check that unrelated processes stay running.

Review the [GUI, TUI and CLI workflows](docs/DESIGN.md#three-first-class-interfaces) for each release. Compare the same hosts, permissions and data across all three.

### Ecosystem boundaries

Baro records machine and workload evidence. A workload can stand alone. Optional connections can align events by time and share provenance, permissions and report versions. Pace owns allowance accounting. CPU or GPU usage cannot establish token costs. OAP owns execution and approvals. Cede owns admission and enforcement. Latis retains its own analysis and revision identity. Use labelled public fixtures for website examples and keep private telemetry local. No shared account, storage service or provider integration is required.

### Distribution and upgrade design

All native projects share one distribution contract. Tagged releases run `publish-release` in CI after all platform checks pass, emit sorted `SHA256SUMS.txt` and `release-manifest.json`, and update `mattpjohnston/homebrew-tap` automatically when `HOMEBREW_TAP_TOKEN` is configured. Linux release builds target `ubuntu-24.04` (`GLIBC_2.39` ceiling) instead of `ubuntu-latest` so binaries run on Ubuntu 24.04+, Debian 13+, Fedora 40+, and Arch without relying on the deprecated `ubuntu-22.04` runner.

`install.sh` (`--install-service` opt-in, Linux and macOS) and `install.ps1` (`BARO_INSTALL_SERVICE=1` opt-in, Windows) verify SHA-256 digests before installing. The macOS DMG includes an `/Applications` drag-and-drop symlink. Per-user background service management (`baro server install|uninstall`, TUI `,` `i`/`u`, GUI Daemon settings **Enable at login** / **Disable service**) and reference definitions ship for Linux `systemd --user` (`/usr/lib/systemd/user/barod.service` in `.deb`/`.rpm`, `pkgshare` + caveat in Homebrew Formula), macOS `launchd` LaunchAgent (`com.github.mattpjohnston.barod.plist` + Cask `uninstall launchctl:`), and Windows non-elevated Task Scheduler logon task (`\Baro\barod` launching `baro-gui.exe --ensure-daemon` scoped to the current user), backed by graceful Unix `SIGTERM`/`SIGINT` and Windows console close shutdown flushes. Remaining distribution work covers Apple Developer ID signing/notarization, Microsoft Trusted Signing/MSI/WinGet, and remote SSH daemon install/update flows.

For stable distribution, verify Ed25519 manifests and SHA-256 artifact digests before installation. Evaluate Sparkle on macOS and atomic replacement on Linux and Windows. Recheck remote permissions and supported operations after reconnecting to a different daemon version. Test compatible `Hello` protocol ranges, private history checkpoints (0600 on Unix) and a rolling upgrade with an older daemon. Exercise the snapshot → preview → stable path in staging from the GUI, TUI and CLI. Include a remote daemon update, interrupted transfer and rollback. Confirm the administering machine and unrelated peers stay unchanged.

### Ideas outside the committed release scope

Optional explanations and permissioned actions [#49](https://github.com/mattpjohnston/baro/issues/49) have no assigned release. First establish reproducible incident evidence, consent, provider choice and offline alternatives. Automation needs its own authorization and audit design.

Consider deeper hardware telemetry (clusters, accelerator data and broader GPU coverage), deeper workload and process inspection, richer terminal chart rendering (Kitty/Sixel) and native OS-wide shortcuts. Evaluate on-demand higher sampling frequency for frame-sensitive monitoring if achievable inside the collector budget.

---

## 4. Technical risks and mitigations

| Risk | Mitigation |
| :--- | :--- |
| GPUI pre-1.0 API churn and shader builds | Lock dependency versions and keep platform behavior isolated. Verify Metal runtime/AOT shader builds separately. |
| macOS private IOReport/IOAccelerator changes | Resolve optional APIs dynamically, guard failures and preserve public Mach/IOKit fallback. Evaluate Metal timing independently of Screen Recording APIs. |
| Game frame metrics unavailable or stale | Treat external providers as optional and check freshness and target identity. Show a waiting state when unavailable. |
| Compositor limitations | Use supported native click-through mechanisms and retain an in-window HUD fallback. Verify real interactive behavior per platform. |
| OS-specific builds | Keep native FFI scoped to the corresponding OS backend, load optional vendor libraries dynamically, and pair native CI with the VM and hardware checks for each release. |
| Peer transport and history | Use trusted transports, ensure bounded retention and investigate resource use under real-world process churn. Report gaps and avoid asserting complete history after expiry or incompatible versions. |
| Self-update security and version skew | Verify artifact integrity and signatures before staging, preserve recoverability across interrupted updates and test rolling compatibility. |
| Missing native tray host | Probe support at runtime and preserve a normal window interface when no system tray is available. |
