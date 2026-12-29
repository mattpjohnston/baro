use std::num::NonZeroUsize;
use std::sync::Arc;

use baro_core::automation::{
    AttributionKind, AttributionSource, CallerContext, Confidence, EXIT_NO_MATCH, EXIT_OK,
    EmptyReason, EnvReadability, ErrorCode, Event, EventCursor, EventEnvelope, EventQueue,
    EventStream, GapCause, MatchRule, QueryRequest, QueryStatus, ResolutionStatus, SessionFilter,
    SessionScope, SourceKind, TimeSelection, UnresolvedReason, attribute_workload,
    attribute_workload_with_env, capabilities, group_samples, resolve_session, run_query,
    session_tag_from_env,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Bytes, HostId, NonNegF32, Pid, ProcessSample, SystemSnapshot};
use baro_core::workloads::{WorkloadGroup, group_workloads};

fn process(
    pid: u32,
    parent: u32,
    name: &str,
    cwd: Option<&str>,
    tag: Option<&str>,
) -> ProcessSample {
    ProcessSample {
        pid: Pid::new(pid).unwrap_or(Pid::ONE),
        ppid: parent,
        name: Arc::from(name),
        cmdline: Arc::from(name),
        cwd: cwd.map(Arc::from),
        session_tag: tag.map(Arc::from),
        cpu_pct: NonNegF32::new(10.0),
        rss: Bytes(1024),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    }
}

fn group_for(groups: &[WorkloadGroup], pid: u32) -> Option<&WorkloadGroup> {
    groups
        .iter()
        .find(|g| g.members.iter().any(|m| m.pid.get() == pid))
}

fn field<'a>(value: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
    value.get(key).unwrap_or(&serde_json::Value::Null)
}

fn demo(scenario: SimScenario) -> Vec<SystemSnapshot> {
    SimCollector::with_scenario(7, scenario).preseed_history(120)
}

fn with_processes(base: &SystemSnapshot, ts: u64, processes: Vec<ProcessSample>) -> SystemSnapshot {
    let mut sample = base.clone();
    sample.timestamp_ms = ts;
    sample.processes = processes;
    sample
}

fn remote_caller() -> CallerContext {
    CallerContext {
        pid: 999_999,
        ppid: None,
        session_tag: Some(String::from("baro:ml")),
        telemetry_is_local: false,
    }
}

#[test]
fn attribution_distinguishes_every_kind_and_never_assumes_cwd_proves_environ() {
    let processes = vec![
        process(10, 1, "train.py", Some("/srv/a"), None),
        process(20, 1, "root-daemon", None, None),
        process(30, 1, "agent", Some("/srv/b"), Some("baro:ml")),
        process(40, 1, "vim", Some("/srv/c"), Some("tmux:%3")),
        process(50, 1, "bash", Some("/srv/d"), Some("rex:blk-1")),
        process(51, 50, "python", Some("/srv/d"), None),
        process(60, 1, "claude", Some("/srv/e"), Some("agents/core")),
    ];
    let groups = group_workloads(&processes);
    let attr = |pid| attribute_workload(group_for(&groups, pid).expect("group"), &processes);

    // Wire/collector samples without explicit env readability confirmation must NOT claim
    // ConfirmedAbsent solely because `cwd` is readable.
    let unverified = attr(10);
    assert_eq!(unverified.kind, AttributionKind::Unknown);
    assert_eq!(unverified.source, AttributionSource::EnvironmentUnverified);
    assert_eq!(unverified.confidence, Confidence::Low);
    assert!(!unverified.is_standalone());
    assert_eq!(unverified.summary(), "No session tag · env unverified");

    // When environment readability is explicitly proven, untagged groups are ConfirmedAbsent.
    let confirmed = attribute_workload_with_env(
        group_for(&groups, 10).expect("group"),
        &processes,
        EnvReadability::ConfirmedReadable,
    );
    assert_eq!(confirmed.kind, AttributionKind::ConfirmedAbsent);
    assert_eq!(confirmed.source, AttributionSource::ProcessTree);
    assert!(confirmed.is_standalone());
    assert_eq!(confirmed.summary(), "Standalone · no session");

    // ConfirmedReadable must rely exclusively on EnvReadability, never on `cwd.is_some()`.
    let confirmed_no_cwd = attribute_workload_with_env(
        group_for(&groups, 20).expect("group without cwd"),
        &processes,
        EnvReadability::ConfirmedReadable,
    );
    assert_eq!(confirmed_no_cwd.kind, AttributionKind::ConfirmedAbsent);
    assert_eq!(confirmed_no_cwd.source, AttributionSource::ProcessTree);
    assert_eq!(confirmed_no_cwd.summary(), "Standalone · no session");

    let unknown = attr(20);
    assert_eq!(unknown.kind, AttributionKind::Unknown);
    assert_eq!(unknown.source, AttributionSource::UnreadableEnvironment);
    assert_eq!(unknown.confidence, Confidence::Low);
    assert_eq!(
        unknown.summary(),
        "Unknown · session environment unreadable"
    );

    let declared = attr(30);
    assert_eq!(
        (declared.kind, declared.source, declared.confidence),
        (
            AttributionKind::Declared,
            AttributionSource::BaroWorkload,
            Confidence::High
        )
    );
    assert_eq!(declared.summary(), "Declared · baro:ml · BARO_WORKLOAD");

    let inferred = attr(40);
    assert_eq!(
        (inferred.kind, inferred.source, inferred.confidence),
        (
            AttributionKind::Inferred,
            AttributionSource::TmuxPane,
            Confidence::Medium
        )
    );

    // Only the wrapper shell carries REX_BLOCK; the python doing the work inherited it.
    let inherited = attr(51);
    assert_eq!(inherited.kind, AttributionKind::Inherited);
    assert_eq!(inherited.source, AttributionSource::RexBlock);
    assert_eq!(inherited.confidence, Confidence::Low);
    assert_eq!(
        (inherited.direct_members, inherited.inherited_members),
        (1, 1)
    );

    // "claude" is a familiar agent name, but nothing about the name changes attribution.
    let unprefixed = attr(60);
    assert_eq!(
        (unprefixed.kind, unprefixed.source, unprefixed.confidence),
        (
            AttributionKind::Declared,
            AttributionSource::UnprefixedTag,
            Confidence::Low
        )
    );
}

