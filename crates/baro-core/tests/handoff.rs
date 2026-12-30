#![forbid(unsafe_code)]

use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use baro_core::handoff::{
    DEBUG_REDACTED, DEBUG_STATE_SCHEMA_ID, DEBUG_STATE_SCHEMA_VERSION, DebugCursorMode,
    DebugCursorState, DebugGapState, DebugHandoffState, DebugHostEntry, DebugInterface,
    DebugSelectionState, DebugStateSnapshot, DebugWindowState, HandoffError, HandoffRequest,
    HandoffRouteKind, HistoryCursorTarget, MAX_HANDOFF_URI_BYTES, MAX_WINDOW_SECS, ShutdownPhase,
    ShutdownReason, evaluate_window_close_shutdown, find_matching_workload_id,
    format_handoff_missing_workload_notice, is_baro_uri_candidate, parse_handoff_uri,
    resolve_handoff_lens_index, resolve_history_cursor, sanitize_debug_host_label,
    sanitize_debug_lens_name, sanitize_debug_text, sanitize_debug_workload_id,
    sanitize_debug_workload_label, sanitize_debug_workload_marker, summarize_debug_streams,
    write_debug_state_file,
};
use baro_core::history::HistoryStore;
use baro_core::hosts::PeerStatus;
use baro_core::pairing::{GapReason, StaleGapMarker};
use baro_core::profiles::LensBook;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{AttentionBucket, Bytes, NonNegF32, Pid};
use baro_core::workloads::{ProcessEntry, StabilizedWorkload, WorkloadGroup};
use proptest::prelude::*;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct HandoffTempDir(PathBuf);

impl Drop for HandoffTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fresh_test_dir(tag: &str) -> std::io::Result<HandoffTempDir> {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "baro-core-handoff-{tag}-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(HandoffTempDir(dir))
}

#[test]
fn parses_valid_host_and_open_handoff_uris() -> Result<(), Box<dyn std::error::Error>> {
    let req = parse_handoff_uri("baro://host/linux-ml?lens=Compute&workload=oap:demo-1")?;
    assert_eq!(req.route, HandoffRouteKind::Host);
    assert_eq!(req.host.as_deref(), Some("linux-ml"));
    assert_eq!(req.lens.as_deref(), Some("Compute"));
    assert_eq!(req.workload.as_deref(), Some("oap:demo-1"));
    assert_eq!(req.from_ms, None);
    assert_eq!(req.to_ms, None);
    assert_eq!(req.window_secs, None);
    assert_eq!(parse_handoff_uri(&req.canonical_uri())?, req);

    let pair_req = parse_handoff_uri(
        "BARO://HOST/mbp-m4?from=1765320050000&to=1765320080000&lens=Development&workload=agents/core",
    )?;
    assert_eq!(pair_req.route, HandoffRouteKind::Host);
    assert_eq!(pair_req.host.as_deref(), Some("mbp-m4"));
    assert_eq!(pair_req.from_ms, Some(1_765_320_050_000));
    assert_eq!(pair_req.to_ms, Some(1_765_320_080_000));
    assert_eq!(pair_req.lens.as_deref(), Some("Development"));
    assert_eq!(pair_req.workload.as_deref(), Some("agents/core"));

    let open_req = parse_handoff_uri("baro://open?host=gpu_node-1&window=300&lens=Compute")?;
    assert_eq!(open_req.route, HandoffRouteKind::Open);
    assert_eq!(open_req.host.as_deref(), Some("gpu_node-1"));
    assert_eq!(open_req.window_secs, Some(300));
    assert_eq!(parse_handoff_uri(&open_req.canonical_uri())?, open_req);

    let minimal_open = parse_handoff_uri("baro://open?lens=Default")?;
    assert_eq!(minimal_open.route, HandoffRouteKind::Open);
    assert_eq!(minimal_open.host, None);
    assert_eq!(minimal_open.lens.as_deref(), Some("Default"));
    assert!(is_baro_uri_candidate("baro://host/linux-ml"));
    assert!(is_baro_uri_candidate("BARO://open?lens=Default"));
    assert!(!is_baro_uri_candidate("https://example.com"));
    Ok(())
}

