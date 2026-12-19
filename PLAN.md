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
    └── barod             # Collector daemon, client and mesh transport
```

### Technology choices and release targets

Prefer the latest stable release of each tool and library that meets Baro’s usability, reliability and resource goals. All three interfaces use native Rust. GPUI drives the desktop, Ratatui and crossterm drive the TUI, and clap parses commands. SolidJS with TypeScript is a candidate for a future web interface. The standalone HTML prototype adds no runtime dependency to the app.

Before each release, check the Rust toolchain and Cargo resolver, direct crates, platform SDKs and rendering APIs, telemetry providers, protocol dependencies, CI actions, packaging and signing tools against upstream releases. Keep the toolchain and lockfile reproducible. Test upgrades separately, measure affected budgets, and record the reason and retest point for any deferral. Revisit newer graphics backends when upstream support and measured results justify a change.

Target current supported OS releases first. Record the exact OS build, architecture, runtime dependencies and graphics path that passed. Verify older versions and additional architectures before advertising support. The [alpha target matrix](#alpha-1-work-in-order) describes the first builds to qualify.

### Core and views

[Workload investigation and agent integration](ARCHITECTURE.md) defines the boundary between observed telemetry, derived evidence, optional session context and separately authorized actions. One shared Rust query layer serves people and software agents. Keep ordinary monitoring offline and independent of any provider.

`SystemSnapshot` normalizes CPU, memory, GPU, storage, network, process and optional game-frame metrics. `HistoryStore` retains a bounded circular history for both live playback and time scrubbing. Aged client frames compact process records and mark partial history. The daemon and multi-host clients are sized for 900 frames by default (15 minutes at 1 Hz). The single-source TUI ring is sized for 300 frames.

The core groups processes by available session tags and ancestry, using working directory as display context. Hysteresis and hover/selection freeze stabilize the attention table. Shared health evaluation identifies stalls, pressure, thermal throttling and suspected workload bottlenecks using available telemetry.

The lens model uses a stable Default view, optional Auto adaptation, and editable presets/custom lenses with shared configuration. See [LENSES.md](LENSES.md). Lens selection should never change collector behavior or hide unavailable data behind fabricated metrics.

### Collectors

The collectors use native OS APIs without invoking subprocesses. Optional sensors and process metadata depend on hardware, drivers and permissions.

- **Linux:** `/proc` and PSI for system/process accounting, DRM `fdinfo`, AMD-compatible sysfs/hwmon and dynamically loaded NVML for NVIDIA hardware. Linux game frame timing remains planned. The existing collector does not provide a general Intel GPU backend.
- **macOS:** Mach CPU and memory counters, libproc process accounting (including physical footprint), IOKit GPU/storage data, IOReport and SMC for CPU/GPU power and temperatures, and HID sensor fallback. Metal game frame-timing collection remains planned.
- **Windows:** Win32 and NT system/process calls, PDH for queue, disk and GPU counters, IP Helper for network, DXGI and optional NVML. PresentMon API 3.3+ collection is implemented through direct dynamic loading of `PresentMonAPI2.dll`; it needs an available service/library and an active game. Physical GPU and gaming verification remains outstanding.

The shared frame schema currently contains frametime, GPU busy time, 1% low FPS and target name. Additional hardware readings (clock and bandwidth detail, explicit ANE or cluster metrics, GPU error counts and throttle reasons) require schema and collector work. The process schema carries PID, parent PID, name, command line, directory, session tag, CPU, RSS, VRAM and I/O rate. FD/socket inspection and cgroup/container or Windows Job Object grouping are future extensions.

### Interactive terminal (TUI)

The terminal uses Ratatui and crossterm with full, compact and narrow layouts, Unicode history charts, inherited colors by default, optional dark/daylight palettes and Ghostty-style theme import. The interface supports filtering, history scrubbing, host switching, workload details, digit shortcuts for visible lenses, a lens picker (`v`) and cycling (`V`). Kitty/Sixel raster enhancements were considered and are outside the current scope.

### Desktop application (GUI)

GPUI 0.3.0 provides native Metal on macOS, wgpu with a Vulkan preference and OpenGL fallback on Linux and Direct3D 11 on Windows. The default `runtime-shaders` feature supports building on Command Line Tools-only macOS installations. Xcode AOT Metal shader builds are checked separately. The native theme tracks OS appearance, with explicit dark/daylight overrides.

The workspace includes the host/lens rail, pressure ribbon, workload table, inspector drawer, density selection, inactive-window dimming and command palette. There are platform-specific native tray/menu-bar indicators and a GPUI Quick-Glance popover. HUD implementation uses Wayland layer shell, X11 shape, macOS NSPanel or Windows layered windows, with an in-window fallback for unsupported detached overlays. Windows composition compatibility and real interactive behavior still require verification.

Prefer hardware acceleration. [Microsoft WARP](https://learn.microsoft.com/en-us/windows/win32/direct3darticles/directx-warp) runs Direct3D rendering on the CPU. It can help exercise compatibility in a VM if GPUI selects a suitable software adapter. Verify the actual device before claiming WARP coverage. A software run cannot establish hardware rendering cost, physical GPU counters or game frame timing. The monitored game can use a different graphics API from Baro.

### Daemon and cross-host transport

- `baro` and `baro-gui` start a missing local daemon by default. Local clients share a Unix socket on Unix platforms and loopback TCP on Windows. Use `--no-autostart` to opt out.
- The local `hosts.json` registry supports an ordered list of Unix, TCP and SSH endpoints per host. Optional synchronization and offline conflict resolution are planned for Beta 1.
- SSH stdio (`barod --stdio`) and direct TCP streaming are implemented. SSH may proxy to an existing daemon on Unix. The TCP transport can be used over an existing trusted network such as Tailscale. It currently lacks built-in transport encryption/authentication. Use a trusted private transport and avoid exposing the telemetry socket to untrusted networks. QUIC/mTLS and Tailscale lifecycle management are proposals, outside the existing transport implementation.
- The wire protocol uses framed postcard messages, full snapshots followed by deltas, and chunked backfill. Reconnect history is limited to frames still available on the daemon. The current wire version is v3. Packet evidence requires matching daemon and client versions. Preserve the running history until the user chooses to restart.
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
baro server start|stop|status
baro lenses --help
baro history [--explain-auto | --peak | --from MS --to MS] [--json]
baro --once --json
barod --help
```