#[test]
fn caller_env_follows_collector_precedence() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        }
    };
    assert_eq!(
        session_tag_from_env(env(&[
            ("REX_BLOCK", "b"),
            ("TMUX_PANE", "%1"),
            ("BARO_WORKLOAD", "ml")
        ])),
        Some(String::from("baro:ml"))
    );
    assert_eq!(
        session_tag_from_env(env(&[
            ("ZELLIJ_SESSION_NAME", "dev"),
            ("ZELLIJ_PANE_ID", "7")
        ])),
        Some(String::from("zellij:dev:7"))
    );
    assert_eq!(
        session_tag_from_env(env(&[("BARO_WORKLOAD", "  "), ("REX_BLOCK", "b")])),
        Some(String::from("rex:b"))
    );
    assert_eq!(session_tag_from_env(env(&[("HOME", "/root")])), None);
}

#[test]
fn session_filter_parsing_rejects_blank_values() {
    assert_eq!(SessionFilter::parse("self"), Ok(SessionFilter::Caller));
    assert_eq!(
        SessionFilter::parse("session:baro:ml"),
        Ok(SessionFilter::Tag(String::from("baro:ml")))
    );
    let err = SessionFilter::parse("  ").expect_err("blank filter");
    assert_eq!(err.code, ErrorCode::InvalidArguments);
}

#[test]
fn time_selection_validates_every_shape() {
    assert_eq!(
        TimeSelection::from_args(None, None, None),
        Ok(TimeSelection::Retained)
    );
    assert_eq!(
        TimeSelection::from_args(Some(1), Some(2), None),
        Ok(TimeSelection::Between {
            from_ms: 1,
            to_ms: 2
        })
    );
    assert_eq!(
        TimeSelection::from_args(None, None, Some(30)),
        Ok(TimeSelection::Window { secs: 30 })
    );
    for (from, to, window) in [
        (Some(2), Some(2), None),
        (Some(1), None, None),
        (None, Some(1), None),
        (None, None, Some(0)),
        (None, None, Some(8 * 24 * 3_600)),
        (Some(1), Some(2), Some(3)),
    ] {
        let err = TimeSelection::from_args(from, to, window).expect_err("invalid range");
        assert_eq!(err.code, ErrorCode::InvalidTimeRange);
        assert_eq!(err.exit_code(), 2);
    }
}

#[test]
fn default_query_includes_standalone_workloads_in_every_demo_scenario() {
    for scenario in [
        SimScenario::MlDataloader,
        SimScenario::AgentsMemory,
        SimScenario::GamingStutter,
    ] {
        let samples = demo(scenario);
        let report = run_query(
            &samples,
            SourceKind::Demo,
            &QueryRequest {
                time: TimeSelection::Retained,
                session: None,
            },
            &remote_caller(),
        )
        .expect("query");
        assert_eq!(report.status, QueryStatus::Ok);
        assert_eq!(report.exit_code(), EXIT_OK);
        assert_eq!(report.host, scenario.host_name());
        assert_eq!(report.range.sample_count, 120);
        assert_eq!(report.samples.len(), 120);
        assert_ne!(report.workloads.len(), 0);
        assert!(report.session.is_none());
    }
    let ml = run_query(
        &demo(SimScenario::MlDataloader),
        SourceKind::Demo,
        &QueryRequest {
            time: TimeSelection::Retained,
            session: None,
        },
        &remote_caller(),
    )
    .expect("ml query");
    let train = ml
        .workloads
        .iter()
        .find(|w| w.display_name.starts_with("train_eval.py"))
        .expect("standalone train_eval workload");
    assert_eq!(train.session_tag, None);
    assert_eq!(train.attribution.kind, AttributionKind::Unknown);
    assert_eq!(
        train.attribution.source,
        AttributionSource::EnvironmentUnverified
    );
    assert!(
        ml.workloads
            .iter()
            .any(|w| w.session_tag.as_deref() == Some("agents/core"))
    );
}

#[test]
fn window_and_between_ranges_are_inclusive_and_bounded() {
    let samples = demo(SimScenario::GamingStutter);
    let last = samples.last().expect("last").timestamp_ms;
    let window = run_query(
        &samples,
        SourceKind::Demo,
        &QueryRequest {
            time: TimeSelection::Window { secs: 10 },
            session: None,
        },
        &remote_caller(),
    )
    .expect("window");
    assert_eq!(window.range.sample_count, 11);
    assert_eq!(window.range.last_ms, Some(last));
    assert_eq!(window.range.requested.window_secs, Some(10));

    let before = run_query(
        &samples,
        SourceKind::Demo,
        &QueryRequest {
            time: TimeSelection::Between {
                from_ms: 1,
                to_ms: 2,
            },
            session: None,
        },
        &remote_caller(),
    )
    .expect("empty query");
    assert_eq!(before.status, QueryStatus::Empty);
    assert_eq!(
        before.empty_reason,
        Some(EmptyReason::RangePrecedesRetention)
    );
    assert_eq!(before.exit_code(), EXIT_NO_MATCH);
    assert!(before.samples.is_empty() && before.workloads.is_empty());
    assert_eq!(before.range.first_ms, None);
}

#[test]
fn unresolved_session_never_broadens_the_query() {
    let samples = demo(SimScenario::MlDataloader);
    let report = run_query(
        &samples,
        SourceKind::Demo,
        &QueryRequest {
            time: TimeSelection::Retained,
            session: Some(SessionFilter::Tag(String::from("baro:does-not-exist"))),
        },
        &remote_caller(),
    )
    .expect("query");
    assert_eq!(report.status, QueryStatus::Unresolved);
    assert_eq!(report.exit_code(), EXIT_NO_MATCH);
    assert_eq!(
        report.workloads.len(),
        0,
        "unresolved filter must not list workloads"
    );
    assert_eq!(report.samples.len(), 0);
    let session = report.session.expect("session resolution");
    assert_eq!(session.reason, Some(UnresolvedReason::NoMatchingSession));
    assert!(session.explanation.contains("Nothing was widened"));
    assert_eq!(session.candidates, vec![String::from("agents/core")]);
}