#[test]
fn rejects_malformed_and_adversarial_handoff_uris() {
    let oversized = format!(
        "baro://host/linux-ml?workload={}",
        "a".repeat(MAX_HANDOFF_URI_BYTES)
    );
    let invalid_cases = [
        ("", "empty"),
        ("https://host/linux-ml", "wrong scheme"),
        ("ssh://user@linux-ml", "ssh scheme"),
        ("tcp://127.0.0.1:47621", "tcp scheme"),
        ("baro://", "empty authority"),
        ("baro://host", "missing alias"),
        ("baro://host/", "empty alias"),
        ("baro://host/linux-ml/", "trailing slash"),
        ("baro://host/linux-ml/extra", "extra path segment"),
        ("baro://host//linux-ml", "double slash"),
        ("baro://open/", "open trailing slash"),
        ("baro://open/etc/passwd", "open path"),
        ("baro://exec/rm", "unknown route"),
        ("baro://user@host/linux-ml", "userinfo"),
        ("baro://user:pass@host/linux-ml", "userinfo password"),
        ("baro://host:47621/linux-ml", "port"),
        ("baro://host/127.0.0.1", "raw ipv4"),
        ("baro://host/..", "dotdot alias"),
        ("baro://host/.", "dot alias"),
        ("baro://host/a..b", "embedded dotdot"),
        ("baro://host/%2e%2e", "encoded dotdot"),
        ("baro://host/a%2fb", "encoded slash"),
        ("baro://host/a%5cb", "encoded backslash"),
        ("baro://host/linux-ml\\evil", "raw backslash"),
        ("baro://host/linux-ml#frag", "fragment"),
        ("baro://host/linux-ml\r\n", "crlf"),
        ("baro://host/linux-ml\n", "lf"),
        ("baro://host/linux-ml\0", "nul"),
        ("baro://host/linux-ml\u{202E}", "bidi override"),
        ("baro://host/linux-ml?lens=Compute%0d%0a", "encoded crlf"),
        ("baro://host/linux-ml?", "empty query"),
        ("baro://host/linux-ml?lens", "missing equals"),
        ("baro://host/linux-ml?lens=", "empty value"),
        ("baro://host/linux-ml?=Compute", "empty key"),
        (
            "baro://host/linux-ml?lens=Compute&lens=Gaming",
            "duplicate lens",
        ),
        (
            "baro://host/linux-ml?host=other",
            "duplicate host with route",
        ),
        ("baro://host/linux-ml?cmd=shutdown", "command param"),
        (
            "baro://host/linux-ml?endpoint=tcp://10.0.0.1:47621",
            "endpoint param",
        ),
        ("baro://host/linux-ml?restart=1", "mutation param"),
        ("baro://host/linux-ml?from=0&to=100", "zero timestamp"),
        ("baro://host/linux-ml?from=200&to=200", "equal from to"),
        ("baro://host/linux-ml?from=300&to=200", "inverted from to"),
        (
            "baro://host/linux-ml?from=100&to=200&window=60",
            "conflicting window",
        ),
        ("baro://host/linux-ml?window=0", "zero window"),
        ("baro://host/linux-ml?window=999999", "oversized window"),
        (
            "baro://host/linux-ml?workload=tcp://10.0.0.1:1234",
            "uri in workload",
        ),
        (
            "baro://host/linux-ml?workload=../etc/passwd",
            "traversal in workload",
        ),
        (
            "baro://host/linux-ml?workload=/abs/path",
            "leading slash workload",
        ),
        ("baro://host/linux-ml?lens=../../etc", "traversal in lens"),
        ("baro://host/linux-ml?lens=%ZZ", "invalid percent"),
        (oversized.as_str(), "oversized uri"),
    ];

    for (raw, label) in invalid_cases {
        assert!(
            parse_handoff_uri(raw).is_err(),
            "expected rejection for `{label}` ({raw:?})"
        );
    }

    assert_eq!(
        parse_handoff_uri("baro://host/linux-ml?from=500&to=500"),
        Err(HandoffError::InvalidRange {
            from_ms: 500,
            to_ms: 500
        })
    );
    assert_eq!(
        parse_handoff_uri(&format!(
            "baro://host/linux-ml?window={}",
            MAX_WINDOW_SECS + 1
        )),
        Err(HandoffError::InvalidWindow {
            value: MAX_WINDOW_SECS + 1
        })
    );
}

