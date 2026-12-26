# Linux desktop GUI over headless Wayland & AT-SPI

Baro's native GPUI desktop application (`baro-gui`) runs on Linux under Wayland with AccessKit/AT-SPI accessibility exposure, letting users inspect multi-host workloads, view shared lenses, edit or cancel local daemon settings, search commands in the Command palette, and inspect About Baro without touching an existing desktop session.

## Sub-features

- `gui-wayland-dashboard` renders `baro-gui --no-tray --demo-multi-host --host linux-ml` in an isolated headless Sway compositor and exposes every baseline control checked by `test/e2e/wayland_accessibility.py` (`heading linux-ml`, `list box Workloads`, `button Sidebar`, `radio button Default`, `radio button Auto`, `radio button linux-ml`, `button Investigate peak`, `button Compare`).
- `gui-shared-lens-visibility` confirms `baro-gui` loads the shared `Postgres` lens created by the CLI/TUI recipe (`radio button Postgres`) from `$RUN_DIR/scratch/config/baro/lenses.json`.
- `gui-daemon-settings-edit-cancel` opens Daemon settings (`Ctrl+,`), verifies focus on `Sampling interval · 1000 ms`, tabs to `History capacity · 900 frames`, edits via `BackSpace` to `History capacity · 90 frames` (`saved 900 · active 900`), and cancels cleanly with `Escape`.
- `gui-command-palette-about` opens the Command palette (`Ctrl+K`), filters to `about` (`About Baro` focused), opens `About Baro` showing the matching build version, dismisses with `Escape`, and closes cleanly with `Ctrl+W`.
- `gui-png-screenshots` captures non-empty rendered PNG frames via `grim` alongside AT-SPI control trees.

## How to get to it (user POV)

- Launch `baro-gui --demo-multi-host --host linux-ml` on a Linux Wayland desktop.
- Press `Ctrl+,` to inspect or edit local daemon settings, `Tab` between fields, and `Escape` to cancel.
- Press `Ctrl+K`, type `about`, press `Return` to view `About Baro`, press `Escape` to close the dialog, and press `Ctrl+W` to close the window.

## Driving it with verify-baro

Preconditions:

- `VERIFY=.agents/skills/verify-baro/scripts/verify-baro` and `RUN_DIR` point to a launched verification run.
- `"$VERIFY" doctor --run-dir "$RUN_DIR"` reports `"ok": true` and `diagnostics.wayland_gui_ready: true`.
- The [workload lenses](./workload-lenses.md) recipe has persisted `Postgres` in `$RUN_DIR/scratch/config/baro/lenses.json`, and the [hosts and local daemon](./hosts-and-local-daemon.md) recipe has reset local daemon settings to `1000 ms` / `900 frames`.

- **Drive `baro-gui` dashboard, shared lens visibility, Daemon settings, Command palette, About dialog, and clean close via headless Wayland & AT-SPI.** Run `"$VERIFY" gui --run-dir "$RUN_DIR" --step "a11y:dashboard" --step "a11y-assert:radio button Postgres" --step "screenshot:gui/dashboard.png" --step "key:ctrl+comma" --step "a11y:settings:--settings --focus 'Sampling interval · 1000 ms'" --step "key:Tab" --step "a11y:history-field:--settings --focus 'History capacity · 900 frames'" --step "key:BackSpace" --step "a11y:settings-edited:--settings --focus 'History capacity · 90 frames' --description 'saved 900 · active 900'" --step "screenshot:gui/settings-edited.png" --step "key:Escape" --step "a11y:dashboard-returned" --step "key:ctrl+k" --step "a11y:palette-open:--dialog 'Command palette'" --step "type:about" --step "a11y:palette-about:--dialog 'Command palette' --focus 'About Baro'" --step "key:Return" --step "a11y:about:--dialog 'About Baro' --focus 'About Baro' --version {version}" --step "screenshot:gui/about.png" --step "key:Escape" --step "a11y:about-dismissed" --step "key:ctrl+w" --evidence gui/wayland-accessibility.json -- --no-tray --demo-multi-host --host linux-ml --tick-ms 60000 --density comfortable --theme daylight`. Every `test/e2e/wayland_accessibility.py` check passes, `radio button Postgres` is exposed on AT-SPI, three PNG screenshots are captured, `baro-gui` exits `0` with empty stderr, and every isolated Wayland/D-Bus/AT-SPI helper process is stopped.

## Gotchas

- **Host prerequisites:** Requires Linux with `sway`, `swaymsg`, `wtype`, `grim`, `/usr/bin/dbus-daemon`, `busctl`, `/usr/libexec/at-spi-bus-launcher`, `/usr/libexec/at-spi2-registryd`, and `/usr/bin/python3` with `gi` / `Atspi` 2.0 bindings; `verify-baro doctor` reports any missing prerequisite in `diagnostics.missing_gui`.
- **Windows and macOS not covered:** Native Windows (Direct3D 11, Win32/PDH/PresentMon, Windows VM) and macOS (Metal, Mach/IOReport/SMC) desktop and collector workflows are **not covered** here.
- **Tray, Quick-Glance, and Gaming HUD overlays not covered:** This recipe launches with `--no-tray` for deterministic headless accessibility verification; Waybar/StatusNotifierWatcher tray cycling, layer-shell Quick-Glance, translucent Gaming HUD placement, and compositor-specific X11/minimize behavior are **not covered** here (see `scripts/profile-gui-wayland --accessibility` for full tray/Waybar profiling).
- **Direct AT-SPI bus launch:** Inside an isolated session D-Bus without systemd user-service activation, `verify-baro gui` starts `/usr/libexec/at-spi-bus-launcher --launch-immediately` directly under its own managed process group so `org.a11y.Bus` activates cleanly and every spawned process is stopped on exit or interrupt.
