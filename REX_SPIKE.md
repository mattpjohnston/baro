# Rex Architectural & UX Spike

> Synthesis of Superlogical's **Rex** (`rex` CLI inspection, `~/.config/rex/init.lua` workflow patterns, and Superlogical architectural docs) translated into concrete design and engineering rules for **Baro**.

---

## Part 1 — Rex's Architecture Dissected

Rex feels instantaneous across local Macs, headless Linux boxes, and iOS because the server/client boundary, host discovery, transport, and introspection are engineered as one cohesive system rather than bolted-on SSH wrappers.

### 1. Persistent Server Owns State; Thin Clients Attach & Detach Instantly
- **The pattern:** A background server (`rex server`) owns pseudo-terminals, scrollback buffers, and process lifetimes independently of any window. Closing the macOS app, dropping Wi-Fi, or closing the laptop lid never kills work; reopening simply reattaches to live state.
- **Why it wins:** Most monitors (`htop`, `btop`, Activity Monitor) start recording from zero the second you open them. When your machine stutters and you launch `top` two seconds later, the spike is already gone.

### 2. Single-Layer Zero-Double-Parsing Streaming
- **The pattern:** Traditional remote terminals run `tmux` inside SSH inside a local GPU terminal—forcing double screen serialization, laggy scrollback, and broken key modifiers. Rex owns the PTY on the server and tees raw streams straight to native clients powered by `libghostty`.
- **Why it wins:** Raw structured frames travel once over the wire; the native client renders directly on the GPU without intermediate text re-encoding.

### 3. Home-Synced Host Registry & Multi-Endpoint Ordered Failover
From `rex hosts --help` and `rex hosts add --help`:
- **One shared peer list ("home"):** Hosts are stored on your designated "home" server so every client device sees the exact same labeled peers (`mbp-m4`, `linux-ml`, `win-gaming`).
- **Ordered endpoint list per host (`LABEL ENDPOINT...`):** One host entry can carry multiple ranked endpoints—for example `unix:///tmp/rex.sock` (via an `ssh -L` tunnel), then a Tailscale endpoint, then `ssh://HOST`. If a local `unix://` socket doesn't exist on the current device, Rex skips it silently and tries the next endpoint.
- **Offline queue + local override:** If your home server is unreachable, local host edits (`add`/`edit`/`remove`) take effect immediately on the current machine and sync upward the next time `rex hosts` reaches home. On label collision, the machine's own local host definition wins.
- **Icon tagging (`--icon NAME`):** Peers carry semantic icons in the rail for instant visual parsing.

### 4. Zero-Friction Lifecycle & Built-In Tailscale Transport
From `rex --help`, `rex server --help`, and `rex server tailscale --help`:
- **`--autostart` (default `true`):** Running `rex` transparently starts a missing local server without forcing a manual daemon setup step.
- **One-command remote bootstrap (`rex server install ssh://HOST`):** Pushes/enables the daemon on another host over SSH, plus `install` / `uninstall` for boot-time persistence.
- **First-class Tailscale node (`rex server tailscale`):** Supports `on`, `off`, `login`, `rename`, `--auth-key-file` (for headless servers), and `pair` (QR code for zero-config device enrollment)—eliminating manual firewall rules and port forwarding.

### 5. Self-Documenting Control API, Event Stream & Unified Action Catalog
From `rex api`, `rex events`, and `rex actions`:
- **Self-documenting RPC (`rex api list | describe | call`):** The server exposes schemas, arguments, and examples dynamically matching the connected server version; CLI flags and automation derive from that schema.
- **Line-buffered NDJSON event stream (`rex events --json`):** Flushes state transitions immediately per line so shell pipelines, external monitors, and AI agents react in real time (`jq -c 'select(...)'`) without polling.
- **Unified action bus (`rex actions`, `rex -C CLIENT do ACTION`):** Keybindings, Command Palette items, Lua scripts, and external CLI calls all invoke the exact same named actions against either the server or a specific client (`-C`).

### 6. Explicit Safety Boundary (`device-policy`)
From `rex server device-policy`:
- Remote surface exposure (`allow_tailscale`, `allow_anonymous`, full remote access) is governed by an explicit OS-level policy file/registry/profile so convenience never silently turns into an unsafe remote execution surface.

---

## Part 2 — Rex's UX & Design Craft Dissected

