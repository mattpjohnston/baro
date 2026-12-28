use std::num::NonZeroUsize;
use std::sync::Arc;

use baro_core::automation::{
    AttributionKind, AttributionSource, CallerContext, Confidence, EXIT_NO_MATCH, EXIT_OK,
    EmptyReason, ErrorCode, Event, EventCursor, EventEnvelope, EventQueue, EventStream, GapCause,
    MatchRule, QueryRequest, QueryStatus, ResolutionStatus, SessionFilter, SourceKind,
    TimeSelection, UnresolvedReason, attribute_workload, capabilities, group_samples,
    resolve_session, run_query, session_tag_from_env,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Bytes, NonNegF32, Pid, ProcessSample, SystemSnapshot};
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
        session_tag: Some(String::from("baro:ml")),
        telemetry_is_local: false,
    }
}

#[test]
fn attribution_distinguishes_every_kind_without_guessing_from_names() {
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
    let attr = |pid| {
        attribute_workload(
            group_for(&groups, pid).expect("group containing pid"),
            &processes,
        )
    };

    let standalone = attr(10);
    assert_eq!(standalone.kind, AttributionKind::ConfirmedAbsent);
    assert_eq!(standalone.source, AttributionSource::ProcessTree);
    assert!(standalone.is_standalone());
    assert_eq!(standalone.summary(), "Standalone · no session");

    let unknown = attr(20);
    assert_eq!(unknown.kind, AttributionKind::Unknown);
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
    assert_eq!(train.attribution.kind, AttributionKind::ConfirmedAbsent);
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
    assert!(
        report.workloads.is_empty(),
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

#[test]
fn caller_session_resolution_uses_host_run_and_process_lifetimes() {
    let base = demo(SimScenario::MlDataloader);
    let base = base.first().expect("base");
    let mine = |pid| process(pid, 1, "agent", Some("/srv/me"), Some("tmux:%3"));
    let other = process(7, 1, "other", Some("/srv/x"), None);
    // tmux:%3 appears in samples 0..5, disappears, then a new occupant appears in 8..12.
    let samples: Vec<SystemSnapshot> = (0_u64..12)
        .map(|i| {
            let mut procs = vec![other.clone()];
            if i < 5 {
                procs.push(mine(500));
            } else if i >= 8 {
                procs.push(mine(800));
            }
            with_processes(base, 1_000_000 + i * 1_000, procs)
        })
        .collect();
    let grouped = group_samples(&samples);

    let no_env = CallerContext {
        pid: 4242,
        session_tag: None,
        telemetry_is_local: true,
    };
    let r = resolve_session(&SessionFilter::Caller, &grouped, &no_env);
    assert_eq!(r.reason, Some(UnresolvedReason::CallerHasNoSession));

    let unseen = CallerContext {
        pid: 4242,
        session_tag: Some(String::from("baro:never")),
        telemetry_is_local: true,
    };
    let r = resolve_session(&SessionFilter::Caller, &grouped, &unseen);
    assert_eq!(r.reason, Some(UnresolvedReason::CallerSessionNotObserved));

    let observed = CallerContext {
        pid: 800,
        session_tag: Some(String::from("tmux:%3")),
        telemetry_is_local: true,
    };
    let r = resolve_session(&SessionFilter::Caller, &grouped, &observed);
    assert_eq!(r.status, ResolutionStatus::Resolved);
    assert_eq!(r.matched_by, Some(MatchRule::CallerEnvironment));
    assert_eq!(r.kind, Some(AttributionKind::Inferred));
    assert_eq!(r.confidence, Some(Confidence::Medium));
    let life = r.lifetime.expect("lifetime");
    assert_eq!(life.runs, 2);
    assert!(life.scoped_to_latest_run);
    assert_eq!(life.first_seen_ms, 1_008_000);
    assert_eq!(life.pids, vec![800]);
    assert!(r.caller.expect("caller").observed_in_latest_sample);

    // A caller missing from the process table is matched by tag alone, at lower confidence.
    let absent = CallerContext {
        pid: 4242,
        ..observed.clone()
    };
    let r = resolve_session(&SessionFilter::Caller, &grouped, &absent);
    assert_eq!(r.confidence, Some(Confidence::Low));

    // An explicit tag spans every run.
    let r = resolve_session(
        &SessionFilter::Tag(String::from("tmux:%3")),
        &grouped,
        &absent,
    );
    let life = r.lifetime.expect("lifetime");
    assert_eq!(
        (life.runs, life.sample_count, life.scoped_to_latest_run),
        (2, 9, false)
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
fn event_stream_sequences_dedupes_and_reports_changes() {
    let samples = demo(SimScenario::MlDataloader);
    let mut stream = EventStream::new("linux-ml", None);
    let mut events: Vec<EventEnvelope> = Vec::new();
    for sample in &samples {
        events.extend(stream.ingest(sample));
    }
    // Reconnect backfill repeats samples; nothing is emitted twice.
    for sample in &samples {
        assert_eq!(stream.ingest(sample).len(), 0);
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
    assert_eq!(
        stream.cursor().as_deref(),
        Some(format!("v1:{}:linux-ml", samples.last().expect("last").timestamp_ms).as_str())
    );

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
    let _ = scoped.ingest(&first);
    let changes = scoped.ingest(&second);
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
fn replay_resumes_after_cursor_and_flags_expired_cursors() {
    let samples = demo(SimScenario::AgentsMemory);
    let first_ms = samples.first().expect("first").timestamp_ms;
    let mid = samples.get(100).expect("mid").timestamp_ms;

    let mut fresh = EventStream::new("mbp-m4", None);
    let latest_only = fresh.replay(&samples, None, 1_000);
    assert_eq!(latest_only.len(), 1);

    let mut resumed = EventStream::new("mbp-m4", None);
    let cursor = EventCursor {
        host: String::from("mbp-m4"),
        sample_ms: mid,
    };
    let replayed = resumed.replay(&samples, Some(&cursor), 1_000);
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
    };
    let replayed = expired.replay(&samples, Some(&old), 1_000);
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
        .flat_map(|s| stream.ingest(s))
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
    let event = stream.ingest(samples.first().expect("sample")).remove(0);
    let json = serde_json::to_value(&event).expect("json");
    assert_eq!(field(&json, "schema"), "baro.events.v1");
    assert_eq!(field(&json, "kind"), "snapshot");
    assert_eq!(field(&json, "seq"), 1);
    assert!(field(field(&json, "data"), "workloads").is_array());
    let parsed: EventEnvelope = serde_json::from_value(json).expect("roundtrip");
    assert_eq!(parsed, event);
}

#[test]
fn capabilities_document_every_code_kind_and_schema() {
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
}
