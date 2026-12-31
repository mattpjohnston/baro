// REASON(2026-12-31): Integration tests assert JSON-RPC MCP contracts and security invariants directly.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::io::Cursor;
use std::sync::Arc;

use baro_core::diagnostics::{DemoDiagnosticsScenario, TargetKind, demo_report_with_max_logs};
use baro_core::explain::{ExplainSourceKind, build_explain_report};
use baro_core::mcp::{
    AuthorizedGrant, ERR_INVALID_PARAMS, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, ERR_PARSE,
    ERR_SCOPE_DENIED, ERR_UNAUTHORIZED, MAX_MCP_REQUEST_BYTES, MCP_CGROUP_TOP_SCHEMA,
    MCP_DIAGNOSE_SCHEMA, MCP_HARDWARE_SIZING_SCHEMA, MCP_HISTORY_SUMMARY_SCHEMA, McpAuthError,
    McpBackend, McpCgroupTopParams, McpCgroupTopPayload, McpDiagnoseParams, McpDiagnosePayload,
    McpGrantStore, McpHardwareSizingParams, McpHardwareSizingPayload, McpHistorySummaryParams,
    McpHistorySummaryPayload, McpHostCapabilities, McpTool, build_live_cgroup_top,
    build_live_history_summary, build_rollup_history_summary, handle_mcp_line, redact_cgroup_path,
    redact_explain_report_for_mcp, redact_sizing_report_for_mcp, serve_mcp_stdio, sha256_hex,
};
use baro_core::network::{Direction, InterfaceInterval, InterfaceKind, NetworkEvidence};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::sizing::{RollupEvent, SizingWindow, demo_sizing_report};
use baro_core::types::{
    Bytes, CgroupSample, HealthState, NonNegF32, Percent, PsiMetric, SystemSnapshot,
};
use serde_json::{Value, json};

struct TestBackend {
    store: McpGrantStore,
    token: Option<String>,
    now_ms: u64,
    demo_frames: Vec<SystemSnapshot>,
}

impl TestBackend {
    fn new(store: McpGrantStore, token: Option<&str>, now_ms: u64) -> Self {
        let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
        let mut frames = sim.preseed_history(120);
        if let Some(last) = frames.last_mut() {
            last.cgroups.push(CgroupSample {
                path: Arc::from(
                    "/user.slice/user-1000.slice/session-42.scope/pod6f1b0c1e_1111_2222_3333_444444444444/job-token=sk-secret999.service",
                ),
                cpu_pct: NonNegF32::new(55.0),
                cpu_throttled_pct: Some(NonNegF32::new(10.0)),
                memory_current: Bytes(4 * 1_073_741_824),
                memory_peak: Some(Bytes(5 * 1_073_741_824)),
                memory_psi: Some(PsiMetric::new(Percent::new(3.0), Percent::new(0.5))),
                io_read_bytes_per_sec: 16 * 1_048_576,
                io_write_bytes_per_sec: 8 * 1_048_576,
                oom_kills_delta: 0,
                memory_high_events_delta: 0,
                memory_max_events_delta: 0,
                is_leaf: true,
            });
        }
        Self {
            store,
            token: token.map(str::to_owned),
            now_ms,
            demo_frames: frames,
        }
    }
}

impl McpBackend for TestBackend {
    fn now_ms(&self) -> u64 {
        self.now_ms
    }

    fn authorize(&self) -> Result<AuthorizedGrant, McpAuthError> {
        self.store.authorize(self.token.as_deref(), self.now_ms)
    }

    fn host_capabilities(&self) -> McpHostCapabilities {
        McpHostCapabilities {
            demo_mode: true,
            daemon_reachable: true,
            rollup_db_available: true,
            cgroup_v2_available: true,
        }
    }