Running `baro` without a subcommand opens the TUI. `baro --once --json` prints one snapshot and exits. All three clients edit local lenses, hosts and recording preferences. Use each binary's `--help` for the current commands. The [proposed CLI](ARCHITECTURE.md#proposed-cli-examples) sketches later session, incident, event and capacity queries. General remote control remains outside this query interface.

---

## 2. Performance and resource budgets

These are engineering targets. Measurements vary by platform, process count and GPU driver.

| Metric | Target | Status |
| :--- | :--- | :--- |
| Collector CPU overhead | <0.5% of one core at 1 Hz | Measure under representative loads |
| TUI memory footprint | <15 MB RSS | Validate with live history and several peers |
| GUI memory footprint | <40 MB RSS | Ambient macOS tray mode has met the budget. Visible windows remain above it. |
| Peer mesh bandwidth | ~1–3 KB/s per peer | Measure live process churn and backfill |
| Peer ring memory | ~600 KB per peer for 5 minutes | Requires measurement. Aged frames are compacted on clients. |
| Host switching | <8 ms | Requires end-to-end real-host measurement |
| CLI snapshot and command cost | Establish a baseline | Measure elapsed time, peak memory and output size with no display or TTY |
| TUI startup to first paint | <30 ms | Target |
| GUI startup to first paint | <150 ms | Target |
| GUI animation frame rate | Up to 120 fps when the display supports it | Goal, requires measurement |

