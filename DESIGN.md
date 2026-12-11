# Baro Design Specification

## 1. Product Thesis & Autopsy of `htop` and `btop`

Baro exists because existing system monitors force a false choice between **dated utility** and **noisy decoration**.

### Why `htop` Feels Outdated & Incomplete
- **1990s spreadsheet UX:** Fixed `F1`–`F10` footer menus, modal setup screens, and flat process tables designed before GPUs, neural accelerators, or multi-agent workflows existed.
- **Wasted top-third real estate:** Drawing 16–64 identical per-core ASCII bars eats prime above-the-fold space to answer a question better served by one utilization bullet, P/E or CCD skew, and run-queue saturation.
- **Blind to modern hardware:** No native GPU compute/VRAM, Apple Neural Engine (ANE), power/wattage, thermal throttling reasons, NVMe queue depth, or Linux Pressure Stall Information (PSI). You end up opening `htop`, `nvidia-smi`/`amdgpu_top`, and `iostat` side by side.

### Why `btop` Feels Stressful & Cluttered
- **Low data-ink ratio:** Nearly every metric sits inside nested rounded Unicode box borders with titles, sub-titles, and legends. More screen cells draw chrome than data.
- **"Christmas tree" color noise:** Continuous neon rainbow gradients on CPU graphs, memory bars, and network boxes make an idle system look like a thermal emergency. When everything screams for attention, genuine bottlenecks become invisible.
- **Brittle split-pane behavior:** Shrink a terminal or open a narrow split pane and `btop` squishes braille plots or collapses into unreadable boxes.
- **Heavy terminal redraws:** Repainting full-screen braille canvases every tick wastes bandwidth and feels sluggish over high-latency SSH connections.

### Three Deeper Design Flaws Both Tools Share
1. **Utilization without Saturation:** 95% CPU during a clean compilation or training loop is healthy; 40% CPU with a jammed run-queue or stalled page reclaim means the system is choking. Neither tool leads with queue wait or OS pressure.
2. **Misleading Memory Math:** Displaying `"48.2 / 64.0 GiB used"` without separating active/anonymous working memory from reclaimable page cache, macOS compressed memory, or swap pageout velocity causes constant false alarms while hiding real thrashing.
3. **Flat PID Soup:** Modern work does not happen as isolated PIDs. One AI coding agent spawns 10–25 child processes (CLI host, Node/Python runtime, MCP servers, LSPs, test runners). A flat PID list hides *which workload* owns your CPU, memory, and file descriptors.

---

## 2. Research Foundation

Baro's information architecture is built on four established engineering and visualization frameworks rather than aesthetic guesswork:

### 1. Brendan Gregg's USE Method + OS Pressure Signals
For every primary hardware subsystem (**CPU**, **Memory**, **GPU/Compute**, **Storage I/O**, **Network**), Baro pairs three orthogonal signals:
- **Utilization:** Fraction of capacity actively busy.
- **Saturation / Pressure:** Time work spent *waiting* in a queue or stalled on a resource across every lens and platform:
  - *CPU / Memory / I/O:* Linux `/proc/pressure/{cpu,memory,io,irq}` (`some` / `full` over 10s / 60s / 300s), macOS kernel `memory_pressure` / compressed ratio / pageout velocity, Windows commit/pagefile pressure + PDH disk/processor queues.
  - *Frame Pacing (`Frametime` vs. `GPU Busy`):* Windows (`PresentMonAPI2`), Linux (Vulkan/OpenGL present-timing layer via `VK_EXT_present_timing` / Wayland `wp_presentation`), and macOS (`IOAccelerator` GPU time + Metal drawable/HUD pacing). Comparing total `Frametime (ms)` against `GPU Busy (ms)` proves CPU-bound vs. GPU-bound frame stalls identically everywhere.
- **Errors & Throttling:** Dropped frames, thermal/power/voltage throttle flags (`THM`, `PWR`, `VREL`), ECC errors, TCP retransmits, or OOM proximity.