    fn diagnose(&self, params: &McpDiagnoseParams) -> Result<McpDiagnosePayload, String> {
        let max_logs = params.resolved_max_logs()?;
        let snap = self.demo_frames.last().expect("frame");
        let diagnostics = demo_report_with_max_logs(
            DemoDiagnosticsScenario::Healthy,
            "local",
            TargetKind::Local,
            snap,
            max_logs,
        );
        let explain = redact_explain_report_for_mcp(build_explain_report(
            snap,
            ExplainSourceKind::DemoSimulation,
            snap.timestamp_ms,
        ));
        Ok(McpDiagnosePayload {
            schema: String::from(MCP_DIAGNOSE_SCHEMA),
            read_only: true,
            redacted: true,
            diagnostics,
            unknowns: explain.verdict.unknowns.clone(),
            explain: Some(explain),
        })
    }

    fn history_summary(
        &self,
        params: &McpHistorySummaryParams,
    ) -> Result<McpHistorySummaryPayload, String> {
        let (_, from_ms, to_ms) = params.resolve_bounds(self.now_ms)?;
        let max_events = params.resolved_max_events();
        if params.window.is_none() && params.from_ms.is_none()
            || params.window == Some(baro_core::mcp::McpHistoryWindow::Min15)
        {
            let end = self.demo_frames.last().expect("frame").timestamp_ms;
            let start = end.saturating_sub(900_000);
            return Ok(build_live_history_summary(
                &self.demo_frames,
                start,
                end,
                end,
                params.cgroup.as_deref(),
                max_events,
                true,
            ));
        }
        let report = demo_sizing_report(
            SimScenario::MlDataloader,
            SizingWindow::Custom { from_ms, to_ms },
            params.cgroup.as_deref(),
        );
        Ok(build_rollup_history_summary(
            report,
            self.now_ms,
            max_events,
            true,
        ))
    }

    fn hardware_sizing(
        &self,
        params: &McpHardwareSizingParams,
    ) -> Result<McpHardwareSizingPayload, String> {
        let win = params.resolve_window()?;
        let report = redact_sizing_report_for_mcp(demo_sizing_report(
            SimScenario::MlDataloader,
            win,
            params.cgroup.as_deref(),
        ));
        Ok(McpHardwareSizingPayload {
            schema: String::from(MCP_HARDWARE_SIZING_SCHEMA),
            read_only: true,
            redacted: true,
            source: String::from("demo_simulation"),
            observed_at_ms: self.now_ms,
            sizing: report,
        })
    }

    fn cgroup_top(&self, params: &McpCgroupTopParams) -> Result<McpCgroupTopPayload, String> {
        params.validate()?;
        Ok(build_live_cgroup_top(
            self.demo_frames.last(),
            self.now_ms,
            params.sort.unwrap_or_default(),
            params.resolved_limit(),
            params.cgroup.as_deref(),
            true,
        ))
    }
}

fn call(backend: &dyn McpBackend, req: &Value) -> Value {
    let raw = serde_json::to_string(req).expect("encode");
    let resp = handle_mcp_line(&raw, backend).expect("expected response");
    serde_json::from_str(&resp).expect("decode")
}

#[test]
fn sha256_matches_nist_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn grant_lifecycle_authorizes_scopes_expires_and_revokes() {
    let now = 1_780_000_000_000_u64;
    let mut store = McpGrantStore::default();
    let (summary, token) = store
        .add_grant_from_entropy(
            String::from("mcp-00000001"),
            "agent-one",
            vec![McpTool::Diagnose, McpTool::CgroupTop],
            [1_u8; 16],
            [2_u8; 32],
            now,
            Some(120),
        )
        .expect("create grant");
    assert_eq!(
        summary.tools,
        vec![McpTool::CgroupTop, McpTool::Diagnose]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    );
    let persisted = serde_json::to_string(&store).expect("serialize");
    assert!(!persisted.contains(&token), "raw token must never persist");

    assert_eq!(store.authorize(None, now), Err(McpAuthError::MissingToken));
    assert_eq!(
        store.authorize(Some("bmcp_wrong"), now),
        Err(McpAuthError::InvalidToken)
    );
    assert!(store.authorize(Some(&token), now).is_ok());
    assert_eq!(
        store.authorize(Some(&token), now + 120_000),
        Err(McpAuthError::Expired {
            grant_id: String::from("mcp-00000001")
        })
    );
    let _ = store.revoke("mcp-00000001", now + 5_000).expect("revoke");
    assert_eq!(
        store.authorize(Some(&token), now + 5_000),
        Err(McpAuthError::Revoked {
            grant_id: String::from("mcp-00000001")
        })
    );
}