#[test]
fn resolves_history_cursor_lenses_and_workload_markers() -> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(120);
    let cap = NonZeroUsize::new(120).ok_or("non-zero cap")?;
    let mut history = HistoryStore::new(cap);
    for frame in frames {
        history.push(frame);
    }

    let first_ts = history.get(20).ok_or("frame 20")?.timestamp_ms;
    let second_ts = history.get(80).ok_or("frame 80")?.timestamp_ms;
    let pair_uri = format!("baro://host/linux-ml?from={first_ts}&to={second_ts}");
    let pair_req = parse_handoff_uri(&pair_uri)?;
    assert_eq!(
        resolve_history_cursor(&history, &pair_req),
        HistoryCursorTarget::Pair {
            baseline_index: 20,
            baseline_ms: first_ts,
            target_index: 80,
            target_ms: second_ts,
        }
    );

    let win_req = parse_handoff_uri("baro://host/linux-ml?window=30")?;
    assert!(matches!(
        resolve_history_cursor(&history, &win_req),
        HistoryCursorTarget::Pair {
            baseline_index: 89,
            target_index: 119,
            ..
        }
    ));

    // Expired explicit `from`/`to` timestamps must never silently snap to unrelated retained frames.
    let expired_pair = parse_handoff_uri("baro://host/linux-ml?from=1000&to=2000")?;
    assert_eq!(
        resolve_history_cursor(&history, &expired_pair),
        HistoryCursorTarget::Unavailable {
            missing_timestamp_ms: 1_000,
        }
    );
    let missing_to = parse_handoff_uri(&format!(
        "baro://host/linux-ml?from={first_ts}&to=9999999999999"
    ))?;
    assert_eq!(
        resolve_history_cursor(&history, &missing_to),
        HistoryCursorTarget::Unavailable {
            missing_timestamp_ms: 9_999_999_999_999,
        }
    );
    let expired_single = parse_handoff_uri("baro://host/linux-ml?from=1000")?;
    assert_eq!(
        resolve_history_cursor(&history, &expired_single),
        HistoryCursorTarget::Unavailable {
            missing_timestamp_ms: 1_000,
        }
    );

    let book = LensBook::default();
    assert!(resolve_handoff_lens_index(&book, "Compute").is_some());
    assert!(resolve_handoff_lens_index(&book, "ml").is_some());
    assert!(resolve_handoff_lens_index(&book, "Development").is_some());
    assert!(resolve_handoff_lens_index(&book, "nonexistent-lens").is_none());

    let workloads = vec![StabilizedWorkload {
        group: WorkloadGroup {
            id: String::from("session:baro:oap:run-42"),
            label: String::from("python3"),
            directory: String::from("~/work/eval"),
            session_tag: Some(String::from("baro:oap:run-42")),
            proc_count: 1,
            cpu_pct: NonNegF32::new(42.0),
            rss: Bytes(1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
            members: vec![ProcessEntry {
                pid: Pid::ONE,
                name: Arc::from("python3"),
                cmdline: Arc::from("python3 eval.py"),
                cwd: None,
                cpu_pct: NonNegF32::new(42.0),
                rss: Bytes(1024),
            }],
        },
        bucket: AttentionBucket::Active,
    }];
    assert_eq!(
        find_matching_workload_id(&workloads, "oap:run-42"),
        Some("session:baro:oap:run-42")
    );
    assert_eq!(find_matching_workload_id(&workloads, "oap:missing"), None);
    Ok(())
}

