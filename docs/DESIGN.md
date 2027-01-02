# Baro Design Specification

This document describes the intended product and interaction design. [PLAN.md](../PLAN.md) tracks implementation status, verification and open gaps.

## 1. Product thesis

Baro helps people and software agents investigate a slowdown, identify which workloads changed and understand what the evidence supports. Start with the symptom, compare it with a representative earlier reading and keep that investigation intact through interruption. A quiet overview should serve developers, gamers and server operators even when no agent is present.

### Three first-class interfaces

Design every shared task around the result a person wants. Someone who opens the desktop app can configure Baro without a shell. Someone working over SSH can complete the same task entirely inside the TUI. A script can perform it without a display, interactive prompt or terminal. These are design requirements. [The release plan](../PLAN.md#3-release-roadmap) identifies the gaps.

| Task | Desktop GUI | Interactive TUI | Scriptable CLI |
| --- | --- | --- | --- |
| Understand a spike | Scrub the ribbon and inspect the workload | Pause, step through samples and open details | Query retained history by host and time for the same health verdict and workload details, with explicit gaps |
| Trace delegated work | Expand a session into tasks, workers and processes in the inspector | Follow parent and child rows with keyboard navigation | Resolve the current session and query a bounded tree with attribution sources |
| Share evidence | Preview redactions, export and reopen an incident | Mark a range, review fields and save or reopen by keyboard | Export a versioned report with scope, coverage and replay timestamps |
| Decide when to run | Inspect local and remote headroom and its freshness | Compare eligible hosts in a compact list | Request bounded advice with explicit requirements and timeout |
| Compare runs | Select two recorded runs and inspect changes | Pin the first run and step through differences | Record matched runs and compare cost, variability and missing evidence |
| Configure a view | Open Manage lenses from the rail, Settings or palette, edit and preview | Open the picker, edit with the keyboard and preview in the available space | List, create, change or remove a lens with explicit arguments and inspect saved settings |
| Manage hosts | Add, test, reorder endpoints and remove in Settings or the rail | Manage and test peers in the host switcher | Manage the registry and inspect connection results without a TTY |
| Configure local recording | Adjust sampling and retention in Settings and preview the history duration | Edit the same values with the keyboard, review the duration and reset to defaults | Inspect, set and reset persistent local daemon settings and read the result as JSON |
| Administer a remote daemon | Open daemon settings on the selected host, review changes and confirm a restart | Open the same controls from the host switcher, review and confirm by keyboard | Specify the target, inspect permissions, edit settings and confirm disruptive operations explicitly |
| Back up or restore settings | Select categories and preview changes before import | Choose a path and review conflicts by keyboard | Export, validate, preview and apply a versioned file with an explicit conflict policy |
| Synchronize devices | Select devices and categories in Settings and compare conflicts | Pause sync and resolve offline edits in a compact comparison | Enroll or remove a device, inspect status and resolve conflicts noninteractively |
| Compare hosts | Open the fleet overview and drill into a host’s timeline | Sort and filter a compact host list and open details | Request bounded text or JSON results with a timestamp and status for each peer |
| Diagnose missing data | Open diagnostics from the host or metric | Inspect collector errors, permissions and recent logs by keyboard | Request a bounded, redacted report for an explicit target |
| Respond to alerts | Configure rules and open the incident from a notification | Review, acknowledge and mute alerts without losing focus | Configure rules and query or acknowledge incidents using stable identifiers |
| Manage a process | Inspect a live process and confirm the machine and action | Review a fixed selection, then confirm or cancel | Specify the target and process identity, confirm explicitly and read the outcome |
| Recover from a problem | Explain the affected host and offer a relevant action | Keep the error and recovery keys visible without losing selection | Provide actionable diagnostics on stderr, stable exit codes and parseable output on stdout |

A shared feature uses the same names, defaults, settings, units and failure semantics throughout. Each interface can also specialize. Tray and HUD windows belong to the desktop. Narrow-pane navigation belongs to the TUI. Piping JSON belongs to the CLI.

When editing local recording settings, identify the local machine even if a remote host is selected. Show saved values alongside the active settings. Distinguish the estimated recording duration from the range currently available to inspect, including gaps. If the daemon is offline, say so. If applying a change requires a restart, explain the potential loss of buffered history and offer a separate restart action in the same interface.

Prioritize these signals in the overview.

- **Utilization alongside pressure.** A busy CPU or GPU can be healthy. Queue wait, reclaim, throttling and stalls help identify when a resource actually constrains work.
- **Memory in context.** Show capacity, availability and relevant OS signals such as reclaimable cache, compressed memory and pageout velocity wherever those readings exist.
- **Related processes as workloads.** A coding agent may launch language servers, Node/Python subprocesses and test runners. Grouping these processes helps attribute resource consumption to an activity.
- **Compact, calm visuals.** Use horizontal gauges, small graphs, restrained color and whitespace. Keep room for workload detail and adapt the workspace to narrow terminal splits.
- **Recent history and multiple hosts.** Preserve the context needed to investigate a spike and switch across machines without losing the monitoring workspace.

---

## 2. Research foundation

### 1. Utilization, saturation and errors
For every primary hardware subsystem (**CPU**, **Memory**, **GPU/Compute**, **Storage I/O**, **Network**), Baro pairs three orthogonal signals:
- **Utilization:** Fraction of capacity actively busy.
- **Saturation / Pressure:** Time work spent *waiting* in a queue or stalled on a resource across every lens and platform:
  - *CPU / Memory / I/O:* Linux `/proc/pressure/{cpu,memory,io,irq}` (`some` / `full` over 10s / 60s / 300s), macOS kernel `memory_pressure` / compressed ratio / pageout velocity, Windows commit/pagefile pressure + PDH disk/processor queues.
  - *Frame Pacing (`Frametime` and `GPU Busy`):* PresentMon on Windows and planned opt-in timing providers for Linux and macOS. Comparisons between frame duration and GPU work help diagnose possible constraints. Frame caps, VSync, pipeline delays and timing quality also influence these readings.
- **Errors & Throttling:** Surface available evidence of thermal or power throttling, network drops/errors, memory pressure and frame-pacing anomalies. More granular error and throttle counters are future metrics.

### 2. Information density
- **Zero nested boxes:** Replace ASCII cages with calm spacing, hairline horizontal dividers (`1px` in GUI, `─` in TUI), and crisp typographic contrast.
- **Calm baseline, semantic color only:** Healthy readings stay neutral (slate ink and quiet instrument blue). Color appears **only on exception**: amber for rising saturation/pressure, matte coral-red for active stalls, throttling, or dropped frames.
- **Gauges and history.** Use compact horizontal gauges for utilization and headroom. Add inline trends only when the full history is hidden.
- **Single-screen overview fit:** Keep the verdict, the affected resource and the leading workload visible together without scrolling.

### 3. From overview to evidence
- **Overview (1-second Perception):** Top Health Verdict + Signature Pressure Ribbon + 4–5 subsystem rows + top grouped Workloads.
- **Lens & Filter (5-second Comprehension):** Default provides a stable overview. Optional Auto and user-configured workload lenses re-prioritize telemetry for a particular activity or machine. Digit shortcuts select the first nine visible lenses. The TUI offers a full lens picker (`v`) and cycling (`V`).
- **Details on Demand (Deep Triage & Projection):** `Enter` opens the selected workload’s process details. Time-travel scrubbing helps explain recent spikes. Subsystem inspectors, open sockets/FDs and headroom projection are possible extensions.

---

## 3. Workspace and interaction

Keep the selected host, interval and workload in view as the user moves from an overview to an explanation.

1. **Host selection.** A collapsible sidebar lists the hosts in this workspace and the freshness of their readings. Manage saved hosts and endpoint order in Settings. Switching hosts transitions the entire workspace. The TUI offers direct host selection and a host switcher. Optional registry sync is planned for Beta 1.
2. **Always-on background recording (`barod`).** The daemon continues collecting even when the UI closes. A missing daemon starts automatically by default. Its default capacity is 900 samples, about 15 minutes at 1 Hz. Show the history range each client can actually inspect.
3. **Native-first craft, tray and Quick-Glance.** GPUI renders with Metal (macOS), wgpu with Vulkan preferred and GL fallback (Linux), and Direct3D 11 (Windows). Native appearance, comfortable/compact density, inactive-window dimming and a calm tray indicator support ambient monitoring. Click the tray icon to open the Quick-Glance popover or use the context menu to switch hosts, toggle the HUD and quit. In-app shortcuts and tray entries provide access today. OS-wide shortcuts and updates are potential extensions.
4. **Activity and attention grouping.** Baro places related workloads in stable groups by urgency.
   - **Pressured** — workloads associated with a detected system constraint.
   - **Active** — meaningful ongoing CPU, GPU or I/O activity.
   - **Background** — lighter activity that may still consume resources.
   Keep selection attached to the workload. Update values immediately and wait for a meaningful, sustained change before moving a row. Preserve column positions, alert space and action targets as numbers change and warnings come and go.
5. **Workload grouping.** Use ancestry, explicit workload labels (`BARO_WORKLOAD`) and available session tags (`TMUX_PANE`, `ZELLIJ_SESSION_NAME` or `REX_BLOCK`) to group related processes. Working directory provides context. Container and Job Object grouping are potential extensions. Fourteen spawned child processes can collapse into one readable workload row like `Claude Code · Baro    14 processes`.
6. **Consistent actions.** Support keyboard navigation and the GUI command palette (`Cmd/Ctrl+K`). The TUI supports direct keys and a `/` filter. Broader programmatic action control and modal leader chords remain proposals.

### Cross-host that feels local

A good remote experience keeps peer history and health visible without opening additional terminal or desktop sessions. The following are experience goals. Real-host latency, bandwidth and history verification are tracked in [alpha 2](https://github.com/mattpjohnston/baro/milestone/6).

1. **Unified host identity.** Localhost and remote hosts share the same peer rail or TUI host switcher.
2. **Pre-warmed history.** Collect and stream background history so switching hosts can paint immediately from available local data. Target <8 ms switching and measure real peer memory use.
3. **Ambient health.** Keep peer status, latency and available power readings visible in the sidebar. Use subdued status colors and draw attention when a peer encounters pressure or stalls.
4. **Reconnect backfill.** After sleep or disconnection, request frames still retained by the daemon. Expose gaps when history is unavailable or has expired instead of filling them with invented readings.
5. **Offline degradation.** Show disconnected peers with their cached history and clear connection status. Inspection remains available for retained snapshots. Preserve unsaved drafts for review after reconnect. Never submit them automatically.
6. **Remote administration.** In [Alpha 2](../PLAN.md#remote-daemon-administration), distinguish a saved connection on this device from recording settings on the verified target. Show the machine, access level, persistent or session-only status and supported actions. Let the owner grant and revoke access in every interface. Keep read-only monitoring useful when administration is unavailable.
7. **Confirmation and recovery.** Keep the verified machine visible through review, confirmation and completion. Show any history impact. After a lost reply or restart, check the same daemon’s status before offering another attempt. A host switch must never redirect a pending action. Beta adds installation and update recovery for remote services. Process controls need a separate grant and a fresh check of the selected process in 1.0.

### Fleet overview and alerts

Keep Default as the starting view for a single host. The fleet overview should answer which machine needs attention and why. Show connection state, sample age and the strongest pressure signal. Keep stale and offline hosts visible. Preserve the selected machine through sorting, filtering and reconnects. Opening a host should preserve a route back to the same list.

A lens controls presentation. Saved alerts follow the host even when the relevant chart is hidden. Give sustained conditions one incident with a start, recovery and acknowledgement state. Suppress duplicates during reconnects. Keep desktop notifications optional and provide incident history in every interface.

---

## 4. Visual System & Tokens

### Deliberate Palette Rules
- Healthy baselines are calm and quiet.
- No neon gradients, no rainbow bars, no decorative shadows, no all-caps tracked eyebrow labels.
- Semantic color means *something requires attention*.

#### Dark Instrument Palette
| Token | Hex | Role |
| :--- | :--- | :--- |
| `bg.canvas` | `#121417` | Main workspace background (cool slate-obsidian) |
| `bg.rail` | `#171A1F` | Collapsible host/lens rail and inspector drawer |
| `bg.hover` | `#1E2229` | Row hover and active keyboard selection |
| `border.hairline` | `#272C35` | `1px` structural dividers between sections and rows |
| `text.primary` | `#E6E9EF` | Primary labels, metric values, active workload names |
| `text.secondary` | `#8B94A3` | Units, working directories, axis ticks, secondary metadata |
| `track.empty` | `#2E3440` | Unfilled gauge track and quiet sparkline baseline |
| `accent.instrument` | `#6E9EF2` | Active focus ring, time-scrub cursor, steady gauge fill |
| `status.healthy` | `#5FB38A` | `6px` status indicator dot only when system is healthy |
| `status.pressure` | `#D99B38` | Saturation, rising PSI `some`, elevated memory pressure, warm thermals |
| `status.stall` | `#E0565B` | Active PSI `full`, throttling, dropped frames, OOM risk, errors |

#### Daylight Palette (Light GUI)
| Token | Hex | Role |
| :--- | :--- | :--- |
| `bg.canvas` | `#F5F6F8` | Main workspace background |
| `bg.rail` | `#ECEFF3` | Collapsible host/lens rail and inspector drawer |
| `bg.hover` | `#E3E7EE` | Row hover and active keyboard selection |
| `border.hairline` | `#D8DEE6` | `1px` structural dividers |
| `text.primary` | `#171A1F` | Primary labels and metric values |
| `text.secondary` | `#5A6475` | Units, paths, secondary metadata |
| `track.empty` | `#DCE2EC` | Unfilled gauge track |
| `accent.instrument` | `#3B6FD4` | Calibrated darker focus/steady gauge blue for light contrast |
| `status.healthy` | `#2E8B63` | `6px` healthy dot |
| `status.pressure` | `#B87814` | Calibrated darker amber for light contrast |
| `status.stall` | `#C7383E` | Calibrated darker crimson for light contrast |

#### Unified & TUI Theming
- **Unified Chrome + Content Theme Engine:** Both the GPUI chrome (rail, palette, inspector) and TUI support **Ghostty `key = value` theme file import**. The desktop also supports native themes, `comfortable` and `compact` density, and inactive-window dimming that wakes on peer pressure.
- **TUI Default (`inherit`):** Uses terminal foreground/background and standard ANSI palette slots so Baro immediately matches Ghostty, Kitty, Alacritty, or any user terminal colorscheme.
- **Bundled Truecolor Themes:** Optional `dark` and `daylight` matching the exact hex tokens above for 24-bit terminals and GPUI.

### Typography

Use sentence case everywhere. The desktop embeds [Geist Sans](../crates/baro-gui/fonts/Geist/OFL.txt) (Regular, Medium, SemiBold, and Bold) for headings, navigation, controls, workload names, and prose, and [Paper Mono](../crates/baro-gui/fonts/PaperMono/OFL.txt) (Regular and Medium) for readings, timestamps, units, paths, and identifiers. OS-owned menus, system dialogs, and window chrome retain system typography. Packages include both font licences in `THIRD-PARTY-NOTICES.txt`. The terminal controls its own font.

Right-align readings and reserve space for signs, units and missing values. Check the widest readings at actual row height in both densities and at native display scales. Changing a value must leave its label, neighboring controls and the selected row in place.

---

## 5. Investigating a performance problem

### Investigating work

Use the same recorded incident across all three interfaces. These are usability targets to test with people.

| Elapsed | Question | Evidence |
| --- | --- | --- |
| 1 second | Is the machine healthy? | Host, freshness, recording state and one verdict |
| 3 seconds | What is constrained? | Name the resource and distinguish use, waiting and errors |
| 5 seconds | Which work was involved? | Stable workload rows with application, project and resource context |
| 15 seconds | What changed, when and how sure are we? | Selected time, reference period, deltas, missing evidence and a reproducible comparison |

Keep Healthy quiet. A Notice records an observation such as an isolated packet drop. Pressured requires evidence of meaningful contention or sustained degradation. Stalled means work is significantly impeded. Network counters alone cannot show a stall. Keep unknown data distinct from an observed zero. State suspected causes as hypotheses and show competing explanations.

**Pressure ribbon.** Draw one thin trace per selected resource with a common time axis and cursor. Label the retained duration and the peak for that interval. Mark network events separately from throughput. Use subdued historical markers, reserve strong emphasis for the selected incident and current constraints, and leave gaps where a provider has no measurement. A missing GPU cannot yield a 0% peak.

**Resource rows.** Show the reading at the selected time, utilization gauge and available context. Label waiting, errors and measured power separately. Keep network rates in bytes per second without an invented capacity. Remove the miniature history wherever the full trace is present. Move detailed evidence into inspection as space runs out.

**Comparison.** Drag in the GUI or pause with Space and step with `[` and `]` in the TUI. Move the cursor, rows, workloads and inspector together. Automatic comparison selects a representative recorded moment from the latest unconstrained period. Show duration and count, disclose short history, and preserve manual pins exactly. Show gaps and incomplete membership. A comparison cannot prove causality. [Replay the same pair in the CLI](../README.md#investigate-a-stall).

**Handoff.** Give the reader one next action after a comparison. They can inspect the workload or preview exactly what another person will receive. A reopened [report](../PLAN.md#portable-evidence-and-offline-replay) should show the same comparison, its source and any omitted evidence. Label it offline and keep live controls out of view.

### Visual stability

Keep the selected sample, comparison baseline and inspected workload with their host. A refresh may add evidence. It must never move an investigation to a neighbouring sample or another workload. Label demo data and stale readings. If a sample expires, explain how to resume. If a workload is absent from a sample, keep its inspector distinct from whatever occupies its former row.

> Live data should change constantly. The controls, reading positions and interaction targets should remain predictable.

Reserve space for health changes, use aligned tabular values and fit whole readings with units. Hide lower-priority context first. Keep focus, hover, selection, scroll position and an active drag attached to the same object through refresh. If it disappears, explain the loss. Avoid retargeting an action to a different workload. Reorder after sustained changes, respecting frozen selections. Keep transitions interruptible and preserve the final position with motion disabled. A lens change or resize may reflow content deliberately.

Exercise Healthy, Notice, Pressured, Stalled and recovery, changing digit widths, long Unicode names, intermittent sensors, disappearing processes and incoming peers. Check control bounds and hit targets in the workspace, inspectors, Settings, Quick-Glance and HUD. Check terminal columns at 45, 58, 82, 100, 116 and 148 cells. Preserve CLI field meanings, units and scriptable errors as telemetry changes. Treat movement on a routine refresh as a regression.

### Sessions and tasks

Use names such as **Codex · Baro** or **Antigravity · Latis** where the project is identifiable. Reserve **QEMU · Windows verification** for an explicitly labelled workload. Preserve the useful end of ambiguous paths. Keep raw identity available and keep duplicate names distinct. A display name never grants control.

Keep standalone services, games and scheduled jobs in the same workload list as interactive builds. A missing [session link](../ARCHITECTURE.md#session-associations) needs no warning or placeholder row. In the inspector, distinguish confirmed absence from unknown attribution and label supported links as declared, inherited or inferred. Show delegated workers there and task markers on the timeline. Keep reported task status distinct from observed resource use. An optional integration may offer a shortcut only when it can verify the exact live target. Make redaction previews and offline replay part of sharing an incident. Keep assistant features optional and leave the default workspace free of persistent chat or agent-specific navigation.

---

## 6. Workspace and navigation

### A. Desktop GUI (GPUI native window)

The [approved desktop study](../desktop-study.html) is the visual reference for the native app. Open it locally, drag across a trace, then open Settings and try Motion, Interface and Lenses. The study uses sample data and resets on reload. [The lens guide](../LENSES.md) defines the full set of metrics, presets and editing rules.

**Native workspace target.** The current app uses in-window panels. In the next layout, keep the primary workload and a single investigation action visible without scrolling at both 900 × 510 and 1120 × 510. Give the timeline, selected readings and workloads the available space before secondary detail. Show the comparison alongside the trace and keep the selected sample visible. Switching hosts and returning should restore the cursor, pin, workload, scroll position and keyboard focus. Quick-Glance should open that same host and moment or explain what is missing.

**Navigation.** Keep the host and current lens in a quiet title bar. Use the platform’s window controls, menus, focus indicators and shortcuts. Group hosts and lenses in a collapsible sidebar with a single selection per group. Keep Settings and Manage lenses reachable when the sidebar is hidden. Put density, appearance and HUD actions in View and the command palette.

**History and detail.** Align the pressure tracks over the workload table. Keep the recording state, selected time and any constraint visible when the sidebar collapses. Drag on any track or step by keyboard to inspect one sample across the entire window. Keep the row under inspection stable. Open member processes in the inspector with Enter and return focus to the same workload on close. Keep subsystem details accessible and provide an explicit way back to live data.

**Settings target.** Use a separate, searchable native window so the monitor stays visible. Group controls by task, align values and separate related rows with hairlines. Keep saved hosts and connection details here. Preview appearance choices with the same trace, workload and reading. Let people change density, show or hide lenses and try motion without altering the daemon. Recording changes retain the explicit target, save and restart steps described [above](#three-first-class-interfaces).

**Motion.** The vertical cursor and numeric values snap to the selected sample. Wake fades in the direction the cursor came from. Ripple marks the selected point with a ring. Provide an interactive preview with Snappy, Natural and Off. Honour system reduced motion, stop effects when hidden or settled and keep every reading available with motion off. The [study notes](../INTERACTION_STUDY.md#desktop-design-study--december-2026) describe timing experiments and when to consider shaders.

**Investigating a stall.** Start with the active host, the later sample and a representative reading from the preceding unconstrained period. Show both times and the elapsed interval, the health change, the resource deltas and then the largest workload changes. Pinning an earlier moment replaces automatic baseline selection. Preserve gaps and incomplete-process warnings. If a pin expires, say so and let the person pick another. Never claim a workload caused a stall solely from two samples.

**Small surfaces.** Quick-Glance uses the latest 60 raw samples up to the cursor, even when the full ribbon groups older samples. Keep the numeric value beside its trace. Use a plain bar for known percentages when there is insufficient history. Leave the space empty for rates without a known maximum. Reserve the blue dial mark for the app icon and About. Keep onboarding available through Help so it can be revisited without obstructing live monitoring.

### B. Terminal UI (Ratatui — Responsive Breakpoints)

#### 1. Full terminal

Keep the host and verdict above the history, with one reserved line for evidence. Show historical peaks beside the traces. Put current or selected values in resource rows below. Give the remaining height to workload groups and retain a fixed shortcut bar. For example, a 55% memory reading below a 78% historical peak answers two different questions.

#### 2. Compact Terminal (80×24 example)
- Use short inline trends for utilization when the ribbon is hidden. Show the actual elapsed span when it is visible.
- Keep storage and network separate. Show throughput and event counts without implying a known link capacity.

#### 3. Narrow Split (`< 70 cols` inside terminal split panes)
- At 58 × 24, verify by keyboard that the source, freshness and comparison action remain discoverable. Follow the spike through comparison and inspection, then return to live data. Keep complete values and units.
- Drop sparklines and secondary columns first. Keep health, single-line resource readings and workload names aligned without wrapping.

---

## 7. Default, Auto and custom workload lenses

Baro is a general-purpose monitor with optional workload-specific views. The outer frame, navigation and calm typography remain consistent while each lens selects its own emphasis. Lens definitions are shared between the terminal and desktop UI. See [LENSES.md](../LENSES.md) for configuration and management.

### Default

The initial view is a predictable overview of system utilization, pressure and workload activity. Its organization remains stable regardless of the current task. Default remains available as a fallback.

### Auto

Select a lens suited to observed workload signals, such as a live frame-timing stream, high accelerator activity or several tagged development sessions. Only visible lenses with an eligible Auto trigger participate. In live mode, switch after three consecutive matching samples, including a return to Default when no condition matches. Hold automatic lens switches while an inspector or pinned baseline is open (surfacing a quiet `Auto suggests <Lens> (held while inspecting)` note while continuing to update live health and readings immediately), then apply the transition once inspection closes. Evaluate individual samples directly during scrubbing. Host-level ambient peer health stays decoupled from Auto lens switches and per-lens presentation thresholds (with dedicated per-host alert rules tracked separately). The Server preset starts with manual selection and can opt into a storage-pressure trigger. Users can hide Auto and choose lenses directly.

### Editing and saving

The desktop editor should preview the selected host’s real data while the user changes rows, charts, grouping, sort, columns, filters, warnings and Auto rules. Keep a clear path back to the original settings. In the terminal, offer the same choices in a keyboard-driven editor with visible save, cancel and preview controls. Preserve usability below 70 columns. The CLI supports explicit edits and inspection with `baro lenses list --json`.

Apply a saved edit immediately across running clients. Cancel discards the draft. On a validation failure, preserve the draft and identify the field that needs attention. On conflicting edits, preserve the last successful save and offer a way to reconcile changes. If the active lens disappears, switch to Default and explain why. Restore focus to the prior selection where possible.

### Optional presets

| Preset | Typical purpose |
| :--- | :--- |
| Development | Concurrent coding agents, builds, language servers and process-tree memory footprint |
| Compute | ML training, inference and compute jobs with accelerator utilization and memory emphasis |
| Gaming | Frame pacing when available, thermal headroom, GPU and CPU utilization |
| Server | CPU, memory pressure, storage latency and network activity |

A preset is an editable lens. Users can hide, delete, duplicate, rename, restore and reorder presets, create their own lenses and set a preferred view for each host. Configurable fields include displayed metrics and charts, trailing workload column, grouping, sorting, filtering and warning thresholds for CPU PSI and memory pressure. Availability of a telemetry reading depends on the host and OS. An unavailable value should be clearly indicated.

The Gaming HUD is a separate window behavior. It should remain available when another lens is selected. When native click-through is unsupported, the workspace provides an in-window fallback.

### Platform telemetry and parity

The view vocabulary is shared across operating systems. Equivalent diagnostic signals are collected when supported, but OS-specific pressure readings and accelerator capabilities differ.

| Feature | Linux | macOS | Windows |
| :--- | :--- | :--- | :--- |
| **Process groups and pressure** | procfs, session tags, PSI | libproc physical footprint, memory pressure, swap/pageouts | NT process inventory, session tags, Win32 commit and PDH queues |
| **GPU metrics** | Compatible DRM/sysfs/hwmon, optional NVIDIA NVML | IOKit GPU metrics, IOReport/SMC power and sensors | DXGI and PDH, optional NVIDIA NVML |
| **Game frame pacing** | Planned Vulkan/OpenGL provider | Planned Metal provider | Optional PresentMon API 3.3+, physical game verification pending |
| **Detached HUD** | Wayland layer shell or X11 shape | NSPanel click-through | Layered topmost window when supported, in-window fallback for incompatible composition path |
| **Native tray** | StatusNotifierItem over D-Bus | NSStatusItem and GPUI popover | Shell_NotifyIcon and GPUI popover |

The current frame schema provides frametime, 1% low FPS, GPU busy time and game name. Show a waiting state when a fresh stream is absent. Frame pacing and GPU workload can suggest the origin of a stutter. Diagnostic labels should account for frame caps and timing uncertainty.