#[test]
fn initialize_advertises_capabilities_and_denies_unauthorized_calls() {
    let now = 1_780_000_000_000_u64;
    let mut store = McpGrantStore::default();
    let (_, token) = store
        .add_grant_from_entropy(
            String::from("mcp-scope001"),
            "scoped",
            vec![McpTool::Diagnose, McpTool::CgroupTop],
            [3_u8; 16],
            [4_u8; 32],
            now,
            None,
        )
        .expect("grant");

    let unauth = TestBackend::new(store.clone(), None, now);
    let init_unauth = call(
        &unauth,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
    );
    assert_eq!(init_unauth["result"]["protocolVersion"], "2025-06-18");
    assert!(init_unauth["result"]["capabilities"].get("tools").is_none());
    assert!(
        init_unauth["result"]["capabilities"]["experimental"]["baro"]
            .get("host")
            .is_none()
    );
    let reason = init_unauth["result"]["capabilities"]["experimental"]["baro"]["denialReason"]
        .as_str()
        .expect("denialReason");
    assert!(reason.contains("BARO_MCP_TOKEN"), "got {reason}");
    assert!(reason.contains("--token-file"), "got {reason}");
    assert!(!reason.contains("[redacted]"), "got {reason}");
    assert_eq!(
        init_unauth["result"]["capabilities"]["experimental"]["baro"]["authorized"],
        false
    );
    assert_eq!(
        call(
            &unauth,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})
        )["error"]["code"],
        ERR_UNAUTHORIZED
    );
    assert_eq!(
        call(
            &unauth,
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"baro.diagnose","arguments":{}}})
        )["error"]["code"],
        ERR_UNAUTHORIZED
    );

    let auth = TestBackend::new(store, Some(&token), now);
    let init = call(
        &auth,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
    );
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        false
    );
    assert_eq!(
        init["result"]["capabilities"]["experimental"]["baro"]["authorized"],
        true
    );
    let list = call(
        &auth,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    );
    let tools = list["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 2);
    for t in tools {
        assert_eq!(t["annotations"]["readOnlyHint"], true);
        assert_eq!(t["annotations"]["destructiveHint"], false);
        assert_eq!(t["annotations"]["openWorldHint"], false);
        assert_eq!(t["inputSchema"]["additionalProperties"], false);
    }
}

fn assert_rejected_tools_and_params(auth: &TestBackend) {
    assert_eq!(
        call(
            auth,
            &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"baro.hardware_sizing","arguments":{}}})
        )["error"]["code"],
        ERR_SCOPE_DENIED
    );
    for banned in [
        "shell.exec",
        "baro.kill",
        "baro.set_config",
        "baro.mcp.grant",
    ] {
        assert_eq!(
            call(
                auth,
                &json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":banned,"arguments":{}}})
            )["error"]["code"],
            ERR_METHOD_NOT_FOUND
        );
    }

    for bad_args in [
        json!({"host":"other-box"}),
        json!({"socket":"/tmp/evil.sock"}),
        json!({"cmd":"id"}),
        json!({"max_logs":0}),
        json!({"max_logs":999}),
    ] {
        assert_eq!(
            call(
                auth,
                &json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"baro.diagnose","arguments":bad_args}})
            )["error"]["code"],
            ERR_INVALID_PARAMS
        );
    }
}