#[test]
fn shutdown_policy_distinguishes_tray_keep_alive_from_clean_detach() {
    assert_eq!(
        sanitize_debug_host_label("tcp://10.0.0.1:47621"),
        "endpoint"
    );
    assert_eq!(sanitize_debug_host_label("127.0.0.1"), "endpoint");
    assert_eq!(sanitize_debug_host_label("/tmp/barod.sock"), "endpoint");
    assert_eq!(sanitize_debug_host_label("linux-ml"), "linux-ml");
    assert_eq!(
        sanitize_debug_text("pair-invite/1:secret-token", 64),
        "[redacted]"
    );

    let streams = summarize_debug_streams(
        [
            &PeerStatus::Local,
            &PeerStatus::Connected {
                transport: String::from("pair"),
                rtt_ms: Some(12),
            },
        ],
        false,
        false,
        false,
    );
    assert_eq!(streams.total, 2);
    assert_eq!(streams.local, 1);
    assert_eq!(streams.remote, 1);
    assert_eq!(streams.connected, 2);
    assert!(!streams.detached);

    let tray_close = evaluate_window_close_shutdown(true, &streams, ShutdownReason::WindowClose);
    assert_eq!(tray_close.phase, ShutdownPhase::KeptAliveInTray);
    assert!(tray_close.kept_alive_in_tray);
    assert_eq!(tray_close.remaining_streams, 2);

    let full_quit = evaluate_window_close_shutdown(false, &streams, ShutdownReason::WindowClose);
    assert_eq!(full_quit.phase, ShutdownPhase::Detached);
    assert!(!full_quit.kept_alive_in_tray);
    assert_eq!(full_quit.remaining_streams, 0);
    assert!(full_quit.notice.is_some());
}

#[test]
fn debug_state_validates_redaction_and_writes_atomically() -> Result<(), Box<dyn std::error::Error>>
{
    let streams = summarize_debug_streams(
        [&PeerStatus::Connected {
            transport: String::from("pair"),
            rtt_ms: Some(12),
        }],
        false,
        false,
        false,
    );
    let full_quit = evaluate_window_close_shutdown(false, &streams, ShutdownReason::WindowClose);

    let snapshot = DebugStateSnapshot {
        schema: String::from(DEBUG_STATE_SCHEMA_ID),
        schema_version: DEBUG_STATE_SCHEMA_VERSION,
        interface: DebugInterface::Gui,
        window: Some(DebugWindowState {
            width: 1120.0,
            height: 700.0,
            scale_factor: Some(1.0),
            focused: true,
            visible: true,
            rail_collapsed: false,
        }),
        active_host: Some(String::from("linux-ml")),
        hosts: vec![DebugHostEntry {
            index: 0,
            label: String::from("linux-ml"),
            active: true,
            status: String::from("connected"),
            transport: Some(String::from("pair")),
            health: String::from("Healthy"),
            frame_count: 120,
        }],
        active_lens: String::from("Compute"),
        requested_lens: String::from("Compute"),
        selection: DebugSelectionState {
            workload_id: Some(String::from("session:baro:oap:demo-1")),
            workload_label: Some(String::from("train_eval.py")),
            workload_marker: Some(String::from("oap:demo-1")),
            filter_active: false,
            filter_len: 0,
            inspector_open: false,
        },
        cursor: DebugCursorState {
            mode: DebugCursorMode::Live,
            active_timestamp_ms: Some(1_765_320_119_000),
            active_index: Some(119),
            history_len: 120,
            pinned_pair: None,
        },
        gaps: DebugGapState::from_markers(&[StaleGapMarker {
            from_ts_ms: 1_000,
            to_ts_ms: 6_000,
            reason: GapReason::Disconnect,
        }]),
        offline_mode: false,
        modal: None,
        active_streams: streams,
        handoff: Some(DebugHandoffState::from_request(
            &parse_handoff_uri("baro://host/linux-ml?lens=Compute&workload=oap:demo-1")?,
            true,
            None,
        )),
        shutdown: Some(full_quit),
    };

    let dir = fresh_test_dir("write")?;
    let dest = dir.0.join("debug-state.json");
    let written = write_debug_state_file(&dest, &snapshot)?;
    assert!(written > 50);
    let raw = fs::read_to_string(&dest)?;
    let decoded = DebugStateSnapshot::from_json_str(&raw)?;
    assert_eq!(decoded, snapshot);

    let mut leaking = snapshot;
    leaking.active_host = Some(String::from("tcp://10.0.0.8:47621"));
    assert!(leaking.validate().is_err());

    Ok(())
}

