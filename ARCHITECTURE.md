# Workload investigation and agent integration

Baro helps people and software agents understand what their machines are doing, what changed and which workloads were involved. The same local investigation should work offline without an account, model, terminal integration or subscription. [Release order](PLAN.md#3-release-roadmap) and [interaction requirements](DESIGN.md#investigating-work) apply to every client.

## Observe · Alpha 1

```text
OS counters and process metadata → baro-collectors → SystemSnapshot
                                         ↓
                              barod retained history
                                         ↓
                       baro-core grouping and comparison
                            ↙            ↓            ↘
                       GPUI           Ratatui       CLI / JSON
```

Clients can also use direct collection or simulated snapshots. Keep OS-specific counters in the collectors. Core owns health, grouping, lens evaluation, units and comparison. Clients own navigation, selection and presentation. A historical investigation must work from the recorded observations alone. Re-evaluating an Auto rule with current preferences is a separate operation.

**Health.** Track receive and transmit intervals independently per interface, including link kind. Retain the strongest evidence alongside machine-wide rates. Drop and error counters can overlap, so estimate the affected share using the larger count divided by packets plus that count. This describes local counters. End-to-end loss, link capacity and culpable processes remain unknown. Keep an isolated event at Notice. Require sufficient traffic, a recognized physical link, repeated observations and elapsed time to escalate. Accumulate subsecond samples over at least one second. Between assessments, report the age of carried evidence. Separate entry and recovery thresholds prevent flicker. Reset on discontinuity. The [tracker](crates/baro-core/src/network.rs) owns the thresholds and the [contract tests](crates/baro-core/tests/network.rs) exercise classification and replay.

**Identity.** Use process ancestry and available session tags for grouping. Display the application and an explicit label or a recognizable project directory. Keep raw keys, executable names and paths for inspection. A formatted name is neither a unique key nor evidence of a task's intent. Two VMs can share an executable and two checkouts can share a project name.

**Time.** Rank retained incidents by severity before comparing their strength. Find the most recent contiguous unconstrained period on that host before the incident. A pressure comparison can include Notice in its reference period. A Notice comparison requires Healthy readings. Pick an actual sample close to the per-resource medians so every process and reading coexisted. Preserve the selected timestamps, range, sample count, short-history fallback and incomplete process coverage. Replaying exact timestamps reproduces the measurements without reselecting a baseline. See the [comparison contract](crates/baro-core/tests/comparison.rs).

**Compatibility.** Packet evidence changes the framed snapshot and delta encoding. All peers must speak protocol v3. Older JSON snapshots can omit evidence. Never invent denominators when reading them. Stop a v2 daemon with its matching client when ready to discard its volatile history, then upgrade the client set and daemon together. The planned public query schema has a separate version from the transport.

## Understand · Alpha 2

[Queries and events](https://github.com/mattpjohnston/baro/issues/44) and [portable incidents](https://github.com/mattpjohnston/baro/issues/45) are planned. Start with a typed Rust query API. A desktop inspector, a terminal command and an external consumer should be able to select the same scope and get identical evidence.

- Discover supported operations, schema versions, units, sampling cadence, freshness, coverage, permissions and explicit missing values. Bound every range and result. Preserve current snapshot and history consumers. Send diagnostics to stderr and document machine errors and exit codes.
- Scope a process to host, boot, PID and start time. Associate it with a run, parent run, session and optional task. Record which producer supplied a label and whether membership was declared, inherited, inferred or unknown. Resolve the caller's own session only with enough evidence. Keep detached workers and ambiguous ancestry visible as gaps.
- Stream scoped transitions as newline-delimited JSON with sequence numbers, a replay cursor, explicit gaps, bounded queues and cancellation. A slow reader must never stall collection. A task producer can separately opt into bounded start, finish and failure markers. Validate producer, scope, size and rate. A marker cannot change a measured health verdict.
- Build a versioned incident from a time range, selected pair, changes, units, associations, contradictions, missing samples and replay metadata. Preview the exact export locally. Default to host aliases and report-local identifiers. Omit command lines, absolute paths, private session IDs and free text. Redact labels too. Reopen the file offline with the same evidence and no connection to the originating host.

## Integrate · Beta 1

[Session providers](https://github.com/mattpjohnston/baro/issues/46) may attach an opt-in status indicator and reciprocal links between Baro and Rex. Resolve the exact live host and pane again on explicit navigation. Explain ambiguous, stale or closed destinations. Support generic tags, tmux and Zellij. Never scrape scrollback, inject commands or infer whether an agent is thinking from CPU use.

[Capacity and optional MCP](https://github.com/mattpjohnston/baro/issues/47) reuse the same scoped queries. Report headroom, bottlenecks, unknowns, freshness and a time window. A bounded wait supports cancellation and timeout. The caller chooses whether to defer, reduce concurrency or start after rechecking. Advice reserves no resources. Keep the MCP adapter opt-in and read-only with a small allowlist, revocable grants and no implicit listener. Exclude shell access, settings writes, process control and grant administration. Check remote grants on every request and reconnect.

## Coordinate · Beta 2

[Run comparisons](https://github.com/mattpjohnston/baro/issues/48) connect parent and delegated work across hosts. Attribute a shared descendant once. Report wall time, CPU time, peak memory, I/O, omissions, environment changes and variability across matched runs. Distinguish sampled peaks from OS high-water marks. Show when the evidence cannot resolve a regression. Rank eligible hosts only on comparable, fresh measurements. Scheduling stays with the user or external runner.

### Proposed CLI examples

These spellings illustrate future workflows. Use [the README](README.md#investigate-a-stall) for commands available today.

```sh
baro capabilities --json
baro status --json
baro workloads list --session self --json
baro workloads inspect --session self --json
baro history --since 10m --json
baro events --session self --json
baro mark --session self --start "Build"
baro incidents list --json
baro incidents export INCIDENT --redact
baro capacity --require-memory 8GiB --wait --timeout 60s --json
baro record --name baseline -- cargo test
baro compare baseline candidate --json
```

The explicit local recording command would run a user-specified child from the CLI. A telemetry query or adapter must never launch one.

## Optional explanations and actions

[Later exploration](https://github.com/mattpjohnston/baro/issues/49) starts with a user-selected redacted report and an explicit choice of provider. Link claims to samples, comparisons or markers. Treat their text as untrusted data. Show uncertainty and conflicting observations. Keep the deterministic report available with inference disabled. No background inference or automatic uploads.

Any future action needs a separate grant, a fresh live target, preview, confirmation, revocation and an audit trail. Reject stale identities and historical targets. Never execute generated text or automatically terminate workloads. See [remote administration](PLAN.md#remote-daemon-administration) and [process controls](https://github.com/mattpjohnston/baro/issues/37).
