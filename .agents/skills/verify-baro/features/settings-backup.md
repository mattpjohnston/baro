# Portable settings backup & restore

Baro exports a versioned `baro.settings_backup.v1` file holding only allowlisted settings (client preferences, lenses, per-host lens choices and selected saved hosts with `tcp://`/`ssh://` routes), validates and previews it against local settings with explicit conflict handling, and restores it into `preferences.json`, `lenses.json` and `hosts.json` as one rollback-protected transaction. Daemon settings, pairing keys and `pair://` trust, access grants, device policy, tokens, `unix://` sockets and telemetry never enter a backup, and importing writes local files only without running remote operations or importing device trust.

## Sub-features

- `backup-export-0600` exports every section to a `0600` file whose JSON report lists included host details and never contains `pair://` or `unix://` routes.
- `backup-validate` validates the exported file and prints its sections and host details.
- `backup-preview-conflict` reports a customized local preference as a conflict and exits `3` under the default `fail` policy without writing.
- `backup-restore-policy` refuses `restore` without `--yes` (exit `2`), keeps files untouched under `fail` (exit `3`), and applies the backup with `--on-conflict overwrite`.
- `backup-restore-hosts` restores a removed saved host from the backup.
- `backup-invalid` rejects a non-backup JSON document as `incompatible_schema` (exit `2`).
- `backup-tui-narrow` exports, loads, previews and confirms a restore by keyboard in a `58x24` borderless TUI.
- `backup-gui` opens **Back up or restore settings** in the desktop app over headless Wayland, exposes its controls on AT-SPI and captures a screenshot.

## How to get to it (user POV)

- Run `baro backup export --file <path>`, `baro backup validate --file <path>`, `baro backup preview --file <path>` and `baro backup restore --file <path> --yes` (all accept `--include`, `--hosts`, `--on-conflict fail|skip|overwrite` and `--json`).
- Press `b` in the `baro` TUI.
- Choose **Back up or restore settings** from the desktop Command palette (`Ctrl+K`) or the **Manage** window.

## Driving it with verify-baro

Preconditions:

- `VERIFY=.agents/skills/verify-baro/scripts/verify-baro` and `RUN_DIR` point to a launched verification run.
- `"$VERIFY" doctor --run-dir "$RUN_DIR"` reports `"ok": true`.
- The [hosts and local daemon](./hosts-and-local-daemon.md), [workload lenses](./workload-lenses.md) and [redacted incident reports](./redacted-incident-reports.md) recipes have run, so `lab`, the `Postgres` lens and `$RUN_DIR/scratch/incident-report.json` exist.

- **Export every section privately.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "ok=true" --assert "schema=baro.settings_backup.v1" --assert "report.hosts.0.label=lab" --assert-not-text "pair://" --assert-not-text "unix://" --assert-file-mode "$RUN_DIR/scratch/settings-backup.json=600" --evidence backup/export.json -- backup export --file "$RUN_DIR/scratch/settings-backup.json" --json`. The `0600` backup lists `lab` with its `tcp://` route and no trust or socket routes.
- **Validate the file.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --assert-text "Valid baro.settings_backup.v1 backup" --assert-text "lab" --evidence backup/validate.json -- backup validate --file "$RUN_DIR/scratch/settings-backup.json"`.
- **Customize a preference and preview the conflict.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --evidence backup/prefs-off.json -- prefs set --motion off --json`, then `"$VERIFY" cli --run-dir "$RUN_DIR" --expect-exit 3 --assert "ok=false" --assert "diff.counts.conflicts=1" --assert "blocked_reason~=conflict" --evidence backup/preview-conflict.json -- backup preview --file "$RUN_DIR/scratch/settings-backup.json" --json`. Preview exits `3` and writes nothing.
- **Refuse unconfirmed and blocked restores, then overwrite.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --expect-exit 2 --assert-stderr "--yes" --evidence backup/restore-unconfirmed.json -- backup restore --file "$RUN_DIR/scratch/settings-backup.json"`, `"$VERIFY" cli --run-dir "$RUN_DIR" --expect-exit 3 --assert "written.#=0" --evidence backup/restore-blocked.json -- backup restore --file "$RUN_DIR/scratch/settings-backup.json" --yes --json`, `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "preferences.motion=off" --evidence backup/prefs-still-off.json -- prefs show --json`, then `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "ok=true" --assert "written.0=preferences" --evidence backup/restore-overwrite.json -- backup restore --file "$RUN_DIR/scratch/settings-backup.json" --yes --on-conflict overwrite --json` and `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "preferences.motion=snappy" --evidence backup/prefs-restored.json -- prefs show --json`.
- **Restore a removed host.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --evidence backup/host-removed.json -- hosts remove lab --json`, `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "written.0=hosts" --evidence backup/restore-hosts.json -- backup restore --file "$RUN_DIR/scratch/settings-backup.json" --include hosts --hosts lab --yes --json` and `"$VERIFY" cli --run-dir "$RUN_DIR" --assert-text "lab" --evidence backup/hosts-after.json -- hosts list --json`.
- **Reject a non-backup document.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --expect-exit 2 --assert "error.code=incompatible_schema" --evidence backup/invalid.json -- backup validate --file "$RUN_DIR/scratch/incident-report.json" --json`.
- **Export, preview and confirm in a narrow TUI.** Run `"$VERIFY" tui --run-dir "$RUN_DIR" --cols 58 --rows 24 --step "wait:[q]" --step "key:b" --step "wait:Back up settings" --step "assert:Never included" --step "capture:backup/tui-export-form.txt" --step "key:Enter" --step "wait:Exported" --step "key:Enter" --step "wait:replace it" --step "key:Enter" --step "wait:Exported" --step "key:Space" --step "wait:Restore settings" --step "key:Enter" --step "wait:Loaded" --step "capture:backup/tui-restore-form.txt" --step "key:Enter" --step "wait:Restore preview" --step "assert:on conflict: fail" --step "capture:backup/tui-preview.txt" --step "key:y" --step "wait:Nothing to restore" --step "key:Escape" --step "wait:Restore settings" --step "key:Escape" --step "wait:[q]" --step "key:q" --assert-no-box-corners --evidence backup/tui-narrow.json -- --demo`. The `58x24` flow writes `$HOME/baro-settings-backup.json` inside scratch, previews it against the unchanged local settings and reports that nothing needs restoring.

## Gotchas

- One verification run has one config directory, so "another machine" is simulated by changing local settings (`prefs set`, `hosts remove`) before previewing and restoring. Cross-machine round trips are covered by `crates/baro-tui/tests/backup_cli.rs`.
- Interrupted writes are covered by injected failures in `crates/barod/src/backup.rs` tests rather than here.
- `pair://` hosts are intentionally left out of exports; pair again on the new machine.