#[test]
fn caller_session_is_never_resolved_against_demo_or_remote_telemetry() {
    let samples = demo(SimScenario::AgentsMemory);
    let report = run_query(
        &samples,
        SourceKind::Demo,
        &QueryRequest {
            time: TimeSelection::Retained,
            session: Some(SessionFilter::Caller),
        },
        &remote_caller(),
    )
    .expect("query");
    assert_eq!(report.status, QueryStatus::Unresolved);
    assert_eq!(report.workloads.len(), 0);
    let session = report.session.expect("resolution");
    assert_eq!(session.requested, "self");
    assert_eq!(session.reason, Some(UnresolvedReason::CallerNotOnHost));
}

fn two_run_samples(base: &SystemSnapshot) -> Vec<SystemSnapshot> {
    let mine = |pid| process(pid, 1, "agent", Some("/srv/me"), Some("tmux:%3"));
    let other = process(7, 1, "other", Some("/srv/x"), None);
    // tmux:%3 appears in samples 0..5 (PID 500), disappears, then a new run appears in 8..12 (PID 800).
    (0_u64..12)
        .map(|i| {
            let mut procs = vec![other.clone()];
            if i < 5 {
                procs.push(mine(500));
            } else if i >= 8 {
                procs.push(mine(800));
            }
            with_processes(base, 1_000_000 + i * 1_000, procs)
        })
        .collect()
}

#[test]
fn caller_session_resolution_requires_verified_active_lineage() {
    let base = demo(SimScenario::MlDataloader);
    let base = base.first().expect("base");
    let mine = |pid| process(pid, 1, "agent", Some("/srv/me"), Some("tmux:%3"));
    let other = process(7, 1, "other", Some("/srv/x"), None);
    let samples = two_run_samples(base);
    let grouped = group_samples(&samples);

    let no_env = CallerContext {
        pid: 4242,
        ppid: None,
        session_tag: None,
        telemetry_is_local: true,
    };
    assert_eq!(
        resolve_session(&SessionFilter::Caller, &grouped, &no_env).reason,
        Some(UnresolvedReason::CallerHasNoSession)
    );

    let unseen = CallerContext {
        pid: 4242,
        ppid: None,
        session_tag: Some(String::from("baro:never")),
        telemetry_is_local: true,
    };
    assert_eq!(
        resolve_session(&SessionFilter::Caller, &grouped, &unseen).reason,
        Some(UnresolvedReason::CallerSessionNotObserved)
    );

    // Unrelated PID carrying the same tag must NOT claim PID 800's run by tag alone.
    let impostor = CallerContext {
        pid: 4242,
        ppid: Some(4200),
        session_tag: Some(String::from("tmux:%3")),
        telemetry_is_local: true,
    };
    let r = resolve_session(&SessionFilter::Caller, &grouped, &impostor);
    assert_eq!(r.status, ResolutionStatus::Unresolved);
    assert_eq!(r.reason, Some(UnresolvedReason::CallerLifetimeUnverified));

    // A historical run that ended before the newest sample cannot be claimed by `--session self`.
    let ended_samples: Vec<SystemSnapshot> = (0_u64..6)
        .map(|i| {
            let mut procs = vec![other.clone()];
            if i < 4 {
                procs.push(mine(800));
            }
            with_processes(base, 2_000_000 + i * 1_000, procs)
        })
        .collect();
    let ended_caller = CallerContext {
        pid: 800,
        ppid: None,
        session_tag: Some(String::from("tmux:%3")),
        telemetry_is_local: true,
    };
    let r = resolve_session(
        &SessionFilter::Caller,
        &group_samples(&ended_samples),
        &ended_caller,
    );
    assert_eq!(r.status, ResolutionStatus::Unresolved);
    assert_eq!(r.reason, Some(UnresolvedReason::CallerLifetimeUnverified));

    // Direct caller PID in the active run resolves at full inferred confidence.
    let observed = CallerContext {
        pid: 800,
        ppid: None,
        session_tag: Some(String::from("tmux:%3")),
        telemetry_is_local: true,
    };
    let r = resolve_session(&SessionFilter::Caller, &grouped, &observed);
    assert_eq!(r.status, ResolutionStatus::Resolved);
    assert_eq!(r.matched_by, Some(MatchRule::CallerEnvironment));
    assert_eq!(r.kind, Some(AttributionKind::Inferred));
    assert_eq!(r.confidence, Some(Confidence::Medium));
    let life = r.lifetime.as_ref().expect("lifetime");
    assert_eq!(life.runs, 2);
    assert!(life.scoped_to_latest_run);
    assert_eq!(life.first_seen_ms, 1_008_000);
    assert_eq!(life.pids, vec![800]);
    assert!(r.caller.as_ref().expect("caller").observed_in_latest_sample);
}