#[test]
fn tools_call_enforces_scope_allowlist_validation_and_mid_session_revocation() {
    let now = 1_780_000_000_000_u64;
    let mut store = McpGrantStore::default();
    let (_, token) = store
        .add_grant_from_entropy(
            String::from("mcp-scope001"),
            "scoped",
            vec![McpTool::Diagnose, McpTool::CgroupTop],
            [3_u8; 16],
            [4_u8; 32],
            now,
            None,
        )
        .expect("grant");
    let mut auth = TestBackend::new(store, Some(&token), now);

    let diag = call(
        &auth,
        &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"baro.diagnose","arguments":{"max_logs":4}}}),
    );
    assert_eq!(
        diag["result"]["structuredContent"]["schema"],
        MCP_DIAGNOSE_SCHEMA
    );
    let cg = call(
        &auth,
        &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"baro.cgroup_top","arguments":{"sort":"memory","limit":5}}}),
    );
    assert_eq!(
        cg["result"]["structuredContent"]["schema"],
        MCP_CGROUP_TOP_SCHEMA
    );
    let cg_json = serde_json::to_string(&cg).expect("json");
    for secret in ["sk-secret999", "user-1000", "session-42", "pod6f1b0c1e"] {
        assert!(!cg_json.contains(secret), "leaked {secret}: {cg_json}");
    }

    assert_rejected_tools_and_params(&auth);

    assert_eq!(
        call(&auth, &json!({"jsonrpc":"2.0","id":8,"method":"ping"}))["result"],
        json!({})
    );
    assert!(
        handle_mcp_line(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            &auth
        )
        .is_none()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&handle_mcp_line("not json", &auth).expect("parse err"))
            .expect("json")["error"]["code"],
        ERR_PARSE
    );
    assert_eq!(
        serde_json::from_str::<Value>(&handle_mcp_line("[]", &auth).expect("batch err"))
            .expect("json")["error"]["code"],
        ERR_INVALID_REQUEST
    );

    let _ = auth
        .store
        .revoke("mcp-scope001", now + 1_000)
        .expect("revoke");
    assert_eq!(
        call(
            &auth,
            &json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"baro.diagnose","arguments":{}}})
        )["error"]["code"],
        ERR_UNAUTHORIZED
    );
}