### 2. Edward Tufte & Stephen Few (Information Density Without Noise)
- **Zero nested boxes:** Replace ASCII cages with calm spacing, hairline horizontal dividers (`1px` in GUI, `─` in TUI), and crisp typographic contrast.
- **Calm baseline, semantic color only:** Healthy readings stay neutral (slate ink and quiet instrument blue). Color appears **only on exception**: amber for rising saturation/pressure, matte coral-red for active stalls, throttling, or dropped frames.
- **Bullet gauges + inline sparklines:** Compact horizontal bullet bars (actual utilization + headroom marker) paired with word-sized historical sparklines replace giant multi-row area plots.
- **Single-screen overview fit:** Everything needed for a 1-second verdict fits above the fold without scrolling, grouped into 4–5 chunks aligned with working-memory limits (Cowan's ~4 chunks).

### 3. Shneiderman's Mantra & Endsley's Situation Awareness
- **Overview (1-second Perception):** Top Health Verdict + Signature Pressure Ribbon + 4–5 subsystem rows + top grouped Workloads.
- **Lens & Filter (5-second Comprehension):** One-key Workload Lenses (`1` Auto, `2` Agents, `3` ML & Compute, `4` Gaming) re-prioritize the telemetry most diagnostic for what you are doing right now.
- **Details on Demand (Deep Triage & Projection):** Hit `Enter` on any subsystem or workload group for per-core/CCD heatmaps, process tree, open sockets/FDs, headroom projection, or time-travel scrubbing back through recent spikes.

---

## 3. Design Inspiration from Superlogical & Rex

Baro borrows five core UX principles from Superlogical and Rex without copying terminal-multiplexer chrome:

1. **"Make everything feel local" (Unified Host Rail):**
   Never bury remote servers behind a clunky "local vs. cloud" mode switch. In the GUI, a collapsible left rail lists peer hosts (`mbp-m4`, `linux-ml`, `win-gaming`) with optional host icons, ordered multi-endpoint failover (`unix://` → `ts://` → `ssh://`), and a **home-synced registry** that carries your peers across devices (queuing offline edits until home is reachable). Clicking or hot-switching a host transitions the entire workspace seamlessly; in the TUI, `baro -S linux-ml` or `h` opens the same instant host switcher.
2. **Always-On Background Recording (`barod`):**
   Following Rex's persistent server model, `barod` keeps collecting a **15–60 minute ring buffer** even when zero UI windows are open (`--autostart` on first run). When a stutter happens and you summon Baro afterward, the spike is already captured in your Pressure Ribbon.
3. **Native-first Craft, Menu Bar / System Tray & Quick-Glance Floating Layer:**
   GPUI renders directly on **Metal (macOS)**, **Vulkan (Linux)**, and **DirectX 12 (Windows)** at up to 120 fps—no Electron, no WebView, no CSS layout reflow stutter. Window chrome respects each OS natively, with **`comfortable` vs. `compact` density**, opt-in glass translucency/blur, **inactive window dimming** (quieting unfocused monitors until an amber/coral anomaly wakes them), a global-hotkey **Quick-Glance floating layer**, and a calm **OS Menu Bar / System Tray indicator** (`NSStatusItem` on macOS, `StatusNotifierItem` over D-Bus on Linux, `Shell_NotifyIcon` on Windows). The tray glyph stays monochrome while every host is healthy, shifts only its small status dot to amber or crimson when localhost or a watched peer enters pressure or critical state, opens the Quick-Glance popover with one-click host switching on left-click, and exposes quick actions (`Open Baro`, `Toggle HUD Overlay`, `Switch Host`, `Update Status`, `Quit`) on right-click.
4. **Rex-style Activity & Attention Grouping:**
   Instead of letting `top`-style sorting jump rows out from under your pointer every second, Baro groups workloads into calm attention buckets inspired by Rex's Activity Mode:
   - **Pressured** (causing stalls, throttling, memory pressure, or dropped frames)
   - **Active** (meaningful ongoing CPU, GPU, or I/O activity)
   - **Idle** (parked background sessions)
   Rows use hysteresis (a brief 1-second spike does not promote/demote a row) and **automatic freeze-on-hover / freeze-on-select** so you never click or kill the wrong workload.
5. **Agent-native Process Awareness:**
   Baro groups process trees by parent session, generic pane/session tags (`BARO_WORKLOAD`, `TMUX_PANE`, `ZELLIJ_SESSION_NAME`, `REX_BLOCK`), working directory (`cwd`), or container/cgroup without coupling to any specific multiplexer binary. Fourteen spawned child processes (`node`, `python`, `mcp-server`, `rust-analyzer`) collapse into a single readable workload row like `claude-code  ~/repos/baro  14 procs`.
6. **Unified Action Registry, Leader Chords & Command Palette:**
   Keybindings, **one-shot modal leader chords** (e.g., leader key followed by `h` for host or `s` for spike), `Cmd/Ctrl+K` Command Palette (GUI), `/` or `:` (TUI), and CLI control (`baro -C <client> do ...`) all dispatch through the same typed action catalog.

### Cross-Host That Feels Local (Rex-Grade Mesh)

Most remote monitors fail because switching machines feels like opening an SSH session: modal connection prompts, blank loading screens, and empty charts that start collecting only after you look at them. Baro eliminates that seam with five guarantees:

1. **No "local vs. remote" UI split:** Localhost and remote machines use the exact same peer row in the collapsible left rail (GUI) or the instant host switcher `h` / `Ctrl+K` (TUI). There are no "Connect to server..." dialogs or separate remote tabs.
2. **Single-frame switching via pre-warmed ring buffers:** `baro` maintains lightweight background delta streams to configured peers (~600 KB RAM per peer for 5 minutes of snapshots). Switching from `mbp-m4` to `linux-ml` or `win-gaming` paints in `< 8 ms` with an already-populated 5-minute Pressure Ribbon—zero loading spinners.
3. **Ambient peer health:** Because peers stream compact summaries continuously (~1–3 KB/s each), every host's `6px` status dot, transport latency, and live wattage stay updated in the left rail. If `linux-ml` hits a dataloader stall while you are working on `mbp-m4`, its rail dot turns amber or coral-red immediately (with optional OS notification).
4. **Sleep/wake zero-gap backfill:** When a laptop wakes from sleep or roams between Wi-Fi and Tailscale, `baro` silently reconnects to `barod` and backfills missed snapshots from the remote daemon's ring buffer so the 5-minute Pressure Ribbon stays continuous without holes.
5. **Graceful offline degradation & identical remote actions:** Unreachable peers remain visible with a hollow dot (`Reconnecting`, plus last-seen timestamp) and stay scrubbable across their locally cached 5-minute history. Inspecting process trees (`Enter`) and terminating a workload tree (`Shift+K`) work identically across peers, with explicit host confirmation for remote kills.

---

## 4. Visual System & Tokens

### Deliberate Palette Rules
- Healthy baselines are calm and quiet.
- No neon gradients, no rainbow bars, no decorative shadows, no all-caps tracked eyebrow labels.
- Semantic color means *something requires attention*.

#### Dark Instrument Palette (Default GUI)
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
- **Unified Chrome + Content Theme Engine:** Both the GPUI chrome (rail, palette, inspector) and TUI support **Ghostty `key = value` theme file import**, alongside `comfortable` vs. `compact` density and **inactive window dimming** that wakes back to full contrast whenever an anomaly fires.
- **TUI Default (`inherit-terminal`):** Uses terminal foreground/background and standard ANSI palette slots so Baro immediately matches Ghostty, Kitty, Alacritty, or any user terminal colorscheme.
- **Bundled Truecolor Themes:** Optional `baro-dark` and `baro-daylight` matching the exact hex tokens above for 24-bit terminals and GPUI.

### Typography
- **UI Sans (GUI):** Native system UI sans (`SF Pro Text` on macOS, `Segoe UI Variable` on Windows, system sans/`Inter` on Linux) in **sentence case** everywhere (`Hosts`, `Lenses`, `Subsystems`, `Workloads`). Never use ALL-CAPS tracked labels.
- **Numeric & TUI Monospace:** Strict tabular numerals (`tnum` OpenType feature in GUI) so columns never shift horizontally as numbers tick. Respects user monospace preference (such as **Iosevka** or **JetBrains Mono**).
- **Hierarchy by weight and contrast, not box borders:** Metric values sit in crisp primary ink; units and context sit in smaller/muted secondary ink aligned cleanly to fixed columns.

---

## 5. The Signature Element: Pressure Ribbon & Time-Travel Scrubber

Baro spends its visual boldness in **one** place: the **Pressure Ribbon** spanning the top of the workspace.

```text
Pressure (last 5m)                                     Live   14:22:08   [●] Healthy
CPU   ▁▁▂▂▃▄▃▂▂▂▁▁▂▃▅▆▇█▆▄▃▂▁▁▁▂▂▃▃▂▁▁▁▁▁▁▁▁▁▂▃▃▂▂▁▁▁▁▁▁▁▁▁   38%   0.0% stall
MEM   ▃▃▃▃▃▃▄▄▄▅▅▅▅▅▆▆▇▇▇▆▅▅▅▅▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄   68%   18% pressure
GPU   ▁▁▁▁▁▁▂▂▃▃▄▅▅▅▅▄▃▂▁▁▁▁▁▁▁▁▁▁▁▂▃▄▅▅▆▇▇▇▆▆▅▄▄▃▂▁▁▁▁▁▁   74%   214W  64°C
I/O   ▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▂▄▆▄▂▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁   12%   0.2ms wait
                       ▲ -01:42s (scrubbed snapshot)
```

### How It Works
- **4 synchronized micro-tracks** (CPU, Memory Pressure, GPU/Frametime, I/O) render 5–15 minutes of in-memory 1 Hz snapshots at high DPI in GPUI (or crisp Unicode blocks / optional Kitty-Sixel raster in TUI).
- **Silent unless pressured:** Lines remain calm `#6E9EF2` / slate when healthy; amber (`#D99B38`) and coral-red (`#E0565B`) tick marks paint *only* on intervals where genuine saturation, stalls, thermal throttles, or frame-time spikes occurred.
- **Lockstep Time-Travel (inspired by Meta's `below`):** Dragging along the ribbon in GUI—or pressing `Space` to pause and `[` / `]` to step in TUI—rewinds **every** subsystem gauge and workload row in lockstep to that exact second so you can answer *"what spiked 90 seconds ago while I wasn't looking?"* without losing the spike to history.

---

## 6. Layout Wireframes (GUI & TUI)

### A. Desktop GUI (GPUI — 120 fps Native Window)

```text
┌───────────────────┬────────────────────────────────────────────────────────────────┐
│ Hosts             │ mbp-m4  |  up 6d 14h  |  42W (1h50m)      [●] Healthy  Cmd+K   │
│  ● mbp-m4  local     42W ├────────────────────────────────────────────────────────────────┤
│  ○ linux-ml  ts 4ms 268W │ Pressure (last 5m)                              Live 14:22:08  │
│  ○ win-gaming ssh12 312W │  CPU  [▁▁▂▃▅▇█▆▃▂▁▁▁▂▃▄▃▂▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁]  38%   no stall       │
│                          │  MEM  [▃▃▄▄▅▆▇▇▆▅▅▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄]  68%   18% pressure   │
│ Lenses                   │  GPU  [▁▁▁▂▄▆▇▆▄▂▁▁▁▁▁▁▁▂▃▄▆▇▇▆▄▃▂▁▁▁▁▁▁]  14%   6W  54°C       │
│  1 Auto                  │  I/O  [▁▁▁▁▁▁▁▁▂▅▄▂▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁]   8%   0.2ms wait     │
│  2 Agents  ◀             ├────────────────────────────────────────────────────────────────┤
│  3 ML & Compute          │ Subsystems                                                     │
│  4 Gaming                │  CPU      [███████░░░░░░░░░]   38%   P 48%  E 22%   62°C  ok   │
│                          │  Memory   [███████████░░░░░]   68%   Comp 9.2G  Swap 0.4G      │
│                          │  GPU/ANE  [██░░░░░░░░░░░░░░]   14%   GPU 6W  ANE 2W  54°C      │
│                          │  Storage  [█░░░░░░░░░░░░░░░]   R 120M/s  W 45M/s   0.2ms wait  │
│                          │  Network  [█░░░░░░░░░░░░░░░]   Rx 8.4M   Tx 1.2M   0 drops     │
│                          ├────────────────────────────────────────────────────────────────┤
│                          │ Workloads (grouped by session and cwd)   Procs   CPU   Mem  IO │
│                          │  Pressured                                                     │
│                          │   ▸ codex        ~/repos/web-app            11  142%  4.9G 1.4 │
│                          │  Active                                                        │
│                          │   ▸ claude-code  ~/repos/baro               14   88%  3.2G 0.8 │
│                          │   ▸ docker       postgres + redis            9   14%  2.2G  12 │
│                          │   ▸ ghostty      6 shells + lsp             19   11%  1.6G 0.1 │
│                          │  Idle                                                          │
│                          │   ▸ browser      18 tabs                    26    3%  5.8G 0.0 │
├───────────────────┴────────────────────────────────────────────────────────────────┤
│ Inspect: Enter   Kill tree: Shift+K   Pause/Scrub: Space   Sidebar: [   Lens: 1-4  │
└────────────────────────────────────────────────────────────────────────────────────┘
```

- **Collapsible Left Rail (`[`):** Tucks completely away for compact single-window monitoring, leaving only the calm workspace canvas.
- **Detail Inspector Drawer (`Enter`):** Slides open cleanly on the right (or expands inline in TUI) showing the selected workload's process tree, open sockets/FDs, GPU FD allocations, or per-core/CCD heatmap without leaving the overview context.

### B. Terminal UI (Ratatui — Responsive Breakpoints)

#### 1. Full Terminal (`>= 100×30`)
```text
 linux-ml   up 14d 03h   268W   ML & Compute                              ● Healthy
─────────────────────────────────────────────────────────────────────────────────────
 CPU      64%  [██████████░░░░░░]  5800X3D 8C/16T   ▂▃▅▇▆▅▄▃   71°C   0.0% psi
 Memory   71%  [███████████░░░░░]  Anon 41G  Cache 18G         18% some  0% full
 GPU 0    94%  [███████████████░]  RX 6800 XT  13.4/16G  212W  74°C junc  no throttle
 I/O      18%  [███░░░░░░░░░░░░░]  R 640M/s  W 88M/s   nvme0   0.3ms wait  0.0% psi
─────────────────────────────────────────────────────────────────────────────────────
 Workloads                                        Procs     CPU    Mem    VRAM    IO
 Pressured
  ▸ train_eval.py  ~/work/vision-ft                  4     410%   24.1G  13.1G  512M
 Active
  ▸ vllm-serve     ~/work/serve                      7      92%   12.4G   0.0G   18M
  ▸ cargo-watch    ~/repos/baro                      6      48%    1.8G   0.0G   42M
 Idle
  ▸ tmux: server   4 sessions                        9       2%    0.3G   0.0G    0M
─────────────────────────────────────────────────────────────────────────────────────
 [1]Auto [2]Agents [3]ML [4]Game   [/]Filter  [Space]Pause  [[]Scrub  [Enter]Inspect
```

#### 2. Compact Terminal (`80×24`)
- Collapses the 5-minute ribbon into inline 8-character sparklines on each subsystem row.
- Merges Storage and Network onto one compact `I/O & Net` line, keeping 5 rows for Workloads visible without overflow.

#### 3. Narrow Split (`< 70 cols` inside terminal split panes)
- Drops sparklines and secondary columns (`VRAM`, `IO`), keeping **Health + 4 single-line utilization/pressure indicators + Top 6 Workloads (`Name | CPU | Mem`)** cleanly aligned with zero text wrapping or box breakage.

---

## 7. Adaptive Workload Lenses (Detailed Specification)

Every lens (`1` Auto, `2` Agents, `3` ML & Compute, `4` Gaming) and every view (including the click-through Gaming HUD overlay and Detail Inspector) is **cross-platform with identical features and layout across Windows, Linux, and macOS**.

The outer frame, navigation keys, and calm typography never change. Switching lenses (`1`–`4`, or automatic detection in `Auto`) swaps the middle subsystem telemetry and workload columns to answer the exact bottleneck question for that workload, regardless of which OS host you are viewing.

### Lens 1: Auto / General
- **When active:** Default everyday monitoring; automatically recommends or engages a specialized lens when a strong signal appears (`>= 2` distinct `session_tag` groups for `Agents`, sustained high GPU/VRAM compute for `ML & Compute`, or an active frame-pacing stream for `Gaming`).
- **Focus:** Clean USE + Pressure across CPU, Memory, GPU, Storage, Network, plus Attention-grouped Workloads (`Pressured` / `Active` / `Idle`).

### Lens 2: Agents Lens (Multi-Agent Coding & Concurrent Workloads)
Available identically across macOS, Linux, and Windows for running 10–15 concurrent coding agents, builds, LSPs, and local services:
- **Process-Tree & Session Rollups:** Groups child trees by parent session, generic pane/session tags (`BARO_WORKLOAD`, `TMUX_PANE`, `ZELLIJ_SESSION_NAME`, `REX_BLOCK`), working directory (`cwd`), or container/cgroup without coupling to any multiplexer runtime. Displays total child count, aggregate CPU, private/physical memory footprint, and active subprocess command.
- **Memory & Pressure Focus:** Shows macOS kernel `memory_pressure` + **Compressed RAM** + swap pageouts on Apple Silicon, `Anon` working set + memory PSI + swap on Linux, and `WorkingSetPrivate` + commit pressure + pagefile I/O on Windows.
- **Platform Core / Accelerator Detail:** P-core vs. E-core cluster split, GPU, and ANE watts on Apple Silicon (via sudoless `IOReport` / `SMC` / `IOKit`); core/CCD run-queue saturation and PSI on Linux/x86; Win32 processor queue + Job Object rollups on Windows.
- **Intervention Controls:** Inspect open files/listening ports per agent tree (`Enter`) and send graceful termination or full process-group kill (`Shift+K`) in one confirmed step.

### Lens 3: ML & Compute Lens (Multi-GPU, Neural Engine & Training Pipelines)
Available identically across Linux, macOS, and Windows for local training, fine-tuning, LLM serving (PyTorch, ROCm, CUDA, MLX, CoreML/MPS, DirectML), and heavy compilation:
- **Compute Accelerator Matrix:** Per-GPU/accelerator utilization, allocated vs. total VRAM/unified memory, memory bandwidth, PCIe link/throughput (where hardware exposes it), power draw vs. cap, edge/junction thermals, throttle flags, and ECC counts.
- **Pipeline Starvation Detector:** Compares accelerator busy % against host CPU and storage pressure/wait (`GPU util dip` + `CPU/IO PSI` on Linux, storage/pageout stall on macOS Unified Memory, PDH/DirectStorage wait on Windows) to spot dataloader or memory-bandwidth starvation immediately.
- **Memory & Topology:** Anonymous/wired working set vs. cache headroom and per-core/CCD or cluster heatmaps on `Enter` drill-down.

### Lens 4: Gaming Lens (Frame Pacing, Thermals & Click-Through Overlay)
Available identically across Windows, Linux, and macOS for diagnosing frame pacing, micro-stutters, and thermals during live play—whether running localhost or inspecting a peer host:
- **True Frame-Pacing Telemetry:** Displays live **Frametime (ms)**, **1% Low**, **0.1% Low**, **GPU Busy (ms)**, and target executable name everywhere—never naive average FPS alone.
- **Instant CPU-Bound vs. GPU-Bound Diagnosis:** Places **GPU Busy (ms)** directly alongside total **Frametime (ms)**. When `Frametime >> GPU Busy`, the game is CPU/main-thread bound; when `GPU Busy ≈ Frametime`, the GPU is the limiter. When no active frame provider is attached yet, shows a calm `"Waiting for active frame stream"` row so Gaming Lens layout stays consistent across all OSes.
- **Thermal, Clock & Budget Headroom:** GPU core and hotspot/junction temp, CPU package temp, VRAM/unified budget, shader/memory clocks, board power (W), fan RPM, and active throttle reasons (`PWR`, `THM`, `VREL`, `IDLE`).
- **Cross-Platform Translucent Click-Through HUD Overlay (GUI):** A single hotkey (`Ctrl/Cmd+Shift+O`) detaches the same minimal borderless corner strip (`Frametime | 1% Low | GPU Busy | CPU/GPU °C`) across **all three operating systems** without stealing focus or intercepting game input.

### Cross-Platform Lens × OS Backend Matrix

| Feature / View | Linux | macOS | Windows |
| :--- | :--- | :--- | :--- |
| **Agents Tree + Memory Pressure** | `/proc` trees + `cgroup v2` + `session_tag` + Memory PSI | `libproc` (`ri_phys_footprint`) + `IOReport` P/E/ANE + compressed/pageouts (sudoless) | Win32 / Job Object trees + `WorkingSetPrivate` + commit/pagefile pressure |
| **ML & Compute Matrix** | AMD DRM `fdinfo` + `sysfs`/`hwmon` + dynamic `nvml-wrapper` + PSI dataloader detector | `IOReport` Metal GPU & ANE + `IOAccelerator` `AppUsage` per-PID GPU time (MLX / MPS / CoreML) | Dynamic `nvml-wrapper` + DXGI / `D3DKMT` per-PID VRAM/engines + PDH dataloader detector |
| **Gaming Frame Pacing (`FrameMetrics`)** | Opt-in Vulkan/OpenGL present-timing layer (`VK_EXT_present_timing` / Wayland `wp_presentation` / MangoHud-compatible shm/pipe), graceful fallback to waiting row | Zero-TCC `IOAccelerator` `AppUsage` (`accumulatedGPUTime` / `lastSubmittedTime`) + `IOReport` + opt-in Metal drawable/HUD pacing (no Screen Recording prompt) | Dynamic `PresentMonAPI2` FFI (`libloading`) with DXGI / `D3DKMT` + `nvml-wrapper` fallback |
| **Click-Through HUD Overlay (`GPUI`)** | Wayland `zwlr_layer_shell_v1` (empty input region) / X11 `_NET_WM_STATE_ABOVE` + XShape click-through | `NSPanel` (`.nonactivatingPanel`, `.fullScreenAuxiliary`, `.canJoinAllSpaces`, `ignoresMouseEvents = true`) | Borderless layered topmost window (`WS_EX_LAYERED \| WS_EX_TRANSPARENT \| WS_EX_TOPMOST \| WS_EX_NOACTIVATE`) |
| **Menu Bar / System Tray (`GPUI`)** | `StatusNotifierItem` over D-Bus (`ksni` / AppIndicator), graceful no-op fallback when no tray host exists | `NSStatusItem` menu bar icon + optional compact metric pill (pressure/power) + `NSPopover` Quick-Glance | `Shell_NotifyIcon` notification area icon + context menu + Quick-Glance flyout |
