# Baro security and threat model

Baro runs as an ordinary local user inspecting OS telemetry and managing optional peer connections through `barod` and the bundled `baro-net-pair` helper. It has no Baro-hosted cloud backend or telemetry upload.

## In-scope threats and boundaries

1. **Local vs. remote privilege separation (`crates/barod/src/server.rs`, `crates/barod/src/remote_config.rs`):**
   - Local Unix domain sockets carry telemetry, local diagnostics, and local shutdown; local daemon configuration is managed directly via `daemon.json` (the socket rejects remote-config requests). On Windows, unauthenticated loopback TCP (`127.0.0.1:47621`) remains strictly read-only, while a separate owner-only 32-byte token-authenticated local loopback endpoint (`<stem>-local.auth`) carries local diagnostics and graceful shutdown (still rejecting remote-config and pairing mutations).
   - Remote unauthenticated `tcp://` and `ssh://` endpoints are strictly read-only (`MonitoringReadOnly`) and reject configuration mutations or restarts.
   - Authenticated remote monitoring and optional remote daemon administration run through the process-isolated `baro-net-pair` helper (`iroh` strict `X25519MLKEM768` QUIC). Grants default to read-only (`BaroReadOnly`), blocking remote config mutations unless the user explicitly opts into `remote-config` (`baro pair open --scope remote-config`). No remote scope permits `Shutdown` or `LocalPairingAdmin`.
   - `barod` makes zero outbound connections when idle. On Unix, helper admin calls use a separate `<stem>-admin.sock`; on non-Unix builds, `barod` atomically writes a separate 32-byte hex `tcp-auth:` secret (`<stem>-admin.token`) for `BaroRemoteConfig` helper authentication, distinct from `<stem>-local.auth`.
2. **Private local state and incident redaction:**
   - `hosts.json`, `lenses.json`, and `daemon.json` live under `$XDG_CONFIG_HOME/baro` (falling back to `%APPDATA%\baro` on Windows and `~/.config/baro` elsewhere). `hosts.json` and `lenses.json` support `BARO_HOSTS_PATH` and `BARO_LENSES_PATH` overrides; `daemon.json` has no environment-path override. `hosts.json` contains private endpoint lists and must not be exposed in logs or reports.
   - Optional background service registration (`baro server install`) is strictly per-user with zero elevated privileges: Linux `systemd --user` (`barod.service`, `NoNewPrivileges=yes`, `UMask=0077`), macOS `launchd` LaunchAgent (`~/Library/LaunchAgents/com.github.mattpjohnston.barod.plist`), and Windows Task Scheduler logon task (`\Baro\barod`, `LeastPrivilege`, `InteractiveToken`). Service unit writes reject symlinks and roll back atomically on activation failure.
   - `barod` handles `SIGTERM`/`SIGINT` (Unix) and Windows console `Ctrl+C`, `Ctrl+Break`, and `Close` events (plus authenticated `baro server stop` / `uninstall`) to flush pending SQLite rollup buckets and checkpoint WAL cleanly. Because `barod` loads `user32.dll` on Windows, Windows does not deliver `CTRL_LOGOFF_EVENT` or `CTRL_SHUTDOWN_EVENT` to it.
   - `baro.incident_report.v1` exports redact command lines, absolute paths, NIC hardware identifiers, private session IDs, and credential labels by default, with local redaction preview before sharing.
   - Malformed `daemon.json` is preserved on error rather than overwritten silently.
   - `baro.settings_backup.v1` backups allowlist client preferences, lenses, per-host lens choices and selected saved hosts with `tcp://`/`ssh://` routes only. Daemon settings, pairing keys, `pair://` trust routes, access grants, device policy, tokens, `unix://` socket paths and telemetry are never exported, and a backup that carries `pair://` or `unix://` routes is rejected. Exports are written `0o600` via temp file and rename; restore writes `preferences.json`, `lenses.json` and `hosts.json` as one rollback-protected transaction and never opens a connection.
   - Opt-in local MCP read-only access (`baro mcp`) is disabled by default (zero grants). `mcp_grants.json` (overridable via `BARO_MCP_GRANTS_PATH`) stores only per-grant random 16-byte salts and SHA-256 digests (`0o600`, atomic temp/rename, symlink-rejected including `.lock`, capped at 256 KiB, fail-closed on corrupt/future schema, and excluded from `baro.settings_backup.v1`). `baro mcp serve` speaks bounded 64 KiB NDJSON over stdio only (no network listener, no daemon autostart, no remote dialing), reads tokens solely from `BARO_MCP_TOKEN` or owner-only (`0o600`) `--token-file` (never argv), re-authorizes on every request using constant-time digest comparison so revocations and TTL expiry apply mid-session immediately, and exposes only four redacted read-only tools (`baro.diagnose`, `baro.history_summary`, `baro.hardware_sizing`, `baro.cgroup_top`).
   - The optional ambient `baro-tray` helper acquires an exclusive owner-only (`0o600`, symlink-rejected including parent directory, never unlinked on exit) kernel advisory lock (`baro-tray.lock`, overridable via `BARO_TRAY_LOCK_PATH`), which `baro-gui` probes without creating to suppress duplicate tray icons. On-demand launches resolve `baro-gui` strictly beside `baro-tray` (or its canonical symlink target) with zero `$PATH` fallback; explicit `BARO_TRAY_GUI_BIN` overrides require an absolute path and reject symlinks and non-regular files. Spawned `baro-gui --no-tray --tray-control-stdin` children communicate over a private parent-child stdin/stdout pipe using bounded 4 KiB NDJSON frames, re-validating `PeerOrigin` values and skipping oversized or non-UTF-8 lines without tearing down the reader.
3. **Supply chain, memory safety, and release integrity:**
   - Workspace enforces `#![forbid]`/`deny` guardrails: `unsafe_code = "deny"`, `unwrap_used = "deny"`, `expect_used = "deny"`, `panic = "deny"`, `indexing_slicing = "deny"`, `dead_code = "deny"`, and dated `// REASON(YYYY-MM-DD):` suppression checks in `scripts/check-arch`.
   - Release artifacts and installers (`install.sh`, `install.ps1`) verify SHA-256 checksums against `SHA256SUMS.txt`; CI pins the AppImage runtime and `pair-transport` revision by SHA-256/commit.
   - CI runs `gitleaks`, `cargo deny` (against the live advisory database), and `cargo machete`.
4. **Unsigned builds and platform gaps:**
   - Until platform code signing lands, macOS releases require clearing Gatekeeper quarantine once and Windows SmartScreen may warn. SHA-256 checksum verification protects transport integrity, not publisher attestation.

## Out of scope

- Compromised local OS user account with direct access to local `daemon.json`, `hosts.json`, the local Unix socket, or process memory.
- Confidentiality of telemetry carried over user-configured unauthenticated `tcp://` endpoints (use `pair://` or `ssh://` across untrusted networks).
- Enforcing resource quotas or isolating untrusted processes (Baro observes; it does not sandbox workloads).

## Reporting

Report security issues privately to the repository owner without attaching `hosts.json`, unredacted incident reports, `tcp-auth` tokens, or raw process command lines.