#[test]
fn stdio_loop_rejects_lines_over_64_kib_and_serves_subsequent_line() {
    let now = 1_780_000_000_000_u64;
    let mut store = McpGrantStore::default();
    let (_, token) = store
        .add_grant_from_entropy(
            String::from("mcp-bigline"),
            "big",
            vec![McpTool::HistorySummary],
            [5_u8; 16],
            [6_u8; 32],
            now,
            None,
        )
        .expect("grant");
    let backend = TestBackend::new(store, Some(&token), now);

    let mut input = vec![b'x'; MAX_MCP_REQUEST_BYTES + 128];
    input.push(b'\n');
    input.extend_from_slice(br#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"baro.history_summary","arguments":{"window":"15m"}}}"#);
    input.push(b'\n');

    let mut reader = Cursor::new(input);
    let mut out = Vec::new();
    serve_mcp_stdio(&mut reader, &mut out, &backend).expect("stdio ok");
    let text = String::from_utf8(out).expect("utf8");
    let mut lines = text.lines();
    let first: Value = serde_json::from_str(lines.next().expect("line 1")).expect("json");
    assert_eq!(first["error"]["code"], ERR_INVALID_REQUEST);
    let second: Value = serde_json::from_str(lines.next().expect("line 2")).expect("json");
    assert_eq!(second["id"], 42);
    assert_eq!(
        second["result"]["structuredContent"]["schema"],
        MCP_HISTORY_SUMMARY_SCHEMA
    );
}

#[test]
fn redaction_strips_secrets_pod_uids_sessions_mac_nics_and_ansi() {
    let path = redact_cgroup_path(
        "\x1b[31m/user.slice/user-1000.slice/session-12.scope/pod6f1b0c1e_1111_2222_3333_444444444444/ghp_secretTokenValue/0123456789abcdef\x1b[0m",
    );
    for needle in [
        "user-1000",
        "session-12",
        "pod6f1b0c1e",
        "ghp_secretTokenValue",
        "0123456789abcdef",
        "\x1b",
    ] {
        assert!(!path.contains(needle), "leaked {needle} in {path}");
    }
    assert!(path.contains("user-[uid].slice"));
    assert!(path.contains("session-[id].scope"));
    assert!(path.contains("pod-[uid]"));

    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut snap = sim.preseed_history(120).pop().expect("snap");
    snap.network.drops_per_sec = 50;
    snap.network.evidence = Some(NetworkEvidence {
        interval: InterfaceInterval {
            interface: String::from("enx001122334455"),
            kind: InterfaceKind::Ethernet,
            direction: Direction::Receive,
            packets: 1_000,
            drops: 50,
            errors: 0,
        },
        interval_ms: 1_000,
        age_ms: 0,
        sustained_ms: 3_000,
        health: HealthState::Pressured,
        recovering: false,
    });
    let explained = redact_explain_report_for_mcp(build_explain_report(
        &snap,
        ExplainSourceKind::DemoSimulation,
        snap.timestamp_ms,
    ));
    let explained_json = serde_json::to_string(&explained).expect("json");
    assert!(!explained_json.contains("enx001122334455"));

    let mut sizing = demo_sizing_report(
        SimScenario::MlDataloader,
        SizingWindow::Days7,
        Some("/user.slice/user-1000.slice"),
    );
    sizing.events.push(RollupEvent {
        ts_ms: snap.timestamp_ms,
        kind: String::from("oom_kill"),
        severity: String::from("stalled"),
        cgroup_path: Some(String::from("/user.slice/user-1000.slice/session-99.scope")),
        detail: String::from("token=secret123 killed process"),
    });
    let sizing_redacted = redact_sizing_report_for_mcp(sizing);
    let sizing_json = serde_json::to_string(&sizing_redacted).expect("json");
    for needle in ["user-1000", "session-99", "secret123"] {
        assert!(
            !sizing_json.contains(needle),
            "leaked {needle} in {sizing_json}"
        );
    }
}

#[test]
fn diagnose_history_redacts_bare_cgroup_names_preserves_rules_and_blocks_live_oracle() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::AgentsMemory);
    let mut frames = sim.preseed_history(60);
    if let Some(last) = frames.last_mut() {
        last.memory.oom_kills_delta = Some(2);
        last.cgroups.push(CgroupSample {
            path: Arc::from("/user.slice/user-1000.slice/session-3.scope"),
            cpu_pct: NonNegF32::new(72.0),
            cpu_throttled_pct: Some(NonNegF32::new(25.0)),
            memory_current: Bytes(8 * 1_073_741_824),
            memory_peak: Some(Bytes(10 * 1_073_741_824)),
            memory_psi: Some(PsiMetric::new(Percent::new(22.0), Percent::new(12.0))),
            io_read_bytes_per_sec: 4 * 1_048_576,
            io_write_bytes_per_sec: 2 * 1_048_576,
            oom_kills_delta: 2,
            memory_high_events_delta: 0,
            memory_max_events_delta: 0,
            is_leaf: true,
        });
        last.cgroups.push(CgroupSample {
            path: Arc::from("/workloads.slice/api-secret-worker.service"),
            cpu_pct: NonNegF32::new(12.0),
            cpu_throttled_pct: None,
            memory_current: Bytes(2 * 1_073_741_824),
            memory_peak: None,
            memory_psi: None,
            io_read_bytes_per_sec: 0,
            io_write_bytes_per_sec: 0,
            oom_kills_delta: 1,
            memory_high_events_delta: 0,
            memory_max_events_delta: 0,
            is_leaf: true,
        });
    }
    let last = frames.last().expect("last frame");
    let explained = redact_explain_report_for_mcp(build_explain_report(
        last,
        ExplainSourceKind::DemoSimulation,
        last.timestamp_ms,
    ));
    let explained_json = serde_json::to_string(&explained).expect("json");
    for needle in ["session-3", "user-1000", "api-secret-worker"] {
        assert!(
            !explained_json.contains(needle),
            "leaked {needle} in {explained_json}"
        );
    }
    assert!(
        explained
            .verdict
            .matched_rules
            .iter()
            .any(|r| r.contains('=') && !r.contains("[redacted]")),
        "expected preserved metric rule, got {:?}",
        explained.verdict.matched_rules
    );

    let hist = build_live_history_summary(
        &frames,
        last.timestamp_ms.saturating_sub(900_000),
        last.timestamp_ms,
        last.timestamp_ms,
        None,
        20,
        true,
    );
    let hist_json = serde_json::to_string(&hist).expect("json");
    for needle in ["session-3", "user-1000", "api-secret-worker"] {
        assert!(
            !hist_json.contains(needle),
            "leaked {needle} in {hist_json}"
        );
    }

    for raw_probe in ["session-3", "api-secret-worker", "user-1000"] {
        let probed = build_live_cgroup_top(
            Some(last),
            last.timestamp_ms,
            baro_core::mcp::McpCgroupSort::Cpu,
            10,
            Some(raw_probe),
            true,
        );
        assert_eq!(probed.total_matching, 0, "live oracle leaked {raw_probe}");
    }
    let redacted_hit = build_live_cgroup_top(
        Some(last),
        last.timestamp_ms,
        baro_core::mcp::McpCgroupSort::Cpu,
        10,
        Some("session-[id].scope"),
        true,
    );
    assert_eq!(redacted_hit.total_matching, 1);
}

