# Workload lenses & Auto selection

Baro lets users tailor which metrics, filters, sort order, and warning thresholds are shown via saved workload lenses (`lenses.json`), set per-host preferred lenses, inspect how Auto selects a lens, and manage the same lens catalog across CLI, TUI, and desktop GUI.

## Sub-features

- `lenses-create-edit-prefer` creates a custom lens (`Database` from `Server`), edits metrics and warning thresholds, reorders it to position `1`, sets it as preferred for `lab`, and confirms persistence via `baro lenses list --json`.
- `lenses-rename-hide-restore` renames `Database` to `Postgres` (updating host preference), hides/shows it, and deletes/restores the `Server` preset.
- `lenses-fail-closed` rejects deleting `Default` and out-of-range `--memory-warning 82` without modifying `lenses.json`.
- `lenses-explain-auto` queries `baro history --demo --explain-auto --json` to confirm Auto evaluates rules against the active `lenses.json`.
- `lenses-tui-picker` opens the interactive TUI lens switcher (`v`) and Lens Manager (`m`) and confirms the saved `Postgres` lens is visible and borderless.

## How to get to it (user POV)

- Run `baro lenses list|create|edit|move|prefer|rename|hide|show|delete|restore` and `baro history --demo --explain-auto --json` in a terminal.
- In the TUI, press `v` to open the lens switcher and `m` to open Manage lenses.
- On the desktop GUI, select saved lenses from the sidebar or Manage dialog (verified in the Linux desktop GUI recipe).

## Driving it with verify-baro

Preconditions:

- `VERIFY=.agents/skills/verify-baro/scripts/verify-baro` and `RUN_DIR` point to a launched verification run.
- `"$VERIFY" doctor --run-dir "$RUN_DIR"` reports `"ok": true`.
- Host `lab` is registered from the [hosts and local daemon](./hosts-and-local-daemon.md) recipe (or any valid host label can be preferred).

- **Inspect factory presets, create `Database`, edit options, reorder, and set preferred host.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "hide_auto=false" --assert "profiles.#=4" --assert "profiles.0.name=Development" --evidence lenses/list-default.json -- lenses list --json`, then `"$VERIFY" cli --run-dir "$RUN_DIR" -- lenses create Database --from Server --filter postgres --sort memory`, then `"$VERIFY" cli --run-dir "$RUN_DIR" -- lenses edit Database --metrics cpu,memory,storage,network --memory-warning 55`, then `"$VERIFY" cli --run-dir "$RUN_DIR" -- lenses move Database 1`, then `"$VERIFY" cli --run-dir "$RUN_DIR" -- lenses prefer lab Database`, and `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "profiles.#=5" --assert "profiles.0.name=Database" --assert "profiles.0.filter=postgres" --assert "profiles.0.memory_warning=55" --assert "peer_hosts.registry:lab=Database" --evidence lenses/list-after-create.json -- lenses list --json`. `Database` is persisted at position `1` with warning threshold `55` and preferred for `lab`.
- **Rename to `Postgres`, test hide/show, and delete/restore `Server`.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" -- lenses rename Database Postgres`, then `"$VERIFY" cli --run-dir "$RUN_DIR" -- lenses hide Postgres`, then `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "profiles.0.name=Postgres" --assert "profiles.0.hidden=true" --assert "peer_hosts.registry:lab=Postgres" --evidence lenses/list-hidden.json -- lenses list --json`, then `"$VERIFY" cli --run-dir "$RUN_DIR" -- lenses show Postgres`, then `"$VERIFY" cli --run-dir "$RUN_DIR" -- lenses delete Server`, then `"$VERIFY" cli --run-dir "$RUN_DIR" -- lenses restore Server`, and `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "profiles.#=5" --assert "profiles.0.name=Postgres" --assert "profiles.0.hidden=false" --assert "profiles.4.name=Server" --evidence lenses/list-restored.json -- lenses list --json`. Renaming updates host preferences, hiding preserves settings, and restoring appends `Server` cleanly.
- **Verify invalid lens mutations fail closed without corrupting `lenses.json`.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --expect-exit 1 --evidence lenses/delete-default-rejected.json -- lenses delete Default`, then `"$VERIFY" cli --run-dir "$RUN_DIR" --expect-exit 1 --evidence lenses/bad-threshold-rejected.json -- lenses edit Postgres --memory-warning 82`, and `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "profiles.0.name=Postgres" --assert "profiles.0.memory_warning=55" --evidence lenses/list-unchanged.json -- lenses list --json`. Invalid edits exit `1` and leave saved thresholds intact.
- **Explain Auto lens selection against demo history.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "source=demo" --assert "sample_count=120" --assert "samples.0.auto_reason~=Compute" --evidence lenses/explain-auto.json -- history --demo --explain-auto --json`. Auto reports `Compute` for the synthetic GPU training workload.
- **Confirm `Postgres` appears in the interactive TUI lens switcher and Manage lenses.** Run `"$VERIFY" tui --run-dir "$RUN_DIR" --cols 110 --rows 32 --step "wait:Pressure ribbon" --step "key:v" --step "wait:Postgres" --step "capture:lenses/tui-lens-picker.txt" --step "key:m" --step "wait:Manage lenses" --step "assert:Postgres" --step "capture:lenses/tui-lens-manager.txt" --step "key:Escape" --step "wait:[q] Quit" --step "key:q" --assert-no-box-corners --evidence lenses/tui-lenses.json -- --demo --demo-scenario ml`. The custom lens saved via CLI is immediately visible in both the TUI picker and Manage lenses, and exits `0`.

## Gotchas

- `Postgres` is intentionally left saved in `$RUN_DIR/scratch/config/baro/lenses.json` so the final [Linux desktop GUI](./linux-desktop-wayland-gui.md) recipe can confirm `baro-gui` displays the same custom lens in its AT-SPI sidebar tree.
- Memory warning thresholds are bounded to `1..=81`; values outside that range are rejected by `baro lenses edit`.