### 1. Sidebar as a Live Map of Work + Activity Mode
- Instead of cycling blindly through tabs, Rex puts a live map in a collapsible vertical rail.
- **Activity Mode** pivots that map from static location to **attention state** (`Working`, `Waiting on you`, `Done`), backed by native OS notifications and dock badges only when something needs human eyes.

### 2. Protocol Signals Over Fragile Heuristics (`OSC 7501` / `OSC 7577`)
- Rather than scraping terminal screens with regexes to guess whether an agent is stuck, Rex defines `OSC 7501` so programs explicitly report `idle`, `working`, `blocked`, `done`, or `failed` (plus reason), and `OSC 7577` to reconstruct process resume state cleanly.

### 3. Unified Chrome + Content Theming & Visual Calm
- One theme system colors window chrome, sidebar, Command Palette, and viewport together (shipping 41 curated palettes + **Ghostty `key = value` theme file import**).
- Exposes **`comfortable` vs. `compact` density**, opt-in glass/blur translucency, and **inactive appearance dimming** so background windows quiet down visually until needed.

### 4. Command Palette, Inline Pickers & One-Shot Modal Leader Chords
- `Cmd+Shift+P` / palette puts every server and client action behind fuzzy search; scripts can even trigger inline pickers (`ui.pick`, `ui.input`) inside the palette.
- In `~/.config/rex/init.lua`, complex workflows stay calm without modifier gymnastics through **one-shot modal leader chords** (`ctrl+shift+g` enters `agents` mode once, followed by single-key `d`/`a`/`p`/`n`; `ctrl+shift+y` enters `layouts` mode once, followed by `d`/`r`/`s`).

### 5. Spatial Floating Layers (`new_layer`)
- Rex's `session.new_layer` spawns a centered, translucent floating layer (`bounds = { 0.12, 0.12, 0.76, 0.72 }`) over the workspace—ideal for quick scratchpads or usage HUDs (`rex-quota`) that appear instantaneously and vanish with `Esc` without disturbing your split layout.

---

## Part 3 — Translation Matrix for `baro`

These are historical proposals from the original design study. The command examples include ideas such as home sync, Tailscale pairing, event APIs and remote controls. See [the implementation plan](PLAN.md) for current capabilities and [the lens guide](LENSES.md) for the current view model.

