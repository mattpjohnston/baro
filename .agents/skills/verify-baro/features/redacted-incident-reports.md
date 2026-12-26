# Scoped task markers & redacted incident reports

Baro records optional scoped task boundary markers in `0o600` local NDJSON files, exports strictly redacted offline incident reports (`baro.incident_report.v1`) with `automatic_upload: false`, validates and inspects saved reports without original host access, and reopens them offline in the interactive TUI.

## Sub-features

- `report-markers-0600` validates and appends both an unapproved sensitive marker and an explicitly export-approved marker to a `0o600` NDJSON file.
- `report-export-redaction` exports a `baro.incident_report.v1` JSON report locally (`0o600`), retains approved marker text (`dataloader stalled`), and strips unapproved secrets, private file paths, and raw ticket IDs (`hunter2`, `private-project`, `ticket-SECRET-999`).
- `report-inspect-parity` confirms `baro report inspect --json` reproduces the exported JSON bytes identically and prints a redacted text summary.
- `report-range-guard` rejects inverted `--from-ms` / `--to-ms` report export windows fail-closed.
- `report-tui-offline` opens the saved report via `baro --open-report <path>` with no daemon connection and displays redacted summary data without leaking omitted fields.

## How to get to it (user POV)

- Run `baro report marker ... --append <path>` to append scoped task markers locally.
- Run `baro report export --demo --markers <path> --output <report.json> --json` and `baro report inspect <report.json> [--json]`.
- Run `baro --open-report <report.json>` to inspect the saved redacted incident report offline in the TUI.

## Driving it with verify-baro

Preconditions:

- `VERIFY=.agents/skills/verify-baro/scripts/verify-baro` and `RUN_DIR` point to a launched verification run.
- `"$VERIFY" doctor --run-dir "$RUN_DIR"` reports `"ok": true`.

- **Append unapproved and export-approved task markers with 0600 permissions.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "kind=start" --assert-file-mode "$RUN_DIR/scratch/markers.ndjson=600" --evidence reports/marker-unapproved.json -- report marker --producer agent-verify --scope /home/user/private-project --task-id ticket-SECRET-999 --kind start --timestamp-ms 1765320070000 --summary "secret token=hunter2" --append "$RUN_DIR/scratch/markers.ndjson"` and `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "kind=fail" --assert-file-mode "$RUN_DIR/scratch/markers.ndjson=600" --evidence reports/marker-approved.json -- report marker --producer agent-verify --scope eval-run --task-id ticket-SECRET-999 --kind fail --timestamp-ms 1765320080000 --summary "dataloader stalled" --approve-export --append "$RUN_DIR/scratch/markers.ndjson"`. Both markers append cleanly to a `0600` NDJSON file inside scratch.
- **Export a strictly redacted incident report and verify sensitive fields are omitted.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --assert "schema=baro.incident_report.v1" --assert "schema_version=1" --assert "host_alias=ml-verify" --assert "redaction.automatic_upload=false" --assert-text "dataloader stalled" --assert-not-text "hunter2" --assert-not-text "private-project" --assert-not-text "ticket-SECRET-999" --assert-file-mode "$RUN_DIR/scratch/incident-report.json=600" --save-stdout "$RUN_DIR/scratch/exported-report.json" --evidence reports/export.json -- report export --demo --demo-scenario ml --frames 90 --alias ml-verify --markers "$RUN_DIR/scratch/markers.ndjson" --output "$RUN_DIR/scratch/incident-report.json" --json`. The exported `0600` report keeps the approved summary and omits every unapproved secret, path, and private ticket ID.
- **Confirm byte-exact offline inspect parity and human summary redaction.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --assert-bytes-match "$RUN_DIR/scratch/exported-report.json" --evidence reports/inspect-json.json -- report inspect "$RUN_DIR/scratch/incident-report.json" --json` and `"$VERIFY" cli --run-dir "$RUN_DIR" --assert-text "Baro redacted incident report (v1, baro.incident_report.v1)" --assert-text "ml-verify" --assert-not-text "hunter2" --assert-not-text "ticket-SECRET-999" --evidence reports/inspect-text.json -- report inspect "$RUN_DIR/scratch/incident-report.json"`. JSON inspection matches exported bytes SHA-256 for SHA-256, and text inspection stays redacted.
- **Verify inverted export range fails closed.** Run `"$VERIFY" cli --run-dir "$RUN_DIR" --expect-exit 1 --evidence reports/export-bad-range.json -- report export --demo --from-ms 2000 --to-ms 1000`. Inverted time ranges exit `1`.
- **Reopen the saved redacted report offline in the interactive TUI.** Run `"$VERIFY" tui --run-dir "$RUN_DIR" --cols 110 --rows 32 --step "wait:Redacted incident report" --step "assert:ml-verify" --step "assert-not:hunter2" --step "assert-not:ticket-SECRET-999" --step "capture:reports/tui-offline-report.txt" --step "key:q" --assert-no-box-corners --evidence reports/tui-offline-report.json -- --open-report "$RUN_DIR/scratch/incident-report.json"`. The offline TUI renders the redacted report header and alias cleanly without leaking secrets and exits `0` on `q`.

## Gotchas

- `baro report marker` and `baro report export --output` enforce exact `0o600` permissions on Unix and refuse unsafe destination paths (such as symlinks or overwriting `--markers` with `--output`).
- Report exports are strictly local (`automatic_upload: false`); clipboard copy inside desktop/TUI sessions is **not covered** in headless verification.