#[test]
fn active_run_scope_resolves_parent_lineage_and_never_leaks_other_runs() {
    let base = demo(SimScenario::MlDataloader);
    let base = base.first().expect("base");
    let mine = |pid| process(pid, 1, "agent", Some("/srv/me"), Some("tmux:%3"));
    let other = process(7, 1, "other", Some("/srv/x"), None);
    let samples = two_run_samples(base);
    let grouped = group_samples(&samples);

    // Short-lived CLI child whose parent (ppid 800) is in the active run resolves via lineage.
    let child_cli = CallerContext {
        pid: 9999,
        ppid: Some(800),
        session_tag: Some(String::from("tmux:%3")),
        telemetry_is_local: true,
    };
    let r = resolve_session(&SessionFilter::Caller, &grouped, &child_cli);
    assert_eq!(r.status, ResolutionStatus::Resolved);
    assert_eq!(r.confidence, Some(Confidence::Low));
    assert!(!r.caller.as_ref().expect("caller").observed_in_latest_sample);

    // SessionScope::ActiveRun must skip earlier runs during replay and close permanently if a
    // disjoint PID reuses the tag on a live tick.
    let scope = SessionScope::from_resolution(Some(&r), &child_cli);
    let mut stream = EventStream::with_scope("linux-ml", scope);
    let replayed = stream
        .replay(
            &samples,
            Some(&EventCursor {
                host: String::from("linux-ml"),
                sample_ms: 999_000,
                event_idx: None,
            }),
            1_000,
        )
        .expect("replay");
    for ev in &replayed {
        if let Event::Snapshot(snap) = &ev.event {
            if ev.timestamp_ms < 1_008_000 {
                assert_eq!(snap.workload_count, 0);
            } else {
                assert_eq!(snap.workload_count, 1);
            }
        }
    }
    let reused = with_processes(base, 1_012_000, vec![other, mine(9500)]);
    let events = stream.ingest(&reused).expect("ingest");
    let snap = match events.first().map(|e| &e.event) {
        Some(Event::Snapshot(s)) => Some(s),
        _ => None,
    }
    .expect("snapshot");
    assert_eq!(
        snap.workload_count, 0,
        "disjoint PID reusing tag must never leak into --session self stream"
    );
}

#[test]
fn adjacent_pid_swap_with_same_tag_splits_runs_and_rejects_exited_caller() {
    let base = demo(SimScenario::MlDataloader);
    let base = base.first().expect("base");
    let mine = |pid| process(pid, 1, "agent", Some("/srv/me"), Some("tmux:%3"));
    let other = process(7, 1, "other", Some("/srv/x"), None);
    // Samples 0..5 have PID 500, samples 5..10 immediately swap to unrelated PID 800 with NO gap.
    let samples: Vec<SystemSnapshot> = (0_u64..10)
        .map(|i| {
            let pid = if i < 5 { 500 } else { 800 };
            with_processes(base, 3_000_000 + i * 1_000, vec![other.clone(), mine(pid)])
        })
        .collect();
    let grouped = group_samples(&samples);

    // Exited PID 500 must NOT claim PID 800's active run even though the tag was continuously present.
    let old_caller = CallerContext {
        pid: 500,
        ppid: None,
        session_tag: Some(String::from("tmux:%3")),
        telemetry_is_local: true,
    };
    let old_res = resolve_session(&SessionFilter::Caller, &grouped, &old_caller);
    assert_eq!(old_res.status, ResolutionStatus::Unresolved);
    assert_eq!(
        old_res.reason,
        Some(UnresolvedReason::CallerLifetimeUnverified)
    );

    // Active PID 800 resolves ONLY samples 5..10 (excluding PID 500's adjacent samples 0..5).
    let cur_caller = CallerContext {
        pid: 800,
        ppid: None,
        session_tag: Some(String::from("tmux:%3")),
        telemetry_is_local: true,
    };
    let report = run_query(
        &samples,
        SourceKind::LocalDaemon,
        &QueryRequest {
            time: TimeSelection::Retained,
            session: Some(SessionFilter::Caller),
        },
        &cur_caller,
    )
    .expect("query");
    assert_eq!(report.status, QueryStatus::Ok);
    let session = report.session.as_ref().expect("session");
    let life = session.lifetime.as_ref().expect("lifetime");
    assert_eq!(life.runs, 2);
    assert_eq!(life.first_seen_ms, 3_005_000);
    assert_eq!(life.sample_count, 5);
    assert_eq!(life.pids, vec![800]);
    let present_ts: Vec<u64> = report
        .samples
        .iter()
        .filter(|s| s.session_present == Some(true))
        .map(|s| s.timestamp_ms)
        .collect();
    assert_eq!(
        present_ts,
        vec![3_005_000, 3_006_000, 3_007_000, 3_008_000, 3_009_000]
    );
}

#[test]
fn suffix_matches_resolve_or_report_ambiguity() {
    let base = demo(SimScenario::MlDataloader);
    let base = base.first().expect("base");
    let one = vec![with_processes(
        base,
        10,
        vec![process(5, 1, "a", Some("/a"), Some("baro:ml-run"))],
    )];
    let r = resolve_session(
        &SessionFilter::Tag(String::from("ml-run")),
        &group_samples(&one),
        &remote_caller(),
    );
    assert_eq!(r.status, ResolutionStatus::Resolved);
    assert_eq!(r.matched_by, Some(MatchRule::Suffix));
    assert_eq!(r.session_tag.as_deref(), Some("baro:ml-run"));

    let two = vec![with_processes(
        base,
        10,
        vec![
            process(5, 1, "a", Some("/a"), Some("baro:x")),
            process(6, 1, "b", Some("/b"), Some("rex:x")),
        ],
    )];
    let r = resolve_session(
        &SessionFilter::Tag(String::from("x")),
        &group_samples(&two),
        &remote_caller(),
    );
    assert_eq!(r.status, ResolutionStatus::Ambiguous);
    assert_eq!(r.reason, Some(UnresolvedReason::AmbiguousSuffix));
    assert_eq!(
        r.candidates,
        vec![String::from("baro:x"), String::from("rex:x")]
    );
}

#[test]
fn resolved_session_scopes_workloads_and_marks_sample_presence() {
    let samples = demo(SimScenario::MlDataloader);
    let report = run_query(
        &samples,
        SourceKind::Demo,
        &QueryRequest {
            time: TimeSelection::Retained,
            session: Some(SessionFilter::Tag(String::from("agents/core"))),
        },
        &remote_caller(),
    )
    .expect("query");
    assert_eq!(report.status, QueryStatus::Ok);
    assert!(
        report
            .workloads
            .iter()
            .all(|w| w.session_tag.as_deref() == Some("agents/core"))
    );
    assert_ne!(report.workloads.len(), 0);
    assert!(
        report
            .samples
            .iter()
            .all(|s| s.session_present == Some(true))
    );
}