| Capability | Decision | Concrete Design in `baro` |
| :--- | :--- | :--- |
| **Always-on persistent daemon (`--autostart`)** | **Adopt** | `barod` starts transparently on first run (or boots via `baro server install`) and maintains a continuous **15–60 min ring buffer** even when zero UI windows are open. Opening `baro` after a stutter already has the spike on screen. |
| **Home-synced host registry + multi-endpoint failover** | **Adopt** | `baro hosts add LABEL ENDPOINT... --icon NAME` stores peers on a home server, queues offline edits, lets local definitions override home, and resolves endpoints in order (`unix://` skipped when missing → `ts://` → `ssh://`). |
| **Zero-friction bootstrap & Tailscale node** | **Adopt** | `baro server install ssh://HOST` and built-in `baro server tailscale [on\|pair\|login]` with QR pairing / `--auth-key-file` (alongside zero-config `ssh://HOST` stdio transport). |
| **Self-documenting RPC + NDJSON events + unified actions** | **Adopt** | `baro api [list\|describe\|call]`, streaming `baro events --json` (flushed per line for anomalies like `pressure_entered` or `dataloader_starved`), and `baro actions` / `baro -C CLIENT do ACTION`. |
| **Explicit remote safety boundary** | **Adopt** | `baro server policy`: remote peer streams are **read-only telemetry by default**; `allow_remote_signals` (`SIGTERM`/`SIGKILL` tree actions) and `allow_tailscale` are opt-in policy flags. |
| **Unified theming + Ghostty import + density + dimming** | **Adopt** | Import Ghostty `key = value` palettes (`background`, `foreground`, `palette = N=#rrggbb`) alongside `baro-dark` and `baro-daylight`; toggle `comfortable` / `compact` density, subtle glass translucency, and inactive-window dimming (auto-waking on amber/coral pressure). |
| **One-shot modal leader chords & Quick-Glance layer** | **Adopt** | Unified `baro` action registry driving Command Palette (`Cmd/Ctrl+K`), leader chords (e.g., `g` → jump to spike / host / lens), and a global-hotkey GPUI **Quick-Glance floating layer** without bundling multiplexer plugins inside `baro`. |
| **Activity Mode (`Working` / `Waiting` / `Done`)** | **Adapt** | Becomes Baro's **Attention Mode** (`Pressured` / `Active` / `Idle`) with hysteresis and hover-freeze so rows stay calm and clickable. |
| **Protocol signals over heuristics (`OSC 7501`)** | **Adapt** | Authoritative OS/kernel counters replace brittle heuristics: Linux `/proc/pressure/*` PSI + DRM `fdinfo`, sudoless macOS `IOReport` + `vm_statistics64`, Windows `PresentMonAPI2`. Explicit workload labels (`BARO_WORKLOAD`) and optional session tags (`TMUX_PANE`, `ZELLIJ_SESSION_NAME`, `REX_BLOCK`) enrich shared workload grouping. The [session contract](ARCHITECTURE.md#session-associations) lets terminals, editors and agent runners attach context. A shortcut back to a Rex pane is one possible experiment outside the release requirements. |
| **Embedded terminal emulator (`libghostty`)** | **Skip** | Baro is a companion instrument, not a rival multiplexer. Run `baro` standalone in GPUI or inside any terminal/multiplexer split pane. |
| **Embedded Lua 5.1 VM** | **Skip (M0–M2)** | Start with clean declarative `config.toml` + typed `baro actions` + NDJSON `baro events --json` + `baro api` (so external shell or multiplexer scripts compose cleanly via CLI without embedding a VM or coupling to a specific multiplexer). |

## Desktop design study · December 2026

The [approved prototype](desktop-study.html) draws on seven macOS screenshots of Rex and the Alpha 1 Baro desktop. See the [desktop specification](DESIGN.md#a-desktop-gui-gpui-native-window) for the agreed direction. Settings search, glass, exact timings and custom shaders remain ideas to evaluate. The screenshots show controls and previews, so the timings below are Baro experiments.

### Let the work fill the window

Keep the host, recording state and selected time visible together. Give the pressure ribbon the width now spent on permanent controls. Put density, theme and HUD choices in View and the command palette. Keep the reason for a stall readable alongside the affected interval, even without colour.

Use the platform’s title bar, menus, shortcuts, system type and focus conventions. Use tabular digits for the measurements. A quiet selection and a small host icon should be enough to recognise the active machine. Give Baro its own dial mark and save the most expressive colour for the app icon and settings categories.

### Show what a choice changes

Open a separate, searchable Settings window. Keep the monitor visible. Group related rows under short headings with aligned controls, hairline dividers and a note only when a choice has a consequence.

| Choice | Preview or feedback |
| --- | --- |
| Recording | Name the target machine. Show how much history the draft interval and capacity retain. Distinguish saved settings from the running daemon. |
| Lenses | Preview the selected host at the same timestamp. Offer editing, hiding, deleting and restoring where applicable under the [lens rules](LENSES.md). Explain a fallback to Default. |
| Appearance | Show the same small ribbon and workload row in each theme. Keep glass optional and confined to window controls. |
| Motion | Let people drag or step through a sample trace while comparing effects. Keep the setting local to this desktop. |

Make the same recording and lens decisions available through keyboard editors in the TUI and noninteractive CLI operations with structured results. Preserve terminal colours and a stable cursor in narrow panes.

### Give time travel a recognisable feel

Start with an exact vertical cursor across all tracks. Try a short **Wake** that fades behind it to show direction. Compare **Ripple**, a small expanding ring at the chosen point. Try 155 ms for Snappy and 340 ms for Natural. Offer Off and respect reduced motion. Keep data, row order and host identity free of transitions while scrubbing or switching hosts.

Prototype with ordinary drawing primitives first. Consider a shader only if it improves the cue at a measured cost the monitor can afford. Stop rendering the effect when it settles or the window is hidden. Verify the same timestamp, values and gaps with effects disabled, with keyboard input, and on a software renderer. Measure idle CPU and GPU work against the unmodified monitor before shipping.

### Cursor rendering experiment

A four-track Vulkan benchmark compared the GPUI quad shader with custom WGSL at a fixed cursor position. On an RX 6800 XT, the timing ranges overlapped for both Wake and Ripple. On llvmpipe, median drawing time fell from 53 to 18 μs for Wake and 22 to 9 μs for Ripple. These are offscreen draw times. They exclude window composition, input and animation scheduling. Keep the GPUI path until a whole-window test demonstrates a user-visible or energy benefit.
