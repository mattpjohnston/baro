# Baro

**Baro** is a calm, cross-platform system and workload monitor built in Rust with both a terminal interface (**Ratatui**) and a native 120 fps GPU-accelerated desktop app (**GPUI**).

Traditional monitors either drown you in neon dashboard clutter (`btop`) or freeze you in a 1990s process spreadsheet blind to GPUs, pressure stalls, and multi-process workloads (`htop`). Baro pairs **Brendan Gregg's USE method** and OS-native pressure signals with **Tufte/Few visual discipline** and **Superlogical/Rex interaction craft**: calm typography, hairline hierarchy, zero nested boxes, and semantic color that speaks only when your machine is actually constrained.

Like Rex, Baro treats local and remote machines as equal peers over a background delta mesh with pre-warmed 5-minute history, so switching to your Linux ML rig or Windows PC feels indistinguishable from monitoring localhost.

## Documents

- **[DESIGN.md](DESIGN.md)** — Product thesis, why `htop` and `btop` fail, research-backed information architecture, Superlogical/Rex UX principles and cross-host mesh guarantees, color/typography tokens, wireframes for GUI and TUI, and adaptive workload lenses.
- **[PLAN.md](PLAN.md)** — Rust workspace architecture, cross-platform telemetry backends (`Linux`, `macOS`, `Windows`), `barod` daemon, CLI surface and SSH/Tailscale mesh transport, performance budgets, phased milestones, and technical risk mitigations.
- **[REX_SPIKE.md](REX_SPIKE.md)** — Deep architectural and UX dissection of Superlogical's Rex and what `baro` adopts, adapts, or intentionally skips.
- **[mockup.html](mockup.html)** — Self-contained interactive prototype for Desktop GUI (GPUI), Terminal UI (Ratatui), and click-through Gaming HUD Overlay.

## Cross-Platform Lenses & Reference Hardware

Every Baro workload lens (`Auto`, `Agents`, `ML & Compute`, and `Gaming`, including the click-through Gaming HUD overlay) offers the exact same views and controls across **Linux, macOS, and Windows**. Each platform backend populates normalized telemetry feeds dynamically so any view works seamlessly on your local machine or across remote peers:

| Platform | Reference Hardware | Common Focus | Native Telemetry Sources Across All 4 Lenses |
| :--- | :--- | :--- | :--- |
| **Linux** *(local dev box)* | AMD Ryzen 7 5800X3D (8C/16T), AMD Radeon RX 6800 / 6800 XT / 6900 XT (Navi 21), live `/proc/pressure` PSI, Rust `1.100.1` | Heavy CPU/GPU ML, agents, and Linux gaming | Linux PSI (`some`/`full` CPU, Memory, I/O, IRQ), DRM `fdinfo` + `sysfs`/`hwmon` + dynamic `nvml-wrapper`, `/proc` tree & `session_tag` rollups, opt-in Vulkan/OpenGL present-timing stream (`VK_EXT_present_timing` / `wp_presentation`) + Wayland/X11 click-through HUD |
| **macOS** | Apple Silicon MacBook | 10–15 concurrent AI coding agents, Metal/MLX compute, and Metal gaming | Sudoless `IOReport` (`AppleCLPC`) + `SMC` + `IOKit` P/E clusters & ANE/GPU watts, Unified Memory pressure & pageout velocity, `libproc` (`ri_phys_footprint`) agent trees, `IOAccelerator` `AppUsage` + Metal pacing + `NSPanel` click-through HUD |
| **Windows** | Desktop gaming & GPU workstation | High-refresh gaming, local compute, and multi-process workflows | Intel `PresentMonAPI2` FFI (`Frametime`, `1%` low, `GPU Busy`), DXGI/`D3DKMT` + dynamic `nvml-wrapper`, Win32/Job Object/PDH process trees & commit pressure, topmost layered click-through HUD |

## Development

Enable the repository git hooks once on a fresh clone, then run the full verification gate:

```bash
git config core.hooksPath .githooks
./scripts/check
```