#[test]
fn event_stream_sequences_dedupes_reports_changes_and_rejects_host_mismatch() {
    let samples = demo(SimScenario::MlDataloader);
    let mut stream = EventStream::new("linux-ml", None);
    let mut events: Vec<EventEnvelope> = Vec::new();
    for sample in &samples {
        events.extend(stream.ingest(sample).expect("ingest"));
    }
    // Reconnect backfill repeats samples; nothing is emitted twice.
    for sample in &samples {
        assert_eq!(stream.ingest(sample).expect("dedupe").len(), 0);
    }
    assert!(
        events
            .iter()
            .zip(events.iter().skip(1))
            .all(|(a, b)| b.seq == a.seq + 1)
    );
    let snapshots = events
        .iter()
        .filter(|e| matches!(e.event, Event::Snapshot(_)))
        .count();
    assert_eq!(snapshots, 120);
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event, Event::PressureChange(_)))
    );
    // Every event emitted carries a unique per-event cursor.
    let cursors: Vec<&str> = events.iter().filter_map(|e| e.cursor.as_deref()).collect();
    let unique: std::collections::BTreeSet<&str> = cursors.iter().copied().collect();
    assert_eq!(cursors.len(), unique.len());

    // A sample claiming a different host ID must fail closed with HostMismatch.
    let mut rogue = samples.last().expect("last").clone();
    rogue.timestamp_ms += 1_000;
    rogue.host.id = HostId::new("other-box").expect("host id");
    let err = stream.ingest(&rogue).expect_err("host mismatch");
    assert_eq!(err.code, ErrorCode::HostMismatch);

    let base = samples.first().expect("base");
    let mut scoped = EventStream::new("linux-ml", Some(String::from("baro:job")));
    let first = with_processes(base, 1, vec![process(5, 1, "a", Some("/a"), None)]);
    let second = with_processes(
        base,
        2,
        vec![
            process(5, 1, "a", Some("/a"), None),
            process(6, 1, "job", Some("/b"), Some("baro:job")),
        ],
    );
    let _ = scoped.ingest(&first).expect("first");
    let changes = scoped.ingest(&second).expect("second");
    let change = changes
        .iter()
        .find_map(|e| match &e.event {
            Event::WorkloadChange(change) => Some(change),
            _ => None,
        })
        .expect("workload change");
    assert_eq!(change.appeared.len(), 1);
    assert_eq!(
        change
            .appeared
            .first()
            .and_then(|w| w.session_tag.as_deref()),
        Some("baro:job")
    );
    let snap = match changes.first().map(|e| &e.event) {
        Some(Event::Snapshot(snap)) => Some(snap),
        _ => None,
    }
    .expect("snapshot first");
    assert_eq!(
        snap.workload_count, 1,
        "unscoped standalone workload stays out of a session stream"
    );
}

#[test]
fn cursor_replay_preserves_transitions_across_all_three_demo_scenarios() {
    // Explicit ML stall transition: resuming at legacy cursor v1:1765320077000:linux-ml must
    // still emit PressureChange at 1765320078000, and mid-sample resume at .0 must emit .1.
    let ml = demo(SimScenario::MlDataloader);
    let mut ml_stream = EventStream::new("linux-ml", None);
    let legacy = EventCursor::parse("v1:1765320077000:linux-ml").expect("parse");
    let replayed = ml_stream
        .replay(&ml, Some(&legacy), 1_000)
        .expect("replay ml");
    assert!(
        replayed.iter().any(|e| {
            e.timestamp_ms == 1_765_320_078_000 && matches!(e.event, Event::PressureChange(_))
        }),
        "resuming ML at 1765320077000 must still emit PressureChange at 1765320078000"
    );

    let mut mid_sample = EventStream::new("linux-ml", None);
    let after_snap = EventCursor::parse("v1:1765320078000.0:linux-ml").expect("parse");
    let replayed_mid = mid_sample
        .replay(&ml, Some(&after_snap), 1_000)
        .expect("replay mid");
    let first_ev = replayed_mid.first().expect("first after .0");
    assert_eq!(first_ev.timestamp_ms, 1_765_320_078_000);
    assert!(
        matches!(first_ev.event, Event::PressureChange(_)),
        "resuming after .0 snapshot must emit remaining .1 PressureChange, got {:?}",
        first_ev.event
    );
    assert_eq!(
        first_ev.cursor.as_deref(),
        Some("v1:1765320078000.1:linux-ml")
    );

    // Every transition emitted during a full run across all 3 scenarios must also be emitted
    // when resuming from the immediately preceding sample's cursor.
    for scenario in [
        SimScenario::MlDataloader,
        SimScenario::AgentsMemory,
        SimScenario::GamingStutter,
    ] {
        let samples = demo(scenario);
        let host = scenario.host_name();
        let mut full = EventStream::new(host, None);
        let all: Vec<EventEnvelope> = samples
            .iter()
            .flat_map(|s| full.ingest(s).expect("ingest"))
            .collect();
        let transition_ts = all
            .iter()
            .find(|e| matches!(e.event, Event::PressureChange(_)))
            .map(|e| e.timestamp_ms)
            .expect("scenario must have at least one pressure transition");
        let prev_ts = samples
            .iter()
            .rev()
            .find(|s| s.timestamp_ms < transition_ts)
            .map(|s| s.timestamp_ms)
            .expect("preceding sample");
        let mut resumed = EventStream::new(host, None);
        let cursor = EventCursor {
            host: host.to_owned(),
            sample_ms: prev_ts,
            event_idx: None,
        };
        let tail = resumed
            .replay(&samples, Some(&cursor), 1_000)
            .expect("replay");
        assert!(
            tail.iter().any(|e| {
                e.timestamp_ms == transition_ts && matches!(e.event, Event::PressureChange(_))
            }),
            "{host}: resuming from {prev_ts} lost PressureChange at {transition_ts}"
        );
    }
}