The profiling pass [#4](https://github.com/mattpjohnston/baro/issues/4) measured macOS active-window physical footprint falling from 152 MB to 110 MB and Linux Wayland/RADV RSS falling from 170.60 MB to 160.82 MB. It also reduced macOS drawable memory from 49 MB to 25 MB and cut binary sizes. This establishes a measured baseline for further work. The target remains open for active-window mode. Live daemon ring RSS was previously observed at about 141 MB after 45 minutes with over 550 processes, tracked in [#7](https://github.com/mattpjohnston/baro/issues/7).

---

**Desktop effects budget.** Stop requesting animation frames when hidden, settled or motion is disabled. Allow at most one redraw per display refresh while an effect is active. Each gesture gets at most 350 ms after the final input to settle, covering the 340 ms Natural transition. A stationary pin must stay still when data arrives.

For the visible 1 Hz demo, allow at most 0.5 percentage points of additional CPU on one core for the desktop changes, the same allowance as the collector target. Compare medians of three alternating 15-second settled runs at the same size and resolution. Record renderer, hardware and RSS. Qualify GPU cost separately with native tools on each OS before enabling any custom shader. Check hidden, reduced-motion and software-rendered sessions, including WARP if available.

## 3. Release roadmap

**Next target — [v0.1.0-alpha.1](https://github.com/mattpjohnston/baro/milestone/5).** A new user should be able to download Baro, understand a local workload and personalize monitoring entirely in the desktop GUI, interactive TUI or scriptable CLI. The [GitHub milestones](https://github.com/mattpjohnston/baro/milestones) group work by the release that needs it. Publication is a separate step after verification.

The existing foundation includes the Rust workspace, telemetry and history protocol, native collectors, terminal layouts, CLI snapshot and management commands, and desktop monitoring with tray and HUD. The earlier component milestones established these capabilities. The desktop and Windows collector work tracked by [#1](https://github.com/mattpjohnston/baro/issues/1) through [#5](https://github.com/mattpjohnston/baro/issues/5) has landed. See the platform notes above for limitations.

### Alpha 1 work in order

The first development ZIP passed an Explorer, Windows Terminal, PowerShell and bundled daemon smoke test in the Windows 11 VM on [draft PR #38](https://github.com/mattpjohnston/baro/pull/38). This establishes a test path. Every new candidate needs fresh evidence.

| Order | Work | Evidence to move forward |
| --- | --- | --- |
| 0 | Trust and stability · [#39](https://github.com/mattpjohnston/baro/issues/39), [#40](https://github.com/mattpjohnston/baro/issues/40), [#41](https://github.com/mattpjohnston/baro/issues/41), [#27](https://github.com/mattpjohnston/baro/issues/27) | Replay the same incident across all three interfaces. Check sustained network evidence and recovery, history peaks versus selected values, workload identity, baseline provenance and [stable geometry](DESIGN.md#visual-stability). |
| 1 | Reduce desktop memory · [#42](https://github.com/mattpjohnston/baro/issues/42) | Reproduce visible, hidden and tray costs on the same build and workload. Isolate allocations, change one cause at a time and repeat. Keep the broader multi-host budget in [#11](https://github.com/mattpjohnston/baro/issues/11). |
| 2 | Native interaction and accessibility · [#21](https://github.com/mattpjohnston/baro/issues/21) | Exercise each OS with keyboard, pointer and assistive technology. Check window controls, menus, context actions, shortcut conventions, focus restoration, separate Settings, cancellation, reduced motion, Quick-Glance, About and first use. |
| 3 | Motion and shaders · [#43](https://github.com/mattpjohnston/baro/issues/43) | Compare Off, Wake, Ripple and custom shaders against the [effects budget]([#2](https://github.com/mattpjohnston/baro/issues/2)-performance-and-resource-budgets). Include hidden, stationary and software rendering. Keep the fallback and require measured benefit before enabling an effect. |
| 4 | Qualify the exact candidate · [#28](https://github.com/mattpjohnston/baro/issues/28), [#22](https://github.com/mattpjohnston/baro/issues/22), [#23](https://github.com/mattpjohnston/baro/issues/23), [#8](https://github.com/mattpjohnston/baro/issues/8) | Freeze the revision and dependencies, build natively, verify checksums, then test the same downloads on clean machines. Restore the Windows disk, UEFI and TPM state together. Record the graphics adapter and any unavailable telemetry. |

During native checks, save and reset [recording preferences](#local-daemon-configuration) in each client and verify the active and saved values in the others. Confirm restart and prove the selected remote peer stayed unchanged ([#19](https://github.com/mattpjohnston/baro/issues/19), [#29](https://github.com/mattpjohnston/baro/issues/29)). Exercise lens and host editing ([#10](https://github.com/mattpjohnston/baro/issues/10), [#20](https://github.com/mattpjohnston/baro/issues/20)), Auto explanations, conflict recovery, undo versus cancellation, connection probes, preferences and CLI replay. Retain the [approved desktop study](DESIGN.md#a-desktop-gui-gpui-native-window) and [shader comparison](REX_SPIKE.md#cursor-rendering-experiment) as references.

**Qualify the actual downloads.** Finish the [#28](https://github.com/mattpjohnston/baro/issues/28) review, integrate selected upgrades and record deferrals before tagging. Build the tagged revision on native runners and prepare a draft release. Include the desktop app, `baro`, matching `barod`, launchers, icons, license texts, notices, checksums, release notes and first-use, upgrade and removal instructions. Test those exact downloads on clean systems [#23](https://github.com/mattpjohnston/baro/issues/23). Restore the Windows baseline for the full [#8](https://github.com/mattpjohnston/baro/issues/8) checks. Record the digest, OS, architecture, version and results for each interface. Repeat affected checks for any rebuilt artifact. Advertise only combinations that passed.

| Target | First download | Clean-machine check |
| --- | --- | --- |
| Linux x86-64 GNU | `.tar.gz` | Verify desktop entry, runtime libraries, terminal use and headless commands |
| macOS Apple Silicon | `.app` in a DMG with terminal tools | Verify Finder launch, tool discovery and daemon startup outside a developer shell |
| Windows 11 x64 MSVC | Portable ZIP | Launch from Explorer, use Windows Terminal and run scripts without a global install |

Restore the clean VM baseline for repeatable Windows tests. Record the hypervisor, display driver, adapter and Direct3D feature level where available. Check first paint, tray, Quick-Glance, focus, HUD click-through and composition. Verify the in-window fallback when detached overlays are unavailable. Document any gaps. A failed desktop launch blocks Windows qualification even if the TUI and CLI pass.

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
| [v0.1.0-alpha.2](https://github.com/mattpjohnston/baro/milestone/6) | **Understand and manage several machines.** Compare hosts [#34](https://github.com/mattpjohnston/baro/issues/34), diagnose failures [#33](https://github.com/mattpjohnston/baro/issues/33) and transfer settings [#32](https://github.com/mattpjohnston/baro/issues/32). Verify access grants [#30](https://github.com/mattpjohnston/baro/issues/30) and [remote configuration](#remote-daemon-administration) [#31](https://github.com/mattpjohnston/baro/issues/31). Test real peer connections [#7](https://github.com/mattpjohnston/baro/issues/7), GUI memory [#11](https://github.com/mattpjohnston/baro/issues/11), resource costs [#13](https://github.com/mattpjohnston/baro/issues/13) and sustained recovery [#24](https://github.com/mattpjohnston/baro/issues/24), including the Windows VM. Deliver versioned workload queries with optional session filters and scoped events [#44](https://github.com/mattpjohnston/baro/issues/44), task markers and portable redacted incidents [#45](https://github.com/mattpjohnston/baro/issues/45). |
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

Review the [GUI, TUI and CLI workflows](DESIGN.md#three-first-class-interfaces) for each release. Compare the same hosts, permissions and data across all three.

### Distribution and upgrade design

For the beta, evaluate RPM, DEB and AppImage, Homebrew Cask and WinGet. Provide repeatable `install.sh` and `install.ps1` installers. Test service integration with systemd, launchd and Windows services, including local and SSH daemon installation and updates from the GUI, TUI and CLI.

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
