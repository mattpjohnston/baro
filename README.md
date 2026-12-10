# Baro

**Baro** is a calm, cross-platform system and workload monitor built in Rust with both a terminal interface (**Ratatui**) and a native 120 fps GPU-accelerated desktop app (**GPUI**).

Traditional monitors either drown you in neon dashboard clutter (`btop`) or freeze you in a 1990s process spreadsheet blind to GPUs, pressure stalls, and multi-process workloads (`htop`). Baro pairs **Brendan Gregg's USE method** and OS-native pressure signals with **Tufte/Few visual discipline** and **Superlogical/Rex interaction craft**: calm typography, hairline hierarchy, zero nested boxes, and semantic color that speaks only when your machine is actually constrained.

Like Rex, Baro treats local and remote machines as equal peers over a background delta mesh with pre-warmed 5-minute history, so switching to your Linux ML rig or Windows PC feels indistinguishable from monitoring localhost.

## Documents

- **[DESIGN.md](DESIGN.md)** — Product thesis, why `htop` and `btop` fail, research-backed information architecture, Superlogical/Rex UX principles and cross-host mesh guarantees, color/typography tokens, wireframes for GUI and TUI, and adaptive workload lenses.
- **[PLAN.md](PLAN.md)** — Rust workspace architecture, cross-platform telemetry backends (`Linux`, `macOS`, `Windows`), `barod` daemon, CLI surface and SSH/Tailscale mesh transport, performance budgets, phased milestones, and technical risk mitigations.
- **[REX_SPIKE.md](REX_SPIKE.md)** — Deep architectural and UX dissection of Superlogical's Rex and what `baro` adopts, adapts, or intentionally skips.
- **[mockup.html](mockup.html)** — Self-contained interactive prototype for Desktop GUI (GPUI), Terminal UI (Ratatui), and Windows Gaming HUD.

## Target Machines & Personas

Baro keeps one calm structural frame while adapting its telemetry lens to what you are actually doing on each platform:

| Platform | Reference Hardware / Context | Primary Workload | What Baro Surfaces First |
| :--- | :--- | :--- | :--- |
| **Linux** *(local dev box)* | AMD Ryzen 7 5800X3D (8C/16T), AMD Radeon RX 6800 / 6800 XT / 6900 XT (Navi 21), live `/proc/pressure` PSI, Rust `1.100.1` | Heavy CPU/GPU ML & compute | Linux PSI (`some` / `full` CPU, Memory, I/O), multi-GPU utilization/VRAM/PCIe/power/thermals via DRM `fdinfo` + `sysfs` + `nvml`, dataloader starvation detection, anonymous RSS vs. page cache |
| **macOS** | Apple Silicon MacBook | 10–15 concurrent AI coding agents | Sudoless `IOReport` P/E cluster + GPU + ANE wattage, Unified Memory Pressure & compressed/pageout rate, process-tree rollups grouped by session/cwd/pane tag with one-key kill-tree |
| **Windows** | Desktop gaming rig | High-refresh gaming performance | Intel `PresentMonAPI2` frametime (ms), 1% & 0.1% lows, `GPU Busy` vs. Frametime CPU/GPU bottleneck split, hotspot thermals, throttle flags, plus a translucent click-through HUD overlay |

## Development

Enable the repository git hooks once on a fresh clone, then run the full verification gate:

```bash
git config core.hooksPath .githooks
./scripts/check
```
