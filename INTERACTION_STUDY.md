# Interaction study

## Design decisions

Keep recording independent of the window. Attach to a local or remote history using the same controls. Show which host supplied each sample, distinguish a gap from zero, and keep the last useful view available during a reconnect. Local responsiveness must never suggest a remote action has succeeded.

Let the workspace, command palette and shortcuts invoke the same actions. Keep navigation collapsible and surface exceptional activity without continually sorting the list under the pointer. Prefer explicit process and session signals over guesses from rendered text. Use an inspector for details that belong to the selection and a separate window for persistent preferences.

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
| **Protocol signals over heuristics (`OSC 7501`)** | **Adapt** | Authoritative OS/kernel counters replace brittle heuristics: Linux `/proc/pressure/*` PSI + DRM `fdinfo`, sudoless macOS `IOReport` + `vm_statistics64`, Windows `PresentMonAPI2`. Explicit workload labels (`BARO_WORKLOAD`) and optional session tags (`TMUX_PANE`, `ZELLIJ_SESSION_NAME`, `REX_BLOCK`) enrich shared workload grouping. The [session contract](ARCHITECTURE.md#session-associations) lets terminals, editors and agent runners attach context. A shortcut back to a source pane is one possible experiment outside the release requirements. |
| **Embedded terminal emulator (`libghostty`)** | **Skip** | Baro is a companion instrument, not a rival multiplexer. Run `baro` standalone in GPUI or inside any terminal/multiplexer split pane. |
| **Embedded Lua 5.1 VM** | **Skip (M0–M2)** | Start with clean declarative `config.toml` + typed `baro actions` + NDJSON `baro events --json` + `baro api` (so external shell or multiplexer scripts compose cleanly via CLI without embedding a VM or coupling to a specific multiplexer). |

## Desktop design study · December 2026

The [approved prototype](desktop-study.html) draws on seven macOS workspace and settings references and the Alpha 1 Baro desktop. See the [desktop specification](docs/DESIGN.md#a-desktop-gui-gpui-native-window) for the agreed direction. Settings search, glass, exact timings and custom shaders remain ideas to evaluate. The screenshots show controls and previews, so the timings below are Baro experiments.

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