#[test]
fn live_cgroup_top_memory_sort_ranks_by_current_not_lifetime_peak() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::AgentsMemory);
    let mut snap = sim.preseed_history(1).pop().expect("snap");
    let gib = 1_073_741_824_u64;
    let mib = 1_048_576_u64;
    snap.cgroups = vec![
        CgroupSample {
            path: Arc::from("/workloads.slice/old-peak.service"),
            cpu_pct: NonNegF32::new(1.0),
            cpu_throttled_pct: None,
            memory_current: Bytes(100 * mib),
            memory_peak: Some(Bytes(10 * gib)),
            memory_psi: None,
            io_read_bytes_per_sec: 0,
            io_write_bytes_per_sec: 0,
            oom_kills_delta: 0,
            memory_high_events_delta: 0,
            memory_max_events_delta: 0,
            is_leaf: true,
        },
        CgroupSample {
            path: Arc::from("/workloads.slice/active-mem.service"),
            cpu_pct: NonNegF32::new(1.0),
            cpu_throttled_pct: None,
            memory_current: Bytes(8 * gib),
            memory_peak: Some(Bytes(8 * gib)),
            memory_psi: None,
            io_read_bytes_per_sec: 0,
            io_write_bytes_per_sec: 0,
            oom_kills_delta: 0,
            memory_high_events_delta: 0,
            memory_max_events_delta: 0,
            is_leaf: true,
        },
    ];
    let top = build_live_cgroup_top(
        Some(&snap),
        snap.timestamp_ms,
        baro_core::mcp::McpCgroupSort::Memory,
        1,
        None,
        true,
    );
    assert_eq!(top.cgroups.len(), 1);
    assert_eq!(top.cgroups[0].path, "/workloads.slice/active-mem.service");
    assert_eq!(top.cgroups[0].memory_current_bytes, Some(8 * gib));
}
