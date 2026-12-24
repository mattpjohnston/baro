# Baro Alpha preview

Inspect a workload, find a spike and compare it with a preceding period on the same machine. This preview includes the desktop app, the interactive terminal, the scriptable CLI, the matching local daemon and the bundled post-quantum pairing helper (`baro-net-pair`).

Start with **README.txt** for launch, requirements, upgrade and removal instructions. Check the archive against `SHA256SUMS.txt` before extracting it. **build.txt** identifies the exact revision, pinned `pair-transport` revision, architecture, build host and linked libraries. A checksum detects changed bytes. It does not authenticate the publisher.

## Investigate the same example

- On the desktop, open **Getting started** and press **E** to explore a recorded example. Use **Investigate peak** to compare readings.
- In a terminal, run `baro --demo --demo-scenario ml` and press **c**. Use **[** and **]** to step through the recording. Press **q** to exit.
- For a script, run `baro history --demo --peak --json`. Pass the returned `before_ms` and `after_ms` to `baro history --demo --from <before_ms> --to <after_ms> --json` for an exact replay. Use the full path from README.txt if Baro is outside your PATH.

For live readings, keep all four programs together. Match client and daemon versions on every machine. This build uses protocol v3. Stop older daemons with their matching client before upgrading. Stopping or restarting discards in-memory history. Saved settings survive removal. Keep remote endpoints on trusted networks or paired `pair://` links.

## Scope

This preview targets GNU/Linux x86-64, Apple Silicon macOS and Windows 11 x64. The Linux and Windows packages are unsigned. The Mac app is ad hoc signed and unnotarized. A build host version does not establish a minimum supported OS.

A Windows VM can exercise installation, interaction and software rendering. Hardware graphics performance, physical GPU counters and gaming workloads require separate physical testing. Missing sensors can leave gaps in all three interfaces. Optional graphics tools and drivers are not included.

In `0.1.0-alpha.8`, `baro-net-pair` is bundled in the macOS app, Linux tarball and Windows ZIP with cross-platform local IPC (including Windows loopback descriptor auth and `tcp-auth:` admin tunneling), and authenticated remote `barod` configuration and confirmed self-restart are included across the GUI, TUI and CLI (`baro server config` / `baro server restart --confirm-restart`).

Starting after `0.1.0-alpha.8`, Linux x86-64 releases also ship native `.deb`, `.rpm`, and `.AppImage` desktop bundles built on Ubuntu 24.04 with the pinned `AppImage/type2-runtime` (`20251108`) and listed in `SHA256SUMS.txt` and `release-manifest.json`.

License choices are in LICENSE-MIT and LICENSE-APACHE. Dependency sources and acknowledgements are in THIRD-PARTY-NOTICES.txt.