fn minimal_debug_snapshot() -> DebugStateSnapshot {
    DebugStateSnapshot {
        schema: String::from(DEBUG_STATE_SCHEMA_ID),
        schema_version: DEBUG_STATE_SCHEMA_VERSION,
        interface: DebugInterface::Gui,
        window: None,
        active_host: Some(String::from("linux-ml")),
        hosts: vec![],
        active_lens: String::from("Compute"),
        requested_lens: String::from("Compute"),
        selection: DebugSelectionState::default(),
        cursor: DebugCursorState::default(),
        gaps: DebugGapState::default(),
        offline_mode: false,
        modal: None,
        active_streams: summarize_debug_streams([], false, false, false),
        handoff: None,
        shutdown: None,
    }
}

#[test]
fn debug_state_allowlist_redacts_paths_credentials_and_userinfo() {
    let base = minimal_debug_snapshot();
    for sensitive in [
        "/custom/secret/path",
        "token=abc123",
        "alice@secret.internal",
    ] {
        assert_eq!(sanitize_debug_host_label(sensitive), "endpoint");
        assert_eq!(sanitize_debug_lens_name(sensitive), DEBUG_REDACTED);
        assert_eq!(sanitize_debug_workload_marker(sensitive), DEBUG_REDACTED);
        assert_eq!(sanitize_debug_workload_id(sensitive), DEBUG_REDACTED);
        assert_eq!(
            sanitize_debug_workload_label(sensitive, Some("session:opaque-private-tag")),
            DEBUG_REDACTED
        );
        assert_eq!(sanitize_debug_text(sensitive, 128), DEBUG_REDACTED);

        let mut bad_lens = base.clone();
        bad_lens.active_lens = sensitive.to_owned();
        assert!(bad_lens.validate().is_err(), "active_lens: {sensitive}");

        let mut bad_wid = base.clone();
        bad_wid.selection.workload_id = Some(sensitive.to_owned());
        assert!(bad_wid.validate().is_err(), "workload_id: {sensitive}");

        let mut bad_handoff = base.clone();
        bad_handoff.handoff = Some(DebugHandoffState {
            route: HandoffRouteKind::Host,
            requested_host: Some(sensitive.to_owned()),
            requested_lens: None,
            requested_workload: None,
            from_ms: None,
            to_ms: None,
            window_secs: None,
            applied: false,
            notice: None,
        });
        assert!(bad_handoff.validate().is_err(), "handoff: {sensitive}");
    }
}