#[test]
fn replay_resumes_after_cursor_and_flags_expired_cursors() {
    let samples = demo(SimScenario::AgentsMemory);
    let first_ms = samples.first().expect("first").timestamp_ms;
    let mid = samples.get(100).expect("mid").timestamp_ms;

    let mut fresh = EventStream::new("mbp-m4", None);
    let latest_only = fresh.replay(&samples, None, 1_000).expect("replay");
    assert_eq!(latest_only.len(), 1);

    let mut resumed = EventStream::new("mbp-m4", None);
    let cursor = EventCursor {
        host: String::from("mbp-m4"),
        sample_ms: mid,
        event_idx: None,
    };
    let replayed = resumed
        .replay(&samples, Some(&cursor), 1_000)
        .expect("replay");
    assert_eq!(
        replayed
            .iter()
            .filter(|e| matches!(e.event, Event::Snapshot(_)))
            .count(),
        19
    );
    assert!(!replayed.iter().any(|e| matches!(e.event, Event::Gap(_))));

    let mut expired = EventStream::new("mbp-m4", None);
    let old = EventCursor {
        host: String::from("mbp-m4"),
        sample_ms: first_ms - 60_000,
        event_idx: None,
    };
    let replayed = expired.replay(&samples, Some(&old), 1_000).expect("replay");
    let gap = match replayed.first().map(|e| &e.event) {
        Some(Event::Gap(gap)) => Some(gap),
        _ => None,
    }
    .expect("expired cursor must start with a gap");
    assert_eq!(gap.cause, GapCause::CursorExpired);
    assert_eq!((gap.from_ms, gap.to_ms), (first_ms - 60_000, first_ms));

    assert_eq!(
        cursor
            .ensure_host("linux-ml")
            .expect_err("host mismatch")
            .code,
        ErrorCode::CursorHostMismatch
    );
}

#[test]
fn bounded_queue_drops_oldest_with_one_explicit_notice() {
    let samples = demo(SimScenario::GamingStutter);
    let mut stream = EventStream::new("win-gaming", None);
    let events: Vec<EventEnvelope> = samples
        .iter()
        .take(10)
        .flat_map(|s| stream.ingest(s).expect("ingest"))
        .collect();
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    let mut queue = EventQueue::new(NonZeroUsize::new(3).expect("cap"));
    let mut iter = events.into_iter();
    queue.push(iter.next().expect("first"));
    let first = queue.pop().expect("first pop");
    for event in iter {
        queue.push(event);
    }
    assert_eq!(queue.len(), 3, "queue never grows past its bound");
    let notice = queue.pop().expect("notice");
    let dropped = match &notice.event {
        Event::Dropped(dropped) => Some(dropped),
        _ => None,
    }
    .expect("expected dropped notice");
    let dropped_count = seqs.len() as u64 - 1 - 3;
    assert_eq!(dropped.count, dropped_count);
    assert_eq!(Some(&dropped.first_seq), seqs.get(1));
    assert_eq!(notice.seq, dropped.last_seq);
    assert_eq!(dropped.replay_cursor, first.cursor);
    let rest: Vec<u64> = std::iter::from_fn(|| queue.pop()).map(|e| e.seq).collect();
    assert_eq!(rest.len(), 3);
    assert!(rest.iter().all(|seq| *seq > notice.seq));
    assert_eq!(queue.total_dropped(), dropped_count);
}

#[test]
fn event_envelope_wire_shape_is_stable() {
    let samples = demo(SimScenario::MlDataloader);
    let mut stream = EventStream::new("linux-ml", None);
    let event = stream
        .ingest(samples.first().expect("sample"))
        .expect("ingest")
        .remove(0);
    let json = serde_json::to_value(&event).expect("json");
    assert_eq!(field(&json, "schema"), "baro.events.v1");
    assert_eq!(field(&json, "kind"), "snapshot");
    assert_eq!(field(&json, "seq"), 1);
    assert!(field(field(&json, "data"), "workloads").is_array());
    let parsed: EventEnvelope = serde_json::from_value(json).expect("roundtrip");
    assert_eq!(parsed, event);
}

#[test]
fn capabilities_document_every_code_kind_schema_and_accurate_units() {
    let doc = serde_json::to_value(capabilities()).expect("json");
    assert_eq!(field(&doc, "schema"), "baro.capabilities.v1");
    let names: Vec<&str> = field(&doc, "schemas")
        .as_array()
        .expect("schemas")
        .iter()
        .filter_map(|s| field(s, "name").as_str())
        .collect();
    for schema in [
        "baro.capabilities.v1",
        "baro.query.v1",
        "baro.events.v1",
        "baro.error.v1",
    ] {
        assert!(names.contains(&schema), "{schema} missing");
    }
    let codes: Vec<&str> = field(&doc, "error_codes")
        .as_array()
        .expect("codes")
        .iter()
        .filter_map(|c| field(c, "code").as_str())
        .collect();
    for code in ErrorCode::ALL {
        assert!(codes.contains(&code.as_str()));
    }
    let exits: Vec<u64> = field(&doc, "exit_codes")
        .as_array()
        .expect("exits")
        .iter()
        .filter_map(|c| field(c, "exit_code").as_u64())
        .collect();
    assert_eq!(exits, vec![0, 1, 2, 3, 4]);
    assert_eq!(field(&doc, "event_kinds").as_array().map(Vec::len), Some(7));
    assert_eq!(field(&doc, "attribution").as_array().map(Vec::len), Some(6));

    // Verify timestamps vs durations and memory_used_pct vs memory_pressure_pct are separated.
    let units = field(&doc, "units").as_array().expect("units");
    let has_unit = |needle_field: &str, expected_unit: &str| {
        units.iter().any(|u| {
            field(u, "field")
                .as_str()
                .is_some_and(|f| f.contains(needle_field))
                && field(u, "unit").as_str() == Some(expected_unit)
        })
    };
    assert!(has_unit("timestamp_ms", "unix_ms"));
    assert!(has_unit("duration_ms", "milliseconds"));
    assert!(has_unit("heartbeat_ms", "milliseconds"));
    assert!(has_unit("timeout_ms", "milliseconds"));
    assert!(has_unit("memory_used_pct", "percent_of_physical_memory"));
    assert!(has_unit("memory_pressure_pct", "pressure_score_0_100"));
}

#[test]
fn verified_session_survives_more_than_64_distinct_pids() {
    let base = demo(SimScenario::MlDataloader).remove(0);
    let host = base.host.id.as_str().to_owned();
    let base_ts = 1_765_400_000_000_u64;
    let samples: Vec<SystemSnapshot> = (0_u32..75)
        .map(|step| {
            let pid = 1000 + step;
            let parent = if step == 0 { 1 } else { 1000 + step - 1 };
            with_processes(
                &base,
                base_ts + u64::from(step) * 1_000,
                vec![process(
                    pid,
                    parent,
                    "worker",
                    Some("/srv/app"),
                    Some("baro:long-run"),
                )],
            )
        })
        .collect();
    let grouped = group_samples(&samples);
    let caller = CallerContext {
        pid: 1074,
        ppid: Some(1073),
        session_tag: Some(String::from("baro:long-run")),
        telemetry_is_local: true,
    };
    let resolution = resolve_session(&SessionFilter::Caller, &grouped, &caller);
    assert!(resolution.is_resolved(), "{resolution:?}");
    let life = resolution.lifetime.as_ref().expect("lifetime");
    assert_eq!(life.sample_count, 75);
    assert!(
        life.pids.contains(&1074),
        "newest PID missing: {:?}",
        life.pids
    );

    let snap_workloads = |events: &[EventEnvelope]| -> Option<usize> {
        events.iter().find_map(|e| match &e.event {
            Event::Snapshot(d) => Some(d.workloads.len()),
            _ => None,
        })
    };

    let mut live_stream = EventStream::with_scope(
        host.clone(),
        SessionScope::from_resolution(Some(&resolution), &caller),
    );
    let initial = live_stream.replay(&samples, None, 1_000).expect("replay");
    assert_eq!(snap_workloads(&initial), Some(1));
    let tick_75 = with_processes(
        &base,
        base_ts + 75_000,
        vec![process(
            1075,
            1074,
            "worker",
            Some("/srv/app"),
            Some("baro:long-run"),
        )],
    );
    assert_eq!(
        snap_workloads(&live_stream.ingest(&tick_75).expect("tick 75")),
        Some(1)
    );
    let imposter = with_processes(
        &base,
        base_ts + 76_000,
        vec![process(
            9999,
            1,
            "other",
            Some("/srv/other"),
            Some("baro:long-run"),
        )],
    );
    assert_eq!(
        snap_workloads(&live_stream.ingest(&imposter).expect("imposter")),
        Some(0)
    );

    let mut full_stream = EventStream::with_scope(
        host.clone(),
        SessionScope::from_resolution(Some(&resolution), &caller),
    );
    let cursor = EventCursor {
        host,
        sample_ms: base_ts.saturating_sub(1_000),
        event_idx: None,
    };
    let replayed = full_stream
        .replay(&samples, Some(&cursor), 1_000)
        .expect("full replay");
    let active_snaps = replayed
        .iter()
        .filter(|e| matches!(&e.event, Event::Snapshot(d) if d.workloads.len() == 1))
        .count();
    assert_eq!(active_snaps, 75);
}

#[test]
fn begin_replay_with_eviction_reports_cursor_expired_on_single_sample_eviction() {
    let base = demo(SimScenario::MlDataloader).remove(0);
    let host = base.host.id.as_str().to_owned();
    let base_ts = 1_765_500_000_000_u64;
    let ring: Vec<SystemSnapshot> = (0_u64..4)
        .map(|i| with_processes(&base, base_ts + (i + 2) * 50, Vec::new()))
        .collect();
    // Ring holds [base+100, base+150, base+200, base+250]; cursor was at base+50 which was evicted.
    let cursor = EventCursor {
        host: host.clone(),
        sample_ms: base_ts + 50,
        event_idx: Some(0),
    };
    let mut stream = EventStream::new(host, None);
    let plan = stream
        .begin_replay_with_eviction(&ring, Some(&cursor), 50, Some(base_ts + 50))
        .expect("plan");
    assert_eq!(plan.next_index, 0);
    assert!(
        plan.initial_events.iter().any(|e| matches!(
            &e.event,
            Event::Gap(g) if g.cause == GapCause::CursorExpired
        )),
        "expected cursor_expired gap when last_evicted_ts_ms >= cursor: {:?}",
        plan.initial_events
    );
}