#[test]
fn debug_state_allowlist_redacts_opaque_sessions_and_raw_handoff_fields() {
    let opaque_session = "session:opaque-private-tag";
    assert_eq!(sanitize_debug_host_label(opaque_session), "endpoint");
    assert_eq!(sanitize_debug_lens_name(opaque_session), DEBUG_REDACTED);
    assert_eq!(
        sanitize_debug_workload_marker(opaque_session),
        DEBUG_REDACTED
    );
    assert_eq!(sanitize_debug_workload_id(opaque_session), DEBUG_REDACTED);

    let mut bad_session = minimal_debug_snapshot();
    bad_session.selection.workload_id = Some(opaque_session.to_owned());
    assert!(bad_session.validate().is_err());

    assert_eq!(
        sanitize_debug_workload_label("plain-looking-name", Some("session:opaque-123")),
        DEBUG_REDACTED
    );
    assert_eq!(
        sanitize_debug_workload_label(
            "train_eval.py \u{00B7} Vision-ft",
            Some("tree:1010:train_eval.py")
        ),
        "train_eval.py \u{00B7} Vision-ft"
    );

    let raw_req = HandoffRequest {
        route: HandoffRouteKind::Host,
        host: Some(String::from("alice@secret.internal")),
        from_ms: None,
        to_ms: None,
        window_secs: None,
        lens: Some(String::from("token=abc123")),
        workload: Some(String::from("custom/secret/path")),
    };
    let sanitized_handoff = DebugHandoffState::from_request(
        &raw_req,
        false,
        Some(String::from("failed at /custom/secret/path")),
    );
    assert_eq!(
        sanitized_handoff.requested_host.as_deref(),
        Some("endpoint")
    );
    assert_eq!(
        sanitized_handoff.requested_lens.as_deref(),
        Some(DEBUG_REDACTED)
    );
    assert_eq!(
        sanitized_handoff.requested_workload.as_deref(),
        Some(DEBUG_REDACTED)
    );
    assert_eq!(sanitized_handoff.notice.as_deref(), Some(DEBUG_REDACTED));
}

#[test]
fn debug_state_redacts_multi_colon_opaque_tags_and_ip_port_markers() {
    for blocked in [
        "rex:block:1234",
        "10.1.2.3:47621",
        "10.1.2.3",
        "oap:10.1.2.3",
    ] {
        assert_eq!(sanitize_debug_workload_marker(blocked), DEBUG_REDACTED);
        let notice = format_handoff_missing_workload_notice(blocked);
        assert!(
            !notice.contains(blocked),
            "notice leaked {blocked}: {notice}"
        );
        assert!(notice.contains(DEBUG_REDACTED));

        let mut bad_marker = minimal_debug_snapshot();
        bad_marker.selection.workload_marker = Some(blocked.to_owned());
        assert!(
            bad_marker.validate().is_err(),
            "marker must reject {blocked}"
        );

        let mut bad_notice = minimal_debug_snapshot();
        bad_notice.handoff = Some(DebugHandoffState {
            route: HandoffRouteKind::Host,
            requested_host: Some(String::from("linux-ml")),
            requested_lens: None,
            requested_workload: None,
            from_ms: None,
            to_ms: None,
            window_secs: None,
            applied: true,
            notice: Some(format!("Workload marker `{blocked}` not active")),
        });
        assert!(
            bad_notice.validate().is_err(),
            "notice must reject {blocked}"
        );
    }
    for allowed in ["baro:build-1", "oap:run-42", "cargo"] {
        assert_eq!(sanitize_debug_workload_marker(allowed), allowed);
        let notice = format_handoff_missing_workload_notice(allowed);
        assert!(notice.contains(allowed), "valid marker missing: {notice}");
    }
}

proptest! {
    #[test]
    fn canonical_handoff_uri_round_trips(
        alias in "[a-zA-Z][a-zA-Z0-9_-]{0,15}",
        from_ms in 1_000_u64..1_000_000_u64,
        delta_ms in 1_u64..500_000_u64,
        lens in "[a-zA-Z][a-zA-Z0-9_-]{0,15}",
        workload in "oap:[a-zA-Z0-9_-]{1,20}"
    ) {
        let req = HandoffRequest {
            route: HandoffRouteKind::Host,
            host: Some(alias),
            from_ms: Some(from_ms),
            to_ms: Some(from_ms + delta_ms),
            window_secs: None,
            lens: Some(lens),
            workload: Some(workload),
        };
        let encoded = req.canonical_uri();
        let reparsed = parse_handoff_uri(&encoded);
        prop_assert_eq!(reparsed, Ok(req));
    }

    #[test]
    fn parser_never_panics_on_arbitrary_input(raw in ".{0,256}") {
        let _ = parse_handoff_uri(&raw);
    }
}