#[test]
fn mid_sample_cursor_with_evicted_predecessor_emits_cursor_expired_gap() {
    let ml = demo(SimScenario::MlDataloader);
    // Pick the exact pressure transition sample at index 78 (1765320078000), drop its
    // predecessor (index 77), and tell EventStream that index 77 was evicted.
    let evicted_ts = ml.get(77).expect("pred").timestamp_ms;
    let survived: Vec<SystemSnapshot> = ml.get(78..82).expect("tail").to_vec();
    let anchor_ts = survived.first().expect("anchor").timestamp_ms;
    let host = survived
        .first()
        .expect("anchor")
        .host
        .id
        .as_str()
        .to_owned();
    let cursor = EventCursor {
        host: host.clone(),
        sample_ms: anchor_ts,
        event_idx: Some(0),
    };
    let input_cursor_str = cursor.encode();
    let mut stream = EventStream::new(host.clone(), None);
    let plan = stream
        .begin_replay_with_eviction(&survived, Some(&cursor), 1_000, Some(evicted_ts))
        .expect("plan");
    assert_eq!(plan.next_index, 1);
    let gap_env = plan
        .initial_events
        .iter()
        .find(|e| {
            matches!(
                &e.event,
                Event::Gap(g) if g.cause == GapCause::CursorExpired
                    && g.from_ms == evicted_ts
                    && g.to_ms == anchor_ts
            )
        })
        .expect("evicted predecessor on mid-sample cursor must report cursor_expired gap");

    // The gap cursor must advance past the input mid-sample cursor so resuming on it progresses
    // to newer samples instead of repeating the same gap forever.
    let gap_cursor_str = gap_env.cursor.as_deref().expect("gap cursor");
    assert_ne!(gap_cursor_str, input_cursor_str);
    assert!(
        gap_cursor_str > input_cursor_str.as_str(),
        "gap cursor {gap_cursor_str} must advance past {input_cursor_str}"
    );
    let resumed_cursor = EventCursor::parse(gap_cursor_str).expect("parse gap cursor");
    assert_eq!(resumed_cursor.sample_ms, anchor_ts);
    assert_eq!(resumed_cursor.event_idx, None);

    let mut next_stream = EventStream::new(host, None);
    let next_plan = next_stream
        .begin_replay_with_eviction(&survived, Some(&resumed_cursor), 1_000, Some(evicted_ts))
        .expect("resume from gap cursor");
    assert!(
        next_plan.initial_events.is_empty(),
        "resuming from gap cursor must not repeat cursor_expired: {:?}",
        next_plan.initial_events
    );
    assert_eq!(next_plan.next_index, 1);
    let next_events = next_stream
        .ingest(survived.get(1).expect("s1"))
        .expect("ingest next sample");
    assert!(
        next_events
            .iter()
            .any(|e| matches!(&e.event, Event::Snapshot(_))),
        "resuming from gap cursor must deliver subsequent sample"
    );
}

#[test]
fn active_run_scope_invalidates_pid_continuity_across_stream_gap() {
    let base = demo(SimScenario::MlDataloader).remove(0);
    let host = base.host.id.as_str().to_owned();
    let t0 = 1_765_600_000_000_u64;
    let samples = vec![
        with_processes(
            &base,
            t0,
            vec![process(
                500,
                1,
                "agent",
                Some("/srv/a"),
                Some("baro:self-gap"),
            )],
        ),
        with_processes(
            &base,
            t0 + 1_000,
            vec![process(
                500,
                1,
                "agent",
                Some("/srv/a"),
                Some("baro:self-gap"),
            )],
        ),
    ];
    let caller = CallerContext {
        pid: 500,
        ppid: Some(1),
        session_tag: Some(String::from("baro:self-gap")),
        telemetry_is_local: true,
    };
    let resolution = resolve_session(&SessionFilter::Caller, &group_samples(&samples), &caller);
    assert!(resolution.is_resolved());

    let mut stream = EventStream::with_scope(
        host,
        SessionScope::from_resolution(Some(&resolution), &caller),
    );
    let initial = stream.replay(&samples, None, 1_000).expect("replay");
    assert!(initial.iter().any(|e| matches!(
        &e.event,
        Event::Snapshot(d) if d.workloads.len() == 1
    )));

    // A disconnect gap occurs; after the gap, an unrelated process reuses PID 500 and the same tag.
    let _gap = stream.gap(t0 + 1_000, t0 + 15_000, GapCause::Disconnect);
    let reused_pid_after_gap = with_processes(
        &base,
        t0 + 15_000,
        vec![process(
            500,
            1,
            "new-proc",
            Some("/srv/b"),
            Some("baro:self-gap"),
        )],
    );
    let after = stream
        .ingest(&reused_pid_after_gap)
        .expect("ingest after gap");
    let snap = after
        .iter()
        .find_map(|e| match &e.event {
            Event::Snapshot(d) => Some(d),
            _ => None,
        })
        .expect("snapshot after gap");
    assert!(
        snap.workloads.is_empty(),
        "PID continuity must be invalidated across a stream gap so reused PID 500 cannot leak in"
    );
}

#[test]
fn historical_gap_before_verified_run_does_not_end_active_run() {
    let base = demo(SimScenario::MlDataloader).remove(0);
    let host = base.host.id.as_str().to_owned();
    let t0 = 1_765_600_010_000_u64;
    let samples = vec![
        with_processes(
            &base,
            t0,
            vec![process(
                500,
                1,
                "agent",
                Some("/srv/a"),
                Some("baro:self-hist"),
            )],
        ),
        with_processes(
            &base,
            t0 + 1_000,
            vec![process(
                500,
                1,
                "agent",
                Some("/srv/a"),
                Some("baro:self-hist"),
            )],
        ),
    ];
    let caller = CallerContext {
        pid: 500,
        ppid: Some(1),
        session_tag: Some(String::from("baro:self-hist")),
        telemetry_is_local: true,
    };
    let resolution = resolve_session(&SessionFilter::Caller, &group_samples(&samples), &caller);
    assert!(resolution.is_resolved());

    let mut stream = EventStream::with_scope(
        host,
        SessionScope::from_resolution(Some(&resolution), &caller),
    );
    let _hist_gap = stream.gap(t0 - 8_000, t0 - 2_000, GapCause::Disconnect);
    let _boundary_gap = stream.gap(t0 - 2_000, t0, GapCause::CursorExpired);

    let first_events = stream
        .ingest(samples.first().expect("s0"))
        .expect("ingest s0");
    assert!(
        first_events
            .iter()
            .any(|e| matches!(&e.event, Event::Snapshot(d) if d.workloads.len() == 1)),
        "historical gaps before first_seen_ms must not kill verified ActiveRun"
    );
    // Even if a delayed historical gap with to_ms <= first_seen_ms arrives after seeding,
    // it must still not terminate the verified ActiveRun.
    let _late_hist = stream.gap(t0 - 5_000, t0, GapCause::BackfillExpired);
    let second_events = stream
        .ingest(samples.get(1).expect("s1"))
        .expect("ingest s1");
    assert!(
        second_events
            .iter()
            .any(|e| matches!(&e.event, Event::Snapshot(d) if d.workloads.len() == 1)),
        "historical gap with to_ms <= first_seen_ms must not end seeded ActiveRun"
    );
}
