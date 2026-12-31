#![forbid(unsafe_code)]

use std::fs;
use std::io;
#[cfg(unix)]
use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::num::NonZeroUsize;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use baro_core::hosts::Endpoint;
use baro_core::pairing::GapReason;
#[cfg(unix)]
use baro_core::pairing::{AccessScope, EndpointIdHex};
use baro_core::protocol::{ClientRequest, ServerMessage, read_frame_bounded, write_frame};
#[cfg(unix)]
use baro_core::protocol::{DeltaDecoder, PROTOCOL_VERSION};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::HostId;
#[cfg(unix)]
use barod::client::{BarodStream, connect_ordered, fetch_backfill_snapshots};
use barod::client::{ManagerConfig, MultiHostManager, PeerSpec, PeerUpdate};
#[cfg(unix)]
use barod::pairing::AcceptInviteRequest;
use barod::pairing::{
    OpenPairingRequest, PairAvailability, PairHelperClient, PairHelperConfig, PairHelperError,
    evaluate_policy_file,
};
use barod::server::{DaemonConfig, DaemonServer};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
const HOST_EID_HEX: &str = "1111111111111111111111111111111111111111111111111111111111111111";
#[cfg(unix)]
const PEER_EID_HEX: &str = "2222222222222222222222222222222222222222222222222222222222222222";

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn unique_test_dir(tag: &str) -> io::Result<PathBuf> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("bp-{tag}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

struct TaggedSimCollector {
    inner: SimCollector,
    host_id: HostId,
}

impl baro_core::collector::Collector for TaggedSimCollector {
    fn collect(
        &mut self,
    ) -> Result<baro_core::types::SystemSnapshot, baro_core::collector::CollectError> {
        let mut snap = self.inner.collect()?;
        snap.host.id = self.host_id.clone();
        Ok(snap)
    }
}

fn spawn_sim_tcp_daemon(
    host_label: &str,
    tick_ms: u64,
    preseed_count: usize,
) -> TestResult<(DaemonServer, SocketAddr, thread::JoinHandle<()>)> {
    let mut sim = SimCollector::with_scenario(17, SimScenario::MlDataloader);
    let mut preseed = sim.preseed_history(preseed_count);
    let host_id = HostId::new(host_label)?;
    for snap in &mut preseed {
        snap.host.id = host_id.clone();
    }
    let cfg = DaemonConfig {
        tick_ms,
        history_capacity: NonZeroUsize::MIN.saturating_add(63),
        preseed,
        ..DaemonConfig::default()
    };
    let tagged = TaggedSimCollector {
        inner: sim,
        host_id,
    };
    let server = DaemonServer::spawn(tagged, cfg)?;
    let (addr, accept_h) = server.serve_tcp("127.0.0.1:0")?;
    Ok((server, addr, accept_h))
}

#[test]
fn missing_helper_degrades_cleanly_to_not_supported() -> TestResult {
    let dir = unique_test_dir("not-supported")?;
    let client = PairHelperClient::new(PairHelperConfig {
        socket_path: dir.join("missing.sock"),
        state_dir: dir.join("state"),
        policy_path: dir.join("missing-policy.jsonc"),
        helper_bin: None,
        relay_url: None,
        relay_auth_token: None,
        relay_ca_cert_der: None,
        relay_only: false,
        baro_tcp_target: None,
        baro_admin_socket: None,
        baro_admin_target: None,
        direct_addrs: Vec::new(),
    });

    let status = client.status()?;
    assert!(matches!(
        status.availability,
        PairAvailability::NotSupported { .. }
    ));
    assert!(!status.helper_available);
    assert!(!status.endpoint_online);
    assert_eq!(status.grants.len(), 0);

    let open_err = client
        .open_pairing(&OpenPairingRequest::default())
        .expect_err("open must fail cleanly when helper is absent");
    assert!(matches!(open_err, PairHelperError::NotSupported(_)));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn device_policy_file_fails_closed_on_disabled_invalid_symlink_and_writable_modes() -> TestResult {
    let dir = unique_test_dir("policy-fs")?;

    let absent = evaluate_policy_file(&dir.join("absent.jsonc"));
    assert!(absent.effective.remote_pairing_enabled);
    assert!(!absent.file_present);
    assert!(absent.error.is_none());

    let disabled_path = dir.join("disabled.jsonc");
    fs::write(
        &disabled_path,
        "// Org policy\n{\"remote_pairing_enabled\": false}\n",
    )?;
    #[cfg(unix)]
    set_mode(&disabled_path, 0o644)?;
    let disabled_eval = evaluate_policy_file(&disabled_path);
    assert!(!disabled_eval.effective.remote_pairing_enabled);
    assert!(disabled_eval.file_present);
    assert!(disabled_eval.error.is_none());

    let unknown_path = dir.join("unknown.jsonc");
    fs::write(
        &unknown_path,
        "{\"remote_pairing_enabled\": true, \"mystery_field\": 1}",
    )?;
    #[cfg(unix)]
    set_mode(&unknown_path, 0o644)?;
    let unknown_eval = evaluate_policy_file(&unknown_path);
    assert!(!unknown_eval.effective.remote_pairing_enabled);
    assert!(unknown_eval.error.is_some());

    let allowlist_path = dir.join("allowlist.jsonc");
    fs::write(
        &allowlist_path,
        "{\"remote_pairing_enabled\": true, \"relay_urls\": [\"https://approved.relay.example.com/\"]}",
    )?;
    #[cfg(unix)]
    set_mode(&allowlist_path, 0o644)?;
    let client = PairHelperClient::new(PairHelperConfig {
        socket_path: dir.join("unused.sock"),
        state_dir: dir.join("state"),
        policy_path: allowlist_path,
        helper_bin: None,
        relay_url: Some(String::from("https://rogue.relay.example.com/")),
        relay_auth_token: None,
        relay_ca_cert_der: None,
        relay_only: false,
        baro_tcp_target: None,
        baro_admin_socket: None,
        baro_admin_target: None,
        direct_addrs: Vec::new(),
    });
    let err = client
        .open_pairing(&OpenPairingRequest::default())
        .expect_err("rogue relay rejected");
    assert!(matches!(err, PairHelperError::PolicyDisabled(_)));

    #[cfg(unix)]
    verify_unix_policy_symlink_and_permissions(&dir)?;

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(unix)]
fn verify_unix_policy_symlink_and_permissions(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::symlink;

    let real_valid = dir.join("real-valid.jsonc");
    fs::write(&real_valid, "{\"remote_pairing_enabled\": true}")?;
    set_mode(&real_valid, 0o644)?;
    let link_path = dir.join("symlink-policy.jsonc");
    symlink(&real_valid, &link_path)?;
    let link_eval = evaluate_policy_file(&link_path);
    assert!(!link_eval.effective.remote_pairing_enabled);
    assert!(
        link_eval
            .error
            .as_deref()
            .is_some_and(|e| e.contains("symlink"))
    );

    for (name, mode) in [
        ("group-writable.jsonc", 0o664),
        ("world-writable.jsonc", 0o666),
    ] {
        let p = dir.join(name);
        fs::write(&p, "{\"remote_pairing_enabled\": true}")?;
        set_mode(&p, mode)?;
        let eval = evaluate_policy_file(&p);
        assert!(!eval.effective.remote_pairing_enabled);
        assert!(
            eval.error
                .as_deref()
                .is_some_and(|e| e.contains("insecure file permissions"))
        );
    }
    Ok(())
}

#[test]
fn remote_tcp_and_stdio_streams_hard_reject_grant_mutations_config_and_shutdown() -> TestResult {
    let (server, tcp_addr, accept_h) = spawn_sim_tcp_daemon("sec-guard", 200, 4)?;

    for req in [
        ClientRequest::PairingMutation {
            action: String::from("confirm"),
        },
        ClientRequest::RemoteConfigMutation {
            action: String::from("set_tick_ms=50"),
        },
        ClientRequest::Shutdown,
    ] {
        let mut stream = std::net::TcpStream::connect(tcp_addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        write_frame(&mut stream, &req)?;
        let reply: Option<ServerMessage> =
            read_frame_bounded(&mut stream, Duration::from_secs(2), None)?;
        assert!(
            matches!(reply, Some(ServerMessage::Error { .. })),
            "TCP stream must hard-reject {req:?}, got {reply:?}"
        );
    }

    let mut ok_stream = std::net::TcpStream::connect(tcp_addr)?;
    write_frame(&mut ok_stream, &ClientRequest::Ping { nonce: 42 })?;
    let pong: Option<ServerMessage> =
        read_frame_bounded(&mut ok_stream, Duration::from_secs(2), None)?;
    assert!(matches!(pong, Some(ServerMessage::Pong { nonce: 42, .. })));

    #[cfg(unix)]
    verify_stdio_proxy_rejects_mutations(&server)?;

    server.shutdown();
    let _ = accept_h.join();
    Ok(())
}

#[cfg(unix)]
// REASON(2026-12-23): Black-box integration test exercises `barod --stdio` security boundary.
#[allow(clippy::disallowed_types)]
fn verify_stdio_proxy_rejects_mutations(server: &DaemonServer) -> TestResult {
    let dir = unique_test_dir("stdio-guard")?;
    let sock_path = dir.join("barod.sock");
    let unix_h = server.serve_unix(&sock_path)?;
    let barod_bin = env!("CARGO_BIN_EXE_barod");

    let mut child = std::process::Command::new(barod_bin)
        .arg("--stdio")
        .arg("--socket")
        .arg(&sock_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;

    let mut child_in = child.stdin.take().ok_or("missing stdin")?;
    let mut child_out = child.stdout.take().ok_or("missing stdout")?;

    for req in [
        ClientRequest::PairingMutation {
            action: String::from("revoke"),
        },
        ClientRequest::RemoteConfigMutation {
            action: String::from("set_history=10"),
        },
        ClientRequest::Shutdown,
    ] {
        write_frame(&mut child_in, &req)?;
        let reply: Option<ServerMessage> =
            read_frame_bounded(&mut child_out, Duration::from_secs(2), None)?;
        assert!(
            matches!(reply, Some(ServerMessage::Error { .. })),
            "stdio proxy must hard-reject {req:?}, got {reply:?}"
        );
    }

    write_frame(&mut child_in, &ClientRequest::Ping { nonce: 99 })?;
    let pong: Option<ServerMessage> =
        read_frame_bounded(&mut child_out, Duration::from_secs(2), None)?;
    assert!(matches!(pong, Some(ServerMessage::Pong { nonce: 99, .. })));

    drop(child_in);
    let _ = child.wait();
    server.shutdown();
    let _ = unix_h.join();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

struct JumpSimCollector {
    inner: SimCollector,
    host_id: HostId,
    offset_ms: std::sync::Arc<AtomicU64>,
    post_jump_ticks: std::sync::Arc<AtomicU64>,
}

impl baro_core::collector::Collector for JumpSimCollector {
    fn collect(
        &mut self,
    ) -> Result<baro_core::types::SystemSnapshot, baro_core::collector::CollectError> {
        let mut snap = self.inner.collect()?;
        let offset = self.offset_ms.load(Ordering::Acquire);
        snap.host.id = self.host_id.clone();
        snap.timestamp_ms = snap.timestamp_ms.saturating_add(offset);
        if offset > 0 {
            self.post_jump_ticks.fetch_add(1, Ordering::Release);
        }
        Ok(snap)
    }
}

fn spawn_jump_sim_daemon(
    host_label: &str,
    offset_ms: std::sync::Arc<AtomicU64>,
    post_jump_ticks: std::sync::Arc<AtomicU64>,
) -> TestResult<(DaemonServer, SocketAddr, thread::JoinHandle<()>)> {
    let mut sim = SimCollector::with_scenario(17, SimScenario::MlDataloader);
    let mut preseed = sim.preseed_history(3);
    let host_id = HostId::new(host_label)?;
    for snap in &mut preseed {
        snap.host.id = host_id.clone();
    }
    let server = DaemonServer::spawn(
        JumpSimCollector {
            inner: sim,
            host_id,
            offset_ms,
            post_jump_ticks,
        },
        DaemonConfig {
            tick_ms: 100,
            history_capacity: NonZeroUsize::MIN.saturating_add(1),
            preseed,
            ..DaemonConfig::default()
        },
    )?;
    let (addr, accept_h) = server.serve_tcp("127.0.0.1:0")?;
    Ok((server, addr, accept_h))
}

#[test]
fn supervisor_recovers_after_suspend_wake_with_explicit_gap_and_upgrades_route() -> TestResult {
    let offset_ms = std::sync::Arc::new(AtomicU64::new(0));
    let post_jump_ticks = std::sync::Arc::new(AtomicU64::new(0));
    let (server, addr, accept_h) = spawn_jump_sim_daemon(
        "wake-host",
        std::sync::Arc::clone(&offset_ms),
        std::sync::Arc::clone(&post_jump_ticks),
    )?;
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("wake-host")?,
            endpoints: vec![Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port: addr.port(),
            }],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(50),
            upgrade_probe_interval: Duration::from_millis(150),
            gap_threshold_ms: 3_000,
            always_on: false,
            latest_only: false,
        },
    );

    let mut initial_ts = None;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline && initial_ts.is_none() {
        for upd in manager.drain_updates() {
            match upd {
                PeerUpdate::Tick { snapshot, .. } => {
                    initial_ts = Some(snapshot.timestamp_ms);
                }
                PeerUpdate::StaleGap { gap, .. } => {
                    return Err(format!("unexpected false gap before suspend: {gap:?}").into());
                }
                PeerUpdate::Backfill { .. }
                | PeerUpdate::Status { .. }
                | PeerUpdate::Provenance { .. } => {}
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(initial_ts.is_some());

    manager.notify_system_suspend();
    let mut saw_suspended = false;
    let susp_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < susp_deadline && !saw_suspended {
        for upd in manager.drain_updates() {
            if let PeerUpdate::Status {
                status: baro_core::hosts::PeerStatus::Reconnecting { last_error },
                ..
            } = upd
                && last_error.as_deref() == Some("system suspended")
            {
                saw_suspended = true;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_suspended);

    // Simulate a 30-second sleep jump that exceeds history depth so wake produces an unbridged gap.
    // Wait until a 3rd post-jump collect starts so both prior post-jump frames have evicted all
    // pre-jump entries from the 2-slot daemon ring.
    offset_ms.store(30_000, Ordering::Release);
    let evict_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < evict_deadline && post_jump_ticks.load(Ordering::Acquire) < 3 {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        post_jump_ticks.load(Ordering::Acquire) >= 3,
        "daemon did not evict pre-jump ring entries before wake"
    );
    manager.notify_system_wake();

    let mut post_wake_tick = None;
    let mut saw_gaps = Vec::new();
    let wake_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < wake_deadline && (post_wake_tick.is_none() || saw_gaps.is_empty()) {
        for upd in manager.drain_updates() {
            match upd {
                PeerUpdate::Tick { snapshot, .. } => {
                    if initial_ts.is_some_and(|prev| snapshot.timestamp_ms > prev + 10_000) {
                        post_wake_tick = Some(snapshot.timestamp_ms);
                    }
                }
                PeerUpdate::StaleGap { gap, .. } => saw_gaps.push(gap),
                PeerUpdate::Backfill { .. }
                | PeerUpdate::Status { .. }
                | PeerUpdate::Provenance { .. } => {}
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(post_wake_tick.is_some());
    assert_eq!(saw_gaps.len(), 1);
    let gap = saw_gaps
        .first()
        .ok_or("expected explicit SystemSuspendWake StaleGap marker after wake")?;
    assert_eq!(gap.reason, GapReason::SystemSuspendWake);
    assert!(gap.duration_ms() >= 25_000);

    drop(manager);
    server.shutdown();
    let _ = accept_h.join();
    Ok(())
}

#[cfg(unix)]
mod fake_helper_tests {
    use super::*;
    use std::net::TcpStream;
    use std::os::unix::net::{UnixListener, UnixStream};

    struct FakeHelperState {
        online: bool,
        granted_peers: Vec<String>,
        active_splices: Vec<UnixStream>,
    }

    struct FakePairHelper {
        socket_path: PathBuf,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl FakePairHelper {
        fn spawn(socket_path: PathBuf, barod_tcp: SocketAddr) -> io::Result<Self> {
            let listener = UnixListener::bind(&socket_path)?;
            listener.set_nonblocking(true)?;
            let stop = Arc::new(AtomicBool::new(false));
            let state = Arc::new(Mutex::new(FakeHelperState {
                online: true,
                granted_peers: vec![PEER_EID_HEX.to_owned()],
                active_splices: Vec::new(),
            }));
            let stop_c = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                while !stop_c.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let st = Arc::clone(&state);
                            thread::spawn(move || handle_fake_uds_client(stream, &st, barod_tcp));
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            Ok(Self {
                socket_path,
                stop,
                handle: Some(handle),
            })
        }
    }

    impl Drop for FakePairHelper {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_file(&self.socket_path);
        }
    }

    fn read_line_unbuf(stream: &mut UnixStream) -> io::Result<String> {
        let mut buf = Vec::new();
        let mut b = [0_u8; 1];
        loop {
            match stream.read(&mut b) {
                Ok(0) => break,
                Ok(_) => {
                    if b[0] == b'\n' {
                        break;
                    }
                    buf.push(b[0]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn send_json(stream: &mut UnixStream, val: &serde_json::Value) {
        if let Ok(mut line) = serde_json::to_vec(val) {
            line.push(b'\n');
            let _ = stream.write_all(&line);
            let _ = stream.flush();
        }
    }

    fn lock_fake(state: &Mutex<FakeHelperState>) -> std::sync::MutexGuard<'_, FakeHelperState> {
        match state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    fn handle_fake_uds_client(
        mut stream: UnixStream,
        state: &Mutex<FakeHelperState>,
        barod_tcp: SocketAddr,
    ) {
        let _ = stream.set_nonblocking(false);
        let Ok(line) = read_line_unbuf(&mut stream) else {
            return;
        };
        let Ok(req) = serde_json::from_str::<serde_json::Value>(&line) else {
            return;
        };
        let method = req
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let params = req
            .get("params")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        match method {
            "status" => reply_fake_status(&mut stream, state),
            "baro.request" => reply_fake_baro_request(&mut stream, state, &params),
            "pairing.revoke" => reply_fake_revoke(&mut stream, state, &params),
            "dial" => splice_fake_dial(stream, state, &params, barod_tcp),
            _ => send_json(
                &mut stream,
                &serde_json::json!({ "ok": false, "status": 404, "error": "unknown method" }),
            ),
        }
    }

    fn reply_fake_status(stream: &mut UnixStream, state: &Mutex<FakeHelperState>) {
        let guard = lock_fake(state);
        let grants: Vec<_> = guard
            .granted_peers
            .iter()
            .map(|p| {
                serde_json::json!({
                    "peer_eid": p,
                    "label": "\x1b[2Jmbp-gui\u{202E}",
                    "scope": "baro_read_only",
                    "created_at_unix": 1_700_000_000_u64,
                    "expires_at_unix": null,
                    "revoked": false,
                })
            })
            .collect();
        send_json(
            stream,
            &serde_json::json!({
                "ok": true,
                "status": 200,
                "result": {
                    "endpoint_id": HOST_EID_HEX,
                    "endpoint_online": guard.online,
                    "relay_url": "https://relay.example.com/",
                    "direct_addrs": [],
                    "policy_enabled": true,
                    "active_peers": guard.granted_peers,
                    "pending_invites": [],
                    "grants": grants,
                }
            }),
        );
    }

    fn reply_fake_baro_request(
        stream: &mut UnixStream,
        state: &Mutex<FakeHelperState>,
        params: &serde_json::Value,
    ) {
        let peer = params
            .get("peer_eid")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let op = params
            .get("op")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let granted = lock_fake(state).granted_peers.iter().any(|p| p == peer);
        if !granted {
            send_json(
                stream,
                &serde_json::json!({
                    "ok": false,
                    "status": 403,
                    "error": "permission_denied: peer revoked",
                }),
            );
            return;
        }
        let reply = match op {
            "snapshot" | "request_backfill" => serde_json::json!({
                "ok": true,
                "status": 200,
                "result": { "ok": true, "status": 200, "payload": { "op": op } }
            }),
            _ => serde_json::json!({
                "ok": true,
                "status": 200,
                "result": {
                    "ok": false,
                    "status": 403,
                    "error": "permission_denied: BaroReadOnly scope forbids Shutdown"
                }
            }),
        };
        send_json(stream, &reply);
    }

    fn reply_fake_revoke(
        stream: &mut UnixStream,
        state: &Mutex<FakeHelperState>,
        params: &serde_json::Value,
    ) {
        let peer = params
            .get("peer_eid")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let mut guard = lock_fake(state);
        let before = guard.granted_peers.len();
        guard.granted_peers.retain(|p| p != peer);
        let revoked = guard.granted_peers.len() != before;
        if guard.granted_peers.is_empty() {
            guard.online = false;
        }
        for sock in guard.active_splices.drain(..) {
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
        send_json(
            stream,
            &serde_json::json!({
                "ok": true,
                "status": 200,
                "result": { "revoked": revoked }
            }),
        );
    }

    fn splice_fake_dial(
        mut stream: UnixStream,
        state: &Mutex<FakeHelperState>,
        params: &serde_json::Value,
        barod_tcp: SocketAddr,
    ) {
        let peer = params
            .get("peer_eid")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let mut guard = lock_fake(state);
        if !guard.granted_peers.iter().any(|p| p == peer) {
            send_json(
                &mut stream,
                &serde_json::json!({
                    "ok": false,
                    "status": 403,
                    "error": "permission_denied: peer grant revoked"
                }),
            );
            return;
        }
        let Ok(mut tcp) = TcpStream::connect(barod_tcp) else {
            send_json(
                &mut stream,
                &serde_json::json!({
                    "ok": false,
                    "status": 502,
                    "error": "failed to reach local barod"
                }),
            );
            return;
        };
        if let Ok(track_copy) = stream.try_clone() {
            guard.active_splices.push(track_copy);
        }
        drop(guard);

        send_json(
            &mut stream,
            &serde_json::json!({ "ok": true, "status": 200, "result": {} }),
        );

        let Ok(mut u_read) = stream.try_clone() else {
            return;
        };
        let Ok(mut t_write) = tcp.try_clone() else {
            return;
        };
        let t1 = thread::spawn(move || {
            let _ = io::copy(&mut u_read, &mut t_write);
            let _ = t_write.shutdown(std::net::Shutdown::Write);
        });
        let _ = io::copy(&mut tcp, &mut stream);
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let _ = t1.join();
    }

    fn verify_backfill_and_blocked_shutdown(
        client: &PairHelperClient,
        peer_eid: &EndpointIdHex,
    ) -> TestResult {
        let uds_stream =
            client.dial_baro_stream(peer_eid, Some("https://relay.example.com/"), &[])?;
        let mut baro_stream = BarodStream::Pair(uds_stream);
        write_frame(
            &mut baro_stream,
            &ClientRequest::RequestBackfill {
                protocol_version: PROTOCOL_VERSION,
                since_ts_ms: None,
            },
        )?;
        let hello: Option<ServerMessage> =
            read_frame_bounded(&mut baro_stream, Duration::from_secs(2), None)?;
        assert!(matches!(
            hello,
            Some(ServerMessage::Hello { ref host_id, .. }) if host_id.as_str() == "paired-box"
        ));
        let mut decoder = DeltaDecoder::new();
        let mut decoded_count = 0_usize;
        loop {
            let msg: Option<ServerMessage> =
                read_frame_bounded(&mut baro_stream, Duration::from_secs(2), None)?;
            match msg {
                Some(ServerMessage::Backfill { frames, done }) => {
                    for f in frames {
                        let _ = decoder.decode(f)?;
                        decoded_count += 1;
                    }
                    if done {
                        break;
                    }
                }
                other => return Err(format!("unexpected backfill frame: {other:?}").into()),
            }
        }
        assert!(decoded_count >= 6);

        write_frame(&mut baro_stream, &ClientRequest::Shutdown)?;
        let sd_reply: Option<ServerMessage> =
            read_frame_bounded(&mut baro_stream, Duration::from_secs(2), None)?;
        assert!(matches!(sd_reply, Some(ServerMessage::Error { .. })));
        Ok(())
    }

    #[test]
    fn fake_helper_streams_readonly_snapshots_blocks_shutdown_and_drops_on_revoke() -> TestResult {
        let dir = unique_test_dir("fake-helper")?;
        let sock_path = dir.join("baro-net-pair.sock");
        let (server, tcp_addr, accept_h) = spawn_sim_tcp_daemon("paired-box", 100, 6)?;
        let _helper = FakePairHelper::spawn(sock_path.clone(), tcp_addr)?;

        let client = PairHelperClient::new(PairHelperConfig {
            socket_path: sock_path,
            state_dir: dir.join("state"),
            policy_path: dir.join("absent-policy.jsonc"),
            helper_bin: None,
            relay_url: Some(String::from("https://relay.example.com/")),
            relay_auth_token: None,
            relay_ca_cert_der: None,
            relay_only: false,
            baro_tcp_target: None,
            baro_admin_socket: None,
            baro_admin_target: None,
            direct_addrs: Vec::new(),
        });

        let st = client.status()?;
        assert_eq!(st.availability, PairAvailability::Online);
        assert_eq!(st.grants.len(), 1);
        assert_eq!(
            st.grants.first().map(|g| g.scope),
            Some(AccessScope::MonitoringReadOnly)
        );

        let peer_eid = EndpointIdHex::new(PEER_EID_HEX)?;
        assert!(client.baro_request(&peer_eid, "snapshot", &[])?.ok);
        assert!(client.baro_request(&peer_eid, "request_backfill", &[])?.ok);
        let sd_r = client.baro_request(&peer_eid, "shutdown", &[])?;
        assert!(!sd_r.ok && sd_r.status == 403);

        verify_backfill_and_blocked_shutdown(&client, &peer_eid)?;

        let mut sub_stream = BarodStream::Pair(client.dial_baro_stream(&peer_eid, None, &[])?);
        write_frame(
            &mut sub_stream,
            &ClientRequest::Subscribe {
                protocol_version: PROTOCOL_VERSION,
                since_ts_ms: None,
            },
        )?;
        let _ =
            read_frame_bounded::<_, ServerMessage>(&mut sub_stream, Duration::from_secs(2), None)?;

        assert!(client.revoke_peer(&peer_eid)?);
        let post_revoke = client.status()?;
        assert_eq!(post_revoke.availability, PairAvailability::Idle);
        assert!(!post_revoke.endpoint_online);
        assert_eq!(post_revoke.grants.len(), 0);

        let redial_err = client
            .dial_baro_stream(&peer_eid, None, &[])
            .expect_err("revoked peer cannot dial");
        assert!(matches!(redial_err, PairHelperError::PermissionDenied(_)));

        let mut drain_buf = [0_u8; 64];
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut dropped = false;
        while Instant::now() < deadline {
            match sub_stream.read(&mut drain_buf) {
                Ok(0) | Err(_) => {
                    dropped = true;
                    break;
                }
                Ok(_) => {}
            }
        }
        assert!(dropped);

        server.shutdown();
        let _ = accept_h.join();
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    // REASON(2026-12-23): Isolated child process sets BARO_PAIR_HELPER_SOCK cleanly without unsafe `set_var`.
    #[allow(clippy::disallowed_types)]
    fn connect_ordered_and_fetch_backfill_support_endpoint_pair() -> TestResult {
        let dir = unique_test_dir("pair-ordered-parent")?;
        let sock_path = dir.join("pair.sock");
        let (server, tcp_addr, accept_h) = spawn_sim_tcp_daemon("ordered-pair", 100, 5)?;
        let _helper = FakePairHelper::spawn(sock_path.clone(), tcp_addr)?;

        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "fake_helper_tests::connect_ordered_pair_child",
                "--ignored",
                "--nocapture",
            ])
            .env("BARO_PAIR_HELPER_SOCK", &sock_path)
            .env("BARO_DEVICE_POLICY_PATH", dir.join("absent-policy.jsonc"))
            .status()?;
        assert!(status.success());

        server.shutdown();
        let _ = accept_h.join();
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn policy_disable_reports_live_helper_truthfully_and_sanitizes_untrusted_labels() -> TestResult
    {
        let dir = unique_test_dir("truthful-policy")?;
        let sock_path = dir.join("helper.sock");
        let (server, tcp_addr, accept_h) = spawn_sim_tcp_daemon("policy-box", 100, 3)?;
        let _helper = FakePairHelper::spawn(sock_path.clone(), tcp_addr)?;

        // Write a policy disabling remote pairing while the fake helper is ALREADY online!
        let disabled_policy = dir.join("disabled.jsonc");
        fs::write(&disabled_policy, r#"{"remote_pairing_enabled": false}"#)?;

        let client = PairHelperClient::new(PairHelperConfig {
            socket_path: sock_path.clone(),
            state_dir: dir.join("state"),
            policy_path: disabled_policy,
            helper_bin: None,
            relay_url: None,
            relay_auth_token: None,
            relay_ca_cert_der: None,
            relay_only: false,
            baro_tcp_target: None,
            baro_admin_socket: None,
            baro_admin_target: None,
            direct_addrs: Vec::new(),
        });

        // H3: status() MUST truthfully report live helper online + active grants rather than hiding them.
        let st = client.status()?;
        assert!(matches!(
            st.availability,
            PairAvailability::PolicyDisabled { ref reason } if reason.contains("still online")
        ));
        assert!(!st.policy_enabled);
        assert!(st.endpoint_online);
        assert_eq!(st.grants.len(), 1);
        // M8 & M9: verified_host_id is not fabricated from untrusted label, and ANSI/bidi escapes are stripped!
        assert_eq!(
            st.grants.first().and_then(|g| g.verified_host_id.as_ref()),
            None
        );
        assert_eq!(
            st.grants.first().and_then(|g| g.label.as_deref()),
            Some("mbp-gui")
        );

        // M7: RemoteConfig scope is enforced against device-policy.jsonc (disabled policy rejects it).
        let rc_err = client
            .open_pairing(&OpenPairingRequest {
                scope: AccessScope::RemoteConfig,
                ..OpenPairingRequest::default()
            })
            .expect_err("remote_config must be rejected when pairing is disabled");
        assert!(matches!(rc_err, PairHelperError::PolicyDisabled(_)));

        let readonly_policy = dir.join("readonly.jsonc");
        fs::write(
            &readonly_policy,
            r#"{"remote_pairing_enabled": true, "allowed_scopes": ["baro_read_only"]}"#,
        )?;
        let readonly_client = PairHelperClient::new(PairHelperConfig {
            socket_path: sock_path,
            state_dir: dir.join("state"),
            policy_path: readonly_policy,
            helper_bin: None,
            relay_url: None,
            relay_auth_token: None,
            relay_ca_cert_der: None,
            relay_only: false,
            baro_tcp_target: None,
            baro_admin_socket: None,
            baro_admin_target: None,
            direct_addrs: Vec::new(),
        });
        let scope_err = readonly_client
            .open_pairing(&OpenPairingRequest {
                scope: AccessScope::RemoteConfig,
                ..OpenPairingRequest::default()
            })
            .expect_err("remote_config must be rejected when allowed_scopes omits it");
        assert!(matches!(scope_err, PairHelperError::PolicyDisabled(_)));

        // H1: record_barod_tcp_target writes 0600 loopback file and rejects non-loopback targets.
        assert!(
            client
                .record_barod_tcp_target("10.0.0.5:47621".parse()?)
                .is_err()
        );
        client.record_barod_tcp_target(tcp_addr)?;
        let recorded = fs::read_to_string(dir.join("state").join("barod_tcp_target"))?;
        assert_eq!(recorded.trim(), tcp_addr.to_string());
        client.clear_barod_tcp_target(tcp_addr);
        assert!(!dir.join("state").join("barod_tcp_target").exists());
        // Preferred port persists across restarts even after active target file is cleared.
        assert_eq!(client.preferred_barod_tcp_target(), Some(tcp_addr));

        server.shutdown();
        let _ = accept_h.join();
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    // REASON(2026-12-23): Spawns real `barod` processes in an isolated XDG_RUNTIME_DIR to verify default-socket target publishing and duplicate/standalone --tcp isolation.
    #[allow(clippy::disallowed_types)]
    fn duplicate_barod_start_never_clobbers_live_pair_target() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = unique_test_dir("dup-barod")?;
        let runtime_dir = dir.join("rt");
        let state_dir = dir.join("state");
        fs::create_dir_all(&runtime_dir)?;
        fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700))?;
        let default_sock = runtime_dir.join("baro").join("barod.sock");
        // Dummy executable so `barod` recognizes pairing helper availability without spawning network traffic.
        let dummy_helper = dir.join("baro-net-pair");
        fs::write(&dummy_helper, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&dummy_helper, fs::Permissions::from_mode(0o755))?;
        let target_file = state_dir.join("barod_tcp_target");

        // 1. Primary `barod` launched via `--socket <default_sock>` (exact autostart / `baro server start` form)
        // MUST publish `barod_tcp_target`.
        let primary = ChildGuard(
            std::process::Command::new(env!("CARGO_BIN_EXE_barod"))
                .arg("--socket")
                .arg(&default_sock)
                .env("XDG_RUNTIME_DIR", &runtime_dir)
                .env("BARO_PAIR_STATE_DIR", &state_dir)
                .env("BARO_PAIR_HELPER_BIN", &dummy_helper)
                .env("BARO_DEVICE_POLICY_PATH", dir.join("absent-policy.jsonc"))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()?,
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut primary_target = None;
        while Instant::now() < deadline {
            if let Ok(raw) = fs::read_to_string(&target_file)
                && !raw.trim().is_empty()
            {
                primary_target = Some(raw.trim().to_owned());
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let primary_target = primary_target
            .ok_or("primary barod --socket <default> did not write barod_tcp_target")?;

        // 2. Duplicate `barod --socket <default_sock>` fails AddrInUse and preserves primary_target.
        let dup_status = std::process::Command::new(env!("CARGO_BIN_EXE_barod"))
            .arg("--socket")
            .arg(&default_sock)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("BARO_PAIR_STATE_DIR", &state_dir)
            .env("BARO_PAIR_HELPER_BIN", &dummy_helper)
            .env("BARO_DEVICE_POLICY_PATH", dir.join("absent-policy.jsonc"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        assert!(!dup_status.success());
        assert_eq!(fs::read_to_string(&target_file)?.trim(), primary_target);

        // 3. Standalone `barod --tcp 127.0.0.1:0` (does NOT hold default Unix socket) MUST NOT clobber primary_target.
        let tcp_only = ChildGuard(
            std::process::Command::new(env!("CARGO_BIN_EXE_barod"))
                .arg("--tcp")
                .arg("127.0.0.1:0")
                .env("XDG_RUNTIME_DIR", &runtime_dir)
                .env("BARO_PAIR_STATE_DIR", &state_dir)
                .env("BARO_PAIR_HELPER_BIN", &dummy_helper)
                .env("BARO_DEVICE_POLICY_PATH", dir.join("absent-policy.jsonc"))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()?,
        );
        thread::sleep(Duration::from_millis(200));
        assert_eq!(fs::read_to_string(&target_file)?.trim(), primary_target);

        drop(tcp_only);
        drop(primary);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    #[ignore = "invoked by connect_ordered_and_fetch_backfill_support_endpoint_pair with env vars"]
    fn connect_ordered_pair_child() -> TestResult {
        let ep = Endpoint::parse(&format!(
            "pair://{PEER_EID_HEX}?host_id=ordered-pair&addr=127.0.0.1:41234"
        ))?;
        let (_stream, transport) = connect_ordered(std::slice::from_ref(&ep))?;
        assert_eq!(transport, "pair");

        let snaps = fetch_backfill_snapshots(&[ep], None)?;
        assert!(snaps.len() >= 5);
        assert_eq!(
            snaps.last().map(|s| s.host.id.as_str()),
            Some("ordered-pair")
        );
        Ok(())
    }
}

#[cfg(unix)]
mod live_pq_e2e {
    use super::*;

    struct LiveCluster {
        dir: PathBuf,
        server: DaemonServer,
        accept_h: Option<thread::JoinHandle<()>>,
        relay_child: std::process::Child,
        host_helper: std::process::Child,
        client_helper: std::process::Child,
        host_client: PairHelperClient,
        peer_client: PairHelperClient,
        host_eid: String,
        client_eid: String,
        relay_url: String,
    }

    impl Drop for LiveCluster {
        fn drop(&mut self) {
            let _ = self.client_helper.kill();
            let _ = self.client_helper.wait();
            let _ = self.host_helper.kill();
            let _ = self.host_helper.wait();
            let _ = self.relay_child.kill();
            let _ = self.relay_child.wait();
            self.server.shutdown();
            if let Some(h) = self.accept_h.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn setup_live_cluster(helper_bin: &Path, relay_bin: &Path) -> TestResult<LiveCluster> {
        let dir = unique_test_dir("pq")?;
        let host_state = dir.join("hs");
        let client_state = dir.join("cs");
        fs::create_dir_all(&host_state)?;
        fs::create_dir_all(&client_state)?;

        let (server, barod_tcp, accept_h) = spawn_sim_tcp_daemon("live-pq-host", 100, 6)?;
        let (signer_pem, signer_pub_hex) = openssl_gen_ed25519(&dir)?;
        let host_eid = bootstrap_helper_identity(helper_bin, &dir.join("bh.sock"), &host_state)?;
        let client_eid =
            bootstrap_helper_identity(helper_bin, &dir.join("bc.sock"), &client_state)?;

        let exp_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_add(3_600);
        let host_rat = mint_rat_v1(&dir, &signer_pem, "k-live", &host_eid, exp_unix)?;
        let client_rat = mint_rat_v1(&dir, &signer_pem, "k-live", &client_eid, exp_unix)?;

        let cert_der = dir.join("relay-dev-cert.der");
        let (relay_child, relay_url) =
            spawn_live_pair_relay(relay_bin, &cert_der, &format!("k-live:{signer_pub_hex}"))?;

        let host_sock = dir.join("h.sock");
        let client_sock = dir.join("c.sock");
        let host_helper = spawn_live_pair_helper(
            helper_bin,
            &host_sock,
            &host_state,
            &relay_url,
            &host_rat,
            &cert_der,
            Some(barod_tcp),
        )?;
        let client_helper = spawn_live_pair_helper(
            helper_bin,
            &client_sock,
            &client_state,
            &relay_url,
            &client_rat,
            &cert_der,
            None,
        )?;

        let host_client = PairHelperClient::new(PairHelperConfig {
            socket_path: host_sock,
            state_dir: host_state,
            policy_path: dir.join("absent-policy.jsonc"),
            helper_bin: Some(helper_bin.to_path_buf()),
            relay_url: Some(relay_url.clone()),
            relay_auth_token: Some(host_rat),
            relay_ca_cert_der: Some(cert_der.clone()),
            relay_only: true,
            baro_tcp_target: Some(barod_tcp.to_string()),
            baro_admin_socket: None,
            baro_admin_target: None,
            direct_addrs: Vec::new(),
        });
        let peer_client = PairHelperClient::new(PairHelperConfig {
            socket_path: client_sock,
            state_dir: client_state,
            policy_path: dir.join("absent-policy.jsonc"),
            helper_bin: Some(helper_bin.to_path_buf()),
            relay_url: Some(relay_url.clone()),
            relay_auth_token: Some(client_rat),
            relay_ca_cert_der: Some(cert_der),
            relay_only: true,
            baro_tcp_target: None,
            baro_admin_socket: None,
            baro_admin_target: None,
            direct_addrs: Vec::new(),
        });

        Ok(LiveCluster {
            dir,
            server,
            accept_h: Some(accept_h),
            relay_child,
            host_helper,
            client_helper,
            host_client,
            peer_client,
            host_eid,
            client_eid,
            relay_url,
        })
    }

    fn verify_live_pq_stream(
        peer_client: &PairHelperClient,
        host_eid_hex: &EndpointIdHex,
        relay_url: &str,
    ) -> TestResult<BarodStream> {
        let spliced_uds = peer_client.dial_baro_stream(host_eid_hex, Some(relay_url), &[])?;
        let mut live_stream = BarodStream::Pair(spliced_uds);
        write_frame(
            &mut live_stream,
            &ClientRequest::Subscribe {
                protocol_version: PROTOCOL_VERSION,
                since_ts_ms: None,
            },
        )?;
        let hello: Option<ServerMessage> =
            read_frame_bounded(&mut live_stream, Duration::from_secs(5), None)?;
        assert!(matches!(
            hello,
            Some(ServerMessage::Hello { ref host_id, .. }) if host_id.as_str() == "live-pq-host"
        ));

        let mut decoder = DeltaDecoder::new();
        let mut live_snaps = Vec::new();
        loop {
            let msg: Option<ServerMessage> =
                read_frame_bounded(&mut live_stream, Duration::from_secs(5), None)?;
            match msg {
                Some(ServerMessage::Backfill { frames, done }) => {
                    for f in frames {
                        live_snaps.push(decoder.decode(f)?);
                    }
                    if done {
                        break;
                    }
                }
                other => return Err(format!("unexpected live PQ frame: {other:?}").into()),
            }
        }
        assert!(live_snaps.len() >= 6);

        let tick_msg: Option<ServerMessage> =
            read_frame_bounded(&mut live_stream, Duration::from_secs(5), None)?;
        let Some(ServerMessage::Tick(tick_frame)) = tick_msg else {
            return Err(format!("expected live Tick over PQ tunnel, got {tick_msg:?}").into());
        };
        let tick_snap = decoder.decode(tick_frame)?;
        assert_eq!(tick_snap.host.id.as_str(), "live-pq-host");
        Ok(live_stream)
    }

    /// LIVE LOCAL POST-QUANTUM E2E INTEGRATION TEST against REAL `pair-net-helper` (`iroh 1.7`,
    /// strict `X25519MLKEM768`) and REAL `pair-relay` (`iroh-relay-v3`).
    #[test]
    fn live_pq_pairing_stream_readonly_and_revoke() -> TestResult {
        let Ok(helper_bin_raw) = std::env::var("BARO_LIVE_PAIR_HELPER") else {
            return Ok(());
        };
        let Ok(relay_bin_raw) = std::env::var("BARO_LIVE_PAIR_RELAY") else {
            return Ok(());
        };
        let helper_bin = PathBuf::from(helper_bin_raw);
        let relay_bin = PathBuf::from(relay_bin_raw);
        assert!(helper_bin.is_file());
        assert!(relay_bin.is_file());

        let cluster = setup_live_cluster(&helper_bin, &relay_bin)?;

        let opened = cluster.host_client.open_pairing(&OpenPairingRequest {
            scope: AccessScope::MonitoringReadOnly,
            ttl_secs: 120,
            grant_ttl_secs: None,
            host_label: Some(String::from("live-pq-host")),
            terminal_cols: None,
            terminal_rows: None,
        })?;
        let invite_token = opened.session.invite_token.ok_or("missing invite")?;
        let invite_id = opened.session.invite_id;

        let join_client = cluster.peer_client.clone();
        let join_handle = thread::spawn(move || {
            join_client.accept_invite(&AcceptInviteRequest {
                invite: invite_token,
                peer_label: Some(String::from("live-pq-viewer")),
                direct_addrs: Vec::new(),
                wait_for_decision: true,
            })
        });

        let (pending_peer, pending_sas) = wait_for_pending_sas(&cluster.host_client, &invite_id)?;
        assert_eq!(pending_peer.as_str(), cluster.client_eid);

        let grant = cluster
            .host_client
            .confirm_pairing(&invite_id, &pending_peer, &pending_sas)?;
        assert_eq!(grant.scope, AccessScope::MonitoringReadOnly);

        let join_res = join_handle.join().map_err(|_| "join thread panicked")??;
        assert_eq!(join_res.approved, Some(true));
        assert_eq!(join_res.sas_code, pending_sas);

        let host_eid_hex = EndpointIdHex::new(&cluster.host_eid)?;
        let snap_ok = cluster
            .peer_client
            .baro_request(&host_eid_hex, "snapshot", &[])?;
        assert!(snap_ok.ok && snap_ok.status == 200);
        let sd_blocked = cluster
            .peer_client
            .baro_request(&host_eid_hex, "shutdown", &[])?;
        assert!(!sd_blocked.ok && sd_blocked.status == 403);

        let mut live_stream =
            verify_live_pq_stream(&cluster.peer_client, &host_eid_hex, &cluster.relay_url)?;

        let mut sd_stream = BarodStream::Pair(cluster.peer_client.dial_baro_stream(
            &host_eid_hex,
            Some(&cluster.relay_url),
            &[],
        )?);
        write_frame(&mut sd_stream, &ClientRequest::Shutdown)?;
        let sd_err: Option<ServerMessage> =
            read_frame_bounded(&mut sd_stream, Duration::from_secs(5), None)?;
        assert!(matches!(sd_err, Some(ServerMessage::Error { .. })));
        drop(sd_stream);

        let peer_eid_hex = EndpointIdHex::new(&cluster.client_eid)?;
        assert!(cluster.host_client.revoke_peer(&peer_eid_hex)?);
        let post_status = cluster.host_client.status()?;
        assert!(!post_status.endpoint_online);
        assert_eq!(post_status.grants.len(), 0);

        let mut eof_buf = [0_u8; 64];
        let teardown_deadline = Instant::now() + Duration::from_secs(5);
        let mut torn_down = false;
        while Instant::now() < teardown_deadline {
            match live_stream.read(&mut eof_buf) {
                Ok(0) | Err(_) => {
                    torn_down = true;
                    break;
                }
                Ok(_) => {}
            }
        }
        assert!(torn_down);
        assert!(
            cluster
                .peer_client
                .dial_baro_stream(&host_eid_hex, Some(&cluster.relay_url), &[])
                .is_err()
        );
        Ok(())
    }

    fn verify_live_pq_hello_host(
        peer_client: &PairHelperClient,
        host_eid_hex: &EndpointIdHex,
        relay_url: &str,
        expected_host: &str,
    ) -> TestResult {
        let spliced = peer_client.dial_baro_stream(host_eid_hex, Some(relay_url), &[])?;
        let mut stream = BarodStream::Pair(spliced);
        write_frame(
            &mut stream,
            &ClientRequest::RequestBackfill {
                protocol_version: PROTOCOL_VERSION,
                since_ts_ms: None,
            },
        )?;
        let hello: Option<ServerMessage> =
            read_frame_bounded(&mut stream, Duration::from_secs(5), None)?;
        assert!(matches!(
            hello,
            Some(ServerMessage::Hello { ref host_id, .. }) if host_id.as_str() == expected_host
        ));
        Ok(())
    }

    // REASON(2026-12-23): Cleans up the detached helper PID recorded in helper_runtime.json at the end of the live reconcile test.
    #[allow(clippy::disallowed_types)]
    fn cleanup_runtime_helper(state_dir: &Path) {
        if let Ok(bytes) = fs::read(state_dir.join("helper_runtime.json"))
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(pid) = val.get("pid").and_then(serde_json::Value::as_u64)
        {
            let _ = std::process::Command::new("kill")
                .args(["-INT", &pid.to_string()])
                .status();
        }
    }

    struct ReconcileCluster {
        dir: PathBuf,
        host_state: PathBuf,
        client_state: PathBuf,
        relay_child: std::process::Child,
        relay_url: String,
        host_eid: String,
        host_client: PairHelperClient,
        peer_client: PairHelperClient,
    }

    impl Drop for ReconcileCluster {
        fn drop(&mut self) {
            cleanup_runtime_helper(&self.host_state);
            cleanup_runtime_helper(&self.client_state);
            let _ = self.relay_child.kill();
            let _ = self.relay_child.wait();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn setup_reconcile_cluster(
        helper_bin: &Path,
        relay_bin: &Path,
    ) -> TestResult<ReconcileCluster> {
        let dir = unique_test_dir("pqr")?;
        let host_state = dir.join("hs");
        let client_state = dir.join("cs");
        fs::create_dir_all(&host_state)?;
        fs::create_dir_all(&client_state)?;

        let (signer_pem, signer_pub_hex) = openssl_gen_ed25519(&dir)?;
        let host_eid = bootstrap_helper_identity(helper_bin, &dir.join("bh.sock"), &host_state)?;
        let client_eid =
            bootstrap_helper_identity(helper_bin, &dir.join("bc.sock"), &client_state)?;
        let exp_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_add(3_600);
        let host_rat = mint_rat_v1(&dir, &signer_pem, "k-rec", &host_eid, exp_unix)?;
        let client_rat = mint_rat_v1(&dir, &signer_pem, "k-rec", &client_eid, exp_unix)?;
        let cert_der = dir.join("relay-dev-cert.der");
        let (relay_child, relay_url) =
            spawn_live_pair_relay(relay_bin, &cert_der, &format!("k-rec:{signer_pub_hex}"))?;

        let host_client = PairHelperClient::new(PairHelperConfig {
            socket_path: dir.join("h.sock"),
            state_dir: host_state.clone(),
            policy_path: dir.join("absent-policy.jsonc"),
            helper_bin: Some(helper_bin.to_path_buf()),
            relay_url: Some(relay_url.clone()),
            relay_auth_token: Some(host_rat),
            relay_ca_cert_der: Some(cert_der.clone()),
            relay_only: true,
            baro_tcp_target: None,
            baro_admin_socket: None,
            baro_admin_target: None,
            direct_addrs: Vec::new(),
        });
        let peer_client = PairHelperClient::new(PairHelperConfig {
            socket_path: dir.join("c.sock"),
            state_dir: client_state.clone(),
            policy_path: dir.join("absent-policy.jsonc"),
            helper_bin: Some(helper_bin.to_path_buf()),
            relay_url: Some(relay_url.clone()),
            relay_auth_token: Some(client_rat),
            relay_ca_cert_der: Some(cert_der),
            relay_only: true,
            baro_tcp_target: None,
            baro_admin_socket: None,
            baro_admin_target: None,
            direct_addrs: Vec::new(),
        });
        Ok(ReconcileCluster {
            dir,
            host_state,
            client_state,
            relay_child,
            relay_url,
            host_eid,
            host_client,
            peer_client,
        })
    }

    /// LIVE PQ REGRESSION TEST (Round 2 Finding 1): proves both (a) helper started BEFORE `barod`
    /// reconciles once `barod` binds its loopback target, and (b) restarting `barod` on a new port
    /// reconciles the live helper so subsequent `pair://` dials stream from the restarted daemon.
    #[test]
    fn live_pq_helper_first_and_barod_restart_reconcile() -> TestResult {
        let Ok(helper_bin_raw) = std::env::var("BARO_LIVE_PAIR_HELPER") else {
            return Ok(());
        };
        let Ok(relay_bin_raw) = std::env::var("BARO_LIVE_PAIR_RELAY") else {
            return Ok(());
        };
        let cluster = setup_reconcile_cluster(
            &PathBuf::from(helper_bin_raw),
            &PathBuf::from(relay_bin_raw),
        )?;

        // 1. Helper starts FIRST (before any barod exists) via `open_pairing` + join + confirm.
        let opened = cluster
            .host_client
            .open_pairing(&OpenPairingRequest::default())?;
        let invite = opened.session.invite_token.ok_or("missing invite")?;
        let invite_id = opened.session.invite_id;
        let join_res = cluster.peer_client.accept_invite(&AcceptInviteRequest {
            invite,
            peer_label: Some(String::from("reconcile-viewer")),
            direct_addrs: Vec::new(),
            wait_for_decision: false,
        })?;
        let (peer_eid, sas) = wait_for_pending_sas(&cluster.host_client, &invite_id)?;
        assert_eq!(join_res.sas_code, sas);
        let _ = cluster
            .host_client
            .confirm_pairing(&invite_id, &peer_eid, &sas)?;

        let host_eid_hex = EndpointIdHex::new(&cluster.host_eid)?;
        assert!(
            cluster
                .peer_client
                .dial_baro_stream(&host_eid_hex, Some(&cluster.relay_url), &[])
                .is_err(),
            "dial before barod exists should fail with unknown service"
        );

        // 2. barod #1 boots on port A -> reconcile restarts helper with --service=port A -> dial succeeds!
        let (server1, addr1, accept1) = spawn_sim_tcp_daemon("reconcile-host-1", 100, 3)?;
        cluster.host_client.record_barod_tcp_target(addr1)?;
        assert!(cluster.host_client.reconcile_helper_for_target(addr1)?);
        verify_live_pq_hello_host(
            &cluster.peer_client,
            &host_eid_hex,
            &cluster.relay_url,
            "reconcile-host-1",
        )?;

        // 3. barod #1 stops and barod #2 boots on a NEW port B -> reconcile retargets helper -> redial succeeds!
        cluster.host_client.clear_barod_tcp_target(addr1);
        server1.shutdown();
        let _ = accept1.join();

        let (server2, addr2, accept2) = spawn_sim_tcp_daemon("reconcile-host-2", 100, 3)?;
        cluster.host_client.record_barod_tcp_target(addr2)?;
        assert!(cluster.host_client.reconcile_helper_for_target(addr2)?);
        verify_live_pq_hello_host(
            &cluster.peer_client,
            &host_eid_hex,
            &cluster.relay_url,
            "reconcile-host-2",
        )?;

        server2.shutdown();
        let _ = accept2.join();
        Ok(())
    }

    fn wait_for_pending_sas(
        host_client: &PairHelperClient,
        invite_id: &str,
    ) -> TestResult<(EndpointIdHex, baro_core::pairing::SasCode)> {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let st = host_client.status()?;
            if let Some(sess) = st
                .pending_sessions
                .iter()
                .find(|s| s.invite_id == invite_id && s.peer_id.is_some() && s.sas_code.is_some())
                && let (Some(peer), Some(sas)) = (sess.peer_id.clone(), sess.sas_code.clone())
            {
                return Ok((peer, sas));
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err("timed out waiting for live PQ TLS EKM SAS".into())
    }

    // REASON(2026-12-23): Live PQ test uses system OpenSSL CLI to mint Ed25519 rat_v1 relay tokens without adding crypto deps to barod.
    #[allow(clippy::disallowed_types)]
    fn openssl_gen_ed25519(dir: &Path) -> TestResult<(PathBuf, String)> {
        let pem = dir.join("rat_signer.pem");
        let st = std::process::Command::new("openssl")
            .args(["genpkey", "-algorithm", "ED25519", "-out"])
            .arg(&pem)
            .status()?;
        if !st.success() {
            return Err("openssl genpkey failed".into());
        }
        let out = std::process::Command::new("openssl")
            .args(["pkey", "-in"])
            .arg(&pem)
            .args(["-pubout", "-outform", "DER"])
            .output()?;
        if !out.status.success() {
            return Err("openssl pubout failed".into());
        }
        let pub_raw = out
            .stdout
            .get(out.stdout.len().saturating_sub(32)..)
            .ok_or("missing 32-byte ed25519 pubkey")?;
        let mut hex = String::with_capacity(64);
        for b in pub_raw {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        Ok((pem, hex))
    }

    // REASON(2026-12-23): Live PQ test invokes system OpenSSL CLI to sign Ed25519 rat_v1 relay access tokens.
    #[allow(clippy::disallowed_types)]
    fn mint_rat_v1(dir: &Path, pem: &Path, kid: &str, eid: &str, exp: u64) -> TestResult<String> {
        let claims = serde_json::json!({
            "v": 1,
            "kid": kid,
            "eid": eid,
            "rgn": "local",
            "exp": exp,
            "tier": "paired",
            "kbps": 2048,
        });
        let payload_b64 = base64url_nopad(&serde_json::to_vec(&claims)?);
        let signing_input = format!("rat_v1.{payload_b64}");
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let msg_path = dir.join(format!("rat-msg-{seq}.bin"));
        let sig_path = dir.join(format!("rat-sig-{seq}.bin"));
        fs::write(&msg_path, signing_input.as_bytes())?;
        let st = std::process::Command::new("openssl")
            .args(["pkeyutl", "-sign", "-inkey"])
            .arg(pem)
            .args(["-rawin", "-in"])
            .arg(&msg_path)
            .arg("-out")
            .arg(&sig_path)
            .status()?;
        if !st.success() {
            return Err("openssl ed25519 sign failed".into());
        }
        let sig = fs::read(&sig_path)?;
        if sig.len() != 64 {
            return Err("unexpected ed25519 signature length".into());
        }
        Ok(format!("{signing_input}.{}", base64url_nopad(&sig)))
    }

    fn base64url_nopad(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk.first().copied().unwrap_or(0));
            let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
            let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
            let n = (b0 << 16) | (b1 << 8) | b2;
            if let Some(&c) = TABLE.get(((n >> 18) & 0x3f) as usize) {
                out.push(char::from(c));
            }
            if let Some(&c) = TABLE.get(((n >> 12) & 0x3f) as usize) {
                out.push(char::from(c));
            }
            if chunk.len() > 1
                && let Some(&c) = TABLE.get(((n >> 6) & 0x3f) as usize)
            {
                out.push(char::from(c));
            }
            if chunk.len() > 2
                && let Some(&c) = TABLE.get((n & 0x3f) as usize)
            {
                out.push(char::from(c));
            }
        }
        out
    }

    // REASON(2026-12-23): Live PQ test spawns real `pair-net-helper` once to initialize identity.key and read its EndpointId.
    #[allow(clippy::disallowed_types)]
    fn bootstrap_helper_identity(
        helper_bin: &Path,
        sock: &Path,
        state_dir: &Path,
    ) -> TestResult<String> {
        let mut child = std::process::Command::new(helper_bin)
            .arg("--uds-path")
            .arg(sock)
            .arg("--state-dir")
            .arg(state_dir)
            .arg("--print-ready-json")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("missing helper stdout")?;
        let mut reader = io::BufReader::new(stdout);
        let mut line = String::new();
        let _ = io::BufRead::read_line(&mut reader, &mut line)?;
        let val: serde_json::Value = serde_json::from_str(&line)?;
        let eid = val
            .get("endpoint_id")
            .and_then(serde_json::Value::as_str)
            .ok_or("missing endpoint_id")?
            .to_owned();
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(sock);
        Ok(eid)
    }

    // REASON(2026-12-23): Live PQ test spawns real `pair-relay` binary.
    #[allow(clippy::disallowed_types)]
    fn spawn_live_pair_relay(
        relay_bin: &Path,
        cert_der: &Path,
        token_key: &str,
    ) -> TestResult<(std::process::Child, String)> {
        let mut child = std::process::Command::new(relay_bin)
            .arg("--dev-localhost")
            .arg("--dev-cert-out")
            .arg(cert_der)
            .arg("--token-key")
            .arg(token_key)
            .arg("--print-ready-json")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("missing relay stdout")?;
        let mut reader = io::BufReader::new(stdout);
        let mut line = String::new();
        let _ = io::BufRead::read_line(&mut reader, &mut line)?;
        let val: serde_json::Value = serde_json::from_str(&line)?;
        let relay_url = val
            .get("relay_url")
            .and_then(serde_json::Value::as_str)
            .ok_or("missing relay_url")?
            .to_owned();
        Ok((child, relay_url))
    }

    // REASON(2026-12-23): Live PQ test spawns real `pair-net-helper` binary.
    #[allow(clippy::disallowed_types)]
    fn spawn_live_pair_helper(
        helper_bin: &Path,
        uds_path: &Path,
        state_dir: &Path,
        relay_url: &str,
        auth_token: &str,
        ca_cert_der: &Path,
        baro_service_tcp: Option<SocketAddr>,
    ) -> TestResult<std::process::Child> {
        spawn_live_pair_helper_with_admin(
            helper_bin,
            uds_path,
            state_dir,
            relay_url,
            auth_token,
            ca_cert_der,
            baro_service_tcp,
            None,
        )
    }

    // REASON(2026-12-24): Live PQ E2E test spawns real `pair-net-helper` with both telemetry and admin sockets.
    #[allow(clippy::disallowed_types, clippy::too_many_arguments)]
    fn spawn_live_pair_helper_with_admin(
        helper_bin: &Path,
        uds_path: &Path,
        state_dir: &Path,
        relay_url: &str,
        auth_token: &str,
        ca_cert_der: &Path,
        baro_service_tcp: Option<SocketAddr>,
        baro_admin_sock: Option<&Path>,
    ) -> TestResult<std::process::Child> {
        let mut cmd = std::process::Command::new(helper_bin);
        cmd.arg("--uds-path")
            .arg(uds_path)
            .arg("--state-dir")
            .arg(state_dir)
            .arg("--relay-url")
            .arg(relay_url)
            .arg("--relay-auth-token")
            .arg(auth_token)
            .arg("--relay-ca-cert-der")
            .arg(ca_cert_der)
            .arg("--relay-only")
            .arg("--print-ready-json")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(addr) = baro_service_tcp {
            cmd.arg("--service")
                .arg(format!("baro-telemetry=baro_read_telemetry={addr}"));
        }
        if let Some(admin_sock) = baro_admin_sock {
            cmd.arg("--service").arg(format!(
                "baro-admin=baro_remote_config=unix:{}",
                admin_sock.display()
            ));
        }
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().ok_or("missing helper stdout")?;
        let mut reader = io::BufReader::new(stdout);
        let mut line = String::new();
        let _ = io::BufRead::read_line(&mut reader, &mut line)?;
        if !line.contains("endpoint_id") {
            let mut err_buf = String::new();
            if let Some(mut se) = child.stderr.take() {
                let _ = se.read_to_string(&mut err_buf);
            }
            return Err(
                format!("unexpected helper ready banner: `{line}` stderr: `{err_buf}`").into(),
            );
        }
        Ok(child)
    }

    struct RcCluster {
        dir: PathBuf,
        admin_sock: PathBuf,
        host_state: PathBuf,
        tcp_target: SocketAddr,
        host_eid: String,
        admin_eid: String,
        relay_url: String,
        host_client: PairHelperClient,
        admin_client: PairHelperClient,
        viewer_client: PairHelperClient,
        barod_child: std::process::Child,
        admin_helper: std::process::Child,
        viewer_helper: std::process::Child,
        relay_child: std::process::Child,
    }

    impl Drop for RcCluster {
        fn drop(&mut self) {
            let _ = self.barod_child.kill();
            let _ = self.barod_child.wait();
            let _ = self.admin_helper.kill();
            let _ = self.admin_helper.wait();
            let _ = self.viewer_helper.kill();
            let _ = self.viewer_helper.wait();
            let _ = self.relay_child.kill();
            let _ = self.relay_child.wait();
            if let Ok(raw) = fs::read_to_string(self.host_state.join("helper_runtime.json"))
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                && let Some(pid) = val.get("pid").and_then(serde_json::Value::as_u64)
            {
                // REASON(2026-12-24): Test cleanup terminates the isolated helper spawned by `barod` inside `self.dir`.
                #[allow(clippy::disallowed_types)]
                let _ = std::process::Command::new("kill")
                    .arg("-TERM")
                    .arg(pid.to_string())
                    .status();
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    struct RcEnv {
        rt_dir: PathBuf,
        cfg_dir: PathBuf,
        host_state: PathBuf,
        host_sock: PathBuf,
        policy_path: PathBuf,
        cert_der: PathBuf,
        helper_bin: PathBuf,
        relay_url: String,
        host_rat: String,
    }

    // REASON(2026-12-24): Spawns isolated real `barod` process pointing at test `RcEnv`.
    #[allow(clippy::disallowed_types)]
    fn spawn_rc_barod(env: &RcEnv) -> TestResult<(std::process::Child, PathBuf, SocketAddr)> {
        let default_sock = env.rt_dir.join("baro").join("barod.sock");
        let admin_sock = barod::server::admin_socket_path_for(&default_sock);
        let child = std::process::Command::new(env!("CARGO_BIN_EXE_barod"))
            .env("XDG_RUNTIME_DIR", &env.rt_dir)
            .env("XDG_CONFIG_HOME", &env.cfg_dir)
            .env("BARO_PAIR_HELPER_SOCK", &env.host_sock)
            .env("BARO_PAIR_STATE_DIR", &env.host_state)
            .env("BARO_DEVICE_POLICY_PATH", &env.policy_path)
            .env("BARO_PAIR_HELPER_BIN", &env.helper_bin)
            .env("BARO_PAIR_RELAY_URL", &env.relay_url)
            .env("BARO_PAIR_RELAY_AUTH_TOKEN", &env.host_rat)
            .env("BARO_PAIR_RELAY_CA_CERT_DER", &env.cert_der)
            .env("BARO_PAIR_RELAY_ONLY", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;

        let target_file = env.host_state.join("barod_tcp_target");
        let deadline = Instant::now() + Duration::from_secs(10);
        while (!default_sock.exists() || !admin_sock.exists() || !target_file.exists())
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(default_sock.exists() && admin_sock.exists() && target_file.exists());
        let tcp_target: SocketAddr = fs::read_to_string(&target_file)?.trim().parse()?;
        Ok((child, admin_sock, tcp_target))
    }

    fn mk_rc_client(
        env: &RcEnv,
        sock: PathBuf,
        state: PathBuf,
        rat: String,
        admin_path: Option<PathBuf>,
    ) -> PairHelperClient {
        PairHelperClient::new(PairHelperConfig {
            socket_path: sock,
            state_dir: state,
            policy_path: env.policy_path.clone(),
            helper_bin: Some(env.helper_bin.clone()),
            relay_url: Some(env.relay_url.clone()),
            relay_auth_token: Some(rat),
            relay_ca_cert_der: Some(env.cert_der.clone()),
            relay_only: true,
            baro_tcp_target: None,
            baro_admin_socket: admin_path,
            baro_admin_target: None,
            direct_addrs: Vec::new(),
        })
    }

    fn spawn_rc_cluster(helper_bin: &Path, relay_bin: &Path) -> TestResult<RcCluster> {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = unique_test_dir("pq-rc")?;
        let rt_dir = dir.join("rt");
        let cfg_dir = dir.join("cfg");
        let host_state = dir.join("hs");
        let admin_state = dir.join("adm");
        let viewer_state = dir.join("view");
        for p in [&rt_dir, &cfg_dir, &host_state, &admin_state, &viewer_state] {
            fs::create_dir_all(p)?;
        }
        fs::set_permissions(&rt_dir, fs::Permissions::from_mode(0o700))?;
        let policy_path = dir.join("device-policy.jsonc");
        fs::write(
            &policy_path,
            r#"{"remote_pairing_enabled": true, "allowed_scopes": ["baro_read_only", "baro_remote_config"]}"#,
        )?;
        fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o644))?;

        let (signer_pem, signer_pub_hex) = openssl_gen_ed25519(&dir)?;
        let host_eid = bootstrap_helper_identity(helper_bin, &dir.join("bh.sock"), &host_state)?;
        let admin_eid = bootstrap_helper_identity(helper_bin, &dir.join("ba.sock"), &admin_state)?;
        let viewer_eid =
            bootstrap_helper_identity(helper_bin, &dir.join("bv.sock"), &viewer_state)?;
        let exp_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_add(3_600);
        let host_rat = mint_rat_v1(&dir, &signer_pem, "k-rc", &host_eid, exp_unix)?;
        let admin_rat = mint_rat_v1(&dir, &signer_pem, "k-rc", &admin_eid, exp_unix)?;
        let viewer_rat = mint_rat_v1(&dir, &signer_pem, "k-rc", &viewer_eid, exp_unix)?;
        let cert_der = dir.join("relay-rc.der");
        let (relay_child, relay_url) =
            spawn_live_pair_relay(relay_bin, &cert_der, &format!("k-rc:{signer_pub_hex}"))?;

        let admin_uds = dir.join("a.sock");
        let viewer_uds = dir.join("v.sock");
        let admin_helper = spawn_live_pair_helper(
            helper_bin,
            &admin_uds,
            &admin_state,
            &relay_url,
            &admin_rat,
            &cert_der,
            None,
        )?;
        let viewer_helper = spawn_live_pair_helper(
            helper_bin,
            &viewer_uds,
            &viewer_state,
            &relay_url,
            &viewer_rat,
            &cert_der,
            None,
        )?;
        let env = RcEnv {
            rt_dir,
            cfg_dir,
            host_state: host_state.clone(),
            host_sock: dir.join("h.sock"),
            policy_path,
            cert_der,
            helper_bin: helper_bin.to_path_buf(),
            relay_url: relay_url.clone(),
            host_rat: host_rat.clone(),
        };
        let (barod_child, admin_sock, tcp_target) = spawn_rc_barod(&env)?;
        Ok(RcCluster {
            dir,
            admin_sock: admin_sock.clone(),
            host_state: host_state.clone(),
            tcp_target,
            host_eid,
            admin_eid,
            relay_url,
            host_client: mk_rc_client(
                &env,
                env.host_sock.clone(),
                host_state,
                host_rat,
                Some(admin_sock),
            ),
            admin_client: mk_rc_client(&env, admin_uds, admin_state, admin_rat, None),
            viewer_client: mk_rc_client(&env, viewer_uds, viewer_state, viewer_rat, None),
            barod_child,
            admin_helper,
            viewer_helper,
            relay_child,
        })
    }

    fn pair_with_scope(
        host_client: &PairHelperClient,
        peer_client: &PairHelperClient,
        scope: AccessScope,
        label: &str,
    ) -> TestResult {
        let opened = host_client.open_pairing(&OpenPairingRequest {
            scope,
            ttl_secs: 60,
            grant_ttl_secs: None,
            host_label: Some(String::from("rc-host")),
            terminal_cols: None,
            terminal_rows: None,
        })?;
        let invite_id = opened.session.invite_id.clone();
        let token = opened.session.invite_token.ok_or("missing invite")?;
        let cloned = peer_client.clone();
        let lbl = label.to_owned();
        let jh = thread::spawn(move || {
            cloned.accept_invite(&AcceptInviteRequest {
                invite: token,
                peer_label: Some(lbl),
                direct_addrs: Vec::new(),
                wait_for_decision: true,
            })
        });
        let (pid, sas) = wait_for_pending_sas(host_client, &invite_id)?;
        let grant = host_client.confirm_pairing(&invite_id, &pid, &sas)?;
        assert_eq!(grant.scope, scope);
        let acc = jh.join().map_err(|_| "accept thread panicked")??;
        assert_eq!(acc.approved, Some(true));
        Ok(())
    }

    fn verify_revocation(
        cluster: &RcCluster,
        target: &barod::remote_config::RemoteTarget,
    ) -> TestResult {
        assert!(
            cluster
                .host_client
                .revoke_peer(&EndpointIdHex::new(&cluster.admin_eid)?)?
        );
        let rev_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < rev_deadline {
            if cluster
                .admin_client
                .dial_baro_admin_stream(&target.endpoint_id, Some(&cluster.relay_url), &[])
                .is_err()
            {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        Err("revoked admin peer still dialed baro-admin".into())
    }

    #[test]
    fn live_pq_remote_config_self_restart_and_peer_isolation() -> TestResult {
        use baro_core::settings::DaemonSettings;
        use barod::remote_config::{
            RemoteConfigError, RemoteConfigInspect, RemoteTarget, inspect_remote, restart_remote,
            save_remote,
        };

        let (Some(helper_bin), Some(relay_bin)) = (
            std::env::var_os("BARO_LIVE_PAIR_HELPER").map(PathBuf::from),
            std::env::var_os("BARO_LIVE_PAIR_RELAY").map(PathBuf::from),
        ) else {
            return Ok(());
        };
        if !helper_bin.is_file() || !relay_bin.is_file() {
            return Ok(());
        }

        let cluster = spawn_rc_cluster(&helper_bin, &relay_bin)?;
        let _ = cluster
            .host_client
            .reconcile_helper_for_targets(cluster.tcp_target, Some(&cluster.admin_sock))?;
        pair_with_scope(
            &cluster.host_client,
            &cluster.admin_client,
            AccessScope::RemoteConfig,
            "admin-peer",
        )?;
        pair_with_scope(
            &cluster.host_client,
            &cluster.viewer_client,
            AccessScope::MonitoringReadOnly,
            "viewer-peer",
        )?;
        let _ = cluster
            .host_client
            .reconcile_helper_for_targets(cluster.tcp_target, Some(&cluster.admin_sock))?;

        let target = RemoteTarget {
            label: String::from("rc-host"),
            endpoint_id: EndpointIdHex::new(&cluster.host_eid)?,
            relay_url: Some(cluster.relay_url.clone()),
            direct_addrs: Vec::new(),
            expected_host_id: None,
        };
        let state_a = match inspect_remote(&cluster.admin_client, &target)? {
            RemoteConfigInspect::Authorized(s) => s,
            other @ RemoteConfigInspect::ReadOnly { .. } => {
                return Err(format!("expected Authorized for admin peer, got {other:?}").into());
            }
        };
        let initial = DaemonSettings::default();
        assert_eq!((state_a.saved, state_a.active), (initial, initial));
        let instance_1 = state_a.instance_id;

        assert!(matches!(
            inspect_remote(&cluster.viewer_client, &target)?,
            RemoteConfigInspect::ReadOnly { .. }
        ));
        let updated = DaemonSettings::new(500, 120)?;
        assert!(matches!(
            save_remote(
                &cluster.viewer_client,
                &target,
                &state_a.host_id,
                initial,
                updated
            ),
            Err(RemoteConfigError::PermissionDenied(_))
        ));
        assert!(matches!(
            save_remote(
                &cluster.admin_client,
                &target,
                &state_a.host_id,
                DaemonSettings::new(750, 300)?,
                updated
            ),
            Err(RemoteConfigError::Conflict { .. })
        ));
        let after_save = save_remote(
            &cluster.admin_client,
            &target,
            &state_a.host_id,
            initial,
            updated,
        )?;
        assert!(
            after_save.saved == updated
                && after_save.active == initial
                && after_save.restart_required
        );

        let restarted = restart_remote(&cluster.admin_client, &target, &state_a.host_id, updated)?;
        assert_ne!(restarted.state.instance_id, instance_1);
        assert_eq!(restarted.state.active, updated);
        assert!(restarted.history_discarded && restarted.samples_resumed);
        verify_live_pq_hello_host(
            &cluster.viewer_client,
            &target.endpoint_id,
            &cluster.relay_url,
            state_a.host_id.as_str(),
        )?;
        verify_revocation(&cluster, &target)
    }

    struct TcpAuthHarness {
        dir: PathBuf,
        host_eid: String,
        relay_url: String,
        host_client: PairHelperClient,
        admin_client: PairHelperClient,
        tcp_addr: SocketAddr,
        admin_target: String,
        children: Vec<std::process::Child>,
        server: DaemonServer,
        threads: Vec<thread::JoinHandle<()>>,
    }

    impl TcpAuthHarness {
        fn shutdown(mut self) {
            for mut child in self.children {
                let _ = child.kill();
                let _ = child.wait();
            }
            self.server.shutdown();
            for handle in self.threads.drain(..) {
                let _ = handle.join();
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn spawn_tcp_auth_harness(helper_bin: &Path, relay_bin: &Path) -> TestResult<TcpAuthHarness> {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = unique_test_dir("pq-tcp-auth")?;
        let policy_path = dir.join("device-policy.jsonc");
        let (host_state, admin_state) = (dir.join("hs"), dir.join("adm"));
        fs::create_dir_all(&host_state)?;
        fs::create_dir_all(&admin_state)?;
        fs::write(
            &policy_path,
            r#"{"remote_pairing_enabled": true, "allowed_scopes": ["baro_read_only", "baro_remote_config"]}"#,
        )?;
        fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o644))?;

        let server = DaemonServer::spawn(
            SimCollector::with_scenario(19, SimScenario::MlDataloader),
            DaemonConfig {
                tick_ms: 1_000,
                history_capacity: NonZeroUsize::MIN.saturating_add(899),
                remote_config: Some(barod::server::RemoteConfigRuntime {
                    settings_path: dir.join("daemon.json"),
                    persistent: true,
                    allow_restart: false,
                    policy_path: Some(policy_path.clone()),
                }),
                ..DaemonConfig::default()
            },
        )?;
        let (tcp_addr, tcp_h) = server.serve_tcp("127.0.0.1:0")?;
        let token_path = barod::server::admin_token_path_for(&dir.join("barod.sock"));
        let (admin_addr, admin_h) = server.serve_admin_tcp_authenticated(&token_path)?;
        let admin_target = format!("tcp-auth:{admin_addr};token_file={}", token_path.display());

        let (signer_pem, signer_pub_hex) = openssl_gen_ed25519(&dir)?;
        let host_eid = bootstrap_helper_identity(helper_bin, &dir.join("bh.sock"), &host_state)?;
        let admin_eid = bootstrap_helper_identity(helper_bin, &dir.join("ba.sock"), &admin_state)?;
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_add(3_600);
        let host_rat = mint_rat_v1(&dir, &signer_pem, "k-ta", &host_eid, exp)?;
        let admin_rat = mint_rat_v1(&dir, &signer_pem, "k-ta", &admin_eid, exp)?;
        let cert_der = dir.join("relay-ta.der");
        let (relay_child, relay_url) =
            spawn_live_pair_relay(relay_bin, &cert_der, &format!("k-ta:{signer_pub_hex}"))?;

        let (host_sock, admin_sock) = (dir.join("h.sock"), dir.join("a.sock"));
        let env = RcEnv {
            rt_dir: dir.clone(),
            cfg_dir: dir.join("cfg"),
            host_state: host_state.clone(),
            host_sock: host_sock.clone(),
            policy_path,
            cert_der: cert_der.clone(),
            helper_bin: helper_bin.to_path_buf(),
            relay_url: relay_url.clone(),
            host_rat: host_rat.clone(),
        };
        let host_helper = spawn_live_pair_helper(
            helper_bin,
            &host_sock,
            &host_state,
            &relay_url,
            &host_rat,
            &cert_der,
            Some(tcp_addr),
        )?;
        let admin_helper = spawn_live_pair_helper(
            helper_bin,
            &admin_sock,
            &admin_state,
            &relay_url,
            &admin_rat,
            &cert_der,
            None,
        )?;
        Ok(TcpAuthHarness {
            dir,
            host_eid,
            relay_url,
            host_client: mk_rc_client(&env, host_sock, host_state, host_rat, None),
            admin_client: mk_rc_client(&env, admin_sock, admin_state, admin_rat, None),
            tcp_addr,
            admin_target,
            children: vec![host_helper, admin_helper, relay_child],
            server,
            threads: vec![tcp_h, admin_h],
        })
    }

    #[test]
    fn live_pq_tcp_auth_remote_config_inspect_and_save() -> TestResult {
        use baro_core::settings::DaemonSettings;
        use barod::remote_config::{
            RemoteConfigInspect, RemoteTarget, inspect_remote, save_remote,
        };

        let (Some(helper_bin), Some(relay_bin)) = (
            std::env::var_os("BARO_LIVE_PAIR_HELPER").map(PathBuf::from),
            std::env::var_os("BARO_LIVE_PAIR_RELAY").map(PathBuf::from),
        ) else {
            return Ok(());
        };
        if !helper_bin.is_file() || !relay_bin.is_file() {
            return Ok(());
        }

        let harness = spawn_tcp_auth_harness(&helper_bin, &relay_bin)?;
        let res = (|| -> TestResult {
            let _ = harness
                .host_client
                .reconcile_helper_for_admin_target(harness.tcp_addr, Some(&harness.admin_target))?;
            pair_with_scope(
                &harness.host_client,
                &harness.admin_client,
                AccessScope::RemoteConfig,
                "tcp-auth-admin",
            )?;
            let target = RemoteTarget {
                label: String::from("tcp-auth-host"),
                endpoint_id: EndpointIdHex::new(&harness.host_eid)?,
                relay_url: Some(harness.relay_url.clone()),
                direct_addrs: Vec::new(),
                expected_host_id: None,
            };
            let state = match inspect_remote(&harness.admin_client, &target)? {
                RemoteConfigInspect::Authorized(s) => s,
                other @ RemoteConfigInspect::ReadOnly { .. } => {
                    return Err(format!("expected Authorized, got {other:?}").into());
                }
            };
            let initial = DaemonSettings::default();
            let updated = DaemonSettings::new(500, 120)?;
            assert_eq!((state.saved, state.active), (initial, initial));
            let after_save = save_remote(
                &harness.admin_client,
                &target,
                &state.host_id,
                initial,
                updated,
            )?;
            assert!(
                after_save.saved == updated
                    && after_save.active == initial
                    && after_save.restart_required
            );
            Ok(())
        })();
        harness.shutdown();
        res
    }

    struct DirectUxHarness {
        dir: PathBuf,
        host_state: PathBuf,
        peer_state: PathBuf,
        host_client: PairHelperClient,
        peer_client: PairHelperClient,
        server: DaemonServer,
        tcp_h: thread::JoinHandle<()>,
        admin_h: thread::JoinHandle<()>,
    }

    impl DirectUxHarness {
        fn shutdown(self) {
            cleanup_runtime_helper(&self.host_state);
            cleanup_runtime_helper(&self.peer_state);
            self.server.shutdown();
            let _ = self.tcp_h.join();
            let _ = self.admin_h.join();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn setup_direct_ux_harness(helper_bin: &Path) -> TestResult<DirectUxHarness> {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = unique_test_dir("pq-ux-direct")?;
        let policy_path = dir.join("device-policy.jsonc");
        let (host_state, peer_state) = (dir.join("hs"), dir.join("ps"));
        fs::create_dir_all(&host_state)?;
        fs::create_dir_all(&peer_state)?;
        fs::write(
            &policy_path,
            r#"{"remote_pairing_enabled": true, "allowed_scopes": ["baro_read_only", "baro_remote_config"]}"#,
        )?;
        fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o644))?;

        let server = DaemonServer::spawn(
            SimCollector::with_scenario(23, SimScenario::MlDataloader),
            DaemonConfig {
                tick_ms: 1_000,
                history_capacity: NonZeroUsize::MIN.saturating_add(899),
                remote_config: Some(barod::server::RemoteConfigRuntime {
                    settings_path: dir.join("daemon.json"),
                    persistent: true,
                    allow_restart: false,
                    policy_path: Some(policy_path.clone()),
                }),
                ..DaemonConfig::default()
            },
        )?;
        let (tcp_addr, tcp_h) = server.serve_tcp("127.0.0.1:0")?;
        let token_path = barod::server::admin_token_path_for(&dir.join("barod.sock"));
        let (admin_addr, admin_h) = server.serve_admin_tcp_authenticated(&token_path)?;
        let admin_target = format!("tcp-auth:{admin_addr};token_file={}", token_path.display());

        let mk_direct =
            |sock: PathBuf, state: PathBuf, admin: Option<String>, tcp: Option<SocketAddr>| {
                PairHelperClient::new(PairHelperConfig {
                    socket_path: sock,
                    state_dir: state,
                    policy_path: policy_path.clone(),
                    helper_bin: Some(helper_bin.to_path_buf()),
                    relay_url: None,
                    relay_auth_token: None,
                    relay_ca_cert_der: None,
                    relay_only: false,
                    baro_tcp_target: tcp.map(|a| a.to_string()),
                    baro_admin_socket: None,
                    baro_admin_target: admin,
                    direct_addrs: Vec::new(),
                })
            };

        let host_client = mk_direct(
            dir.join("h.sock"),
            host_state.clone(),
            Some(admin_target),
            Some(tcp_addr),
        );
        let peer_client = mk_direct(dir.join("p.sock"), peer_state.clone(), None, None);
        Ok(DirectUxHarness {
            dir,
            host_state,
            peer_state,
            host_client,
            peer_client,
            server,
            tcp_h,
            admin_h,
        })
    }

    #[test]
    fn live_pq_invite_direct_addrs_friendly_label_and_revoked_inspect() -> TestResult {
        use baro_core::settings::DaemonSettings;
        use baro_core::types::HostId;
        use barod::preferences::{build_paired_host_endpoint, save_accepted_pair_host_at};
        use barod::remote_config::{
            RemoteConfigInspect, inspect_remote, resolve_remote_target, save_remote,
        };

        let Some(helper_bin) = std::env::var_os("BARO_LIVE_PAIR_HELPER").map(PathBuf::from) else {
            return Ok(());
        };
        if !helper_bin.is_file() {
            return Ok(());
        }

        let h = setup_direct_ux_harness(&helper_bin)?;
        let res = (|| -> TestResult {
            let opened = h.host_client.open_pairing(&OpenPairingRequest {
                scope: AccessScope::RemoteConfig,
                ttl_secs: 60,
                grant_ttl_secs: None,
                host_label: Some(String::from("real-daemon-host")),
                terminal_cols: None,
                terminal_rows: None,
            })?;
            assert!(
                opened.session.relay_url.is_none(),
                "placeholder localhost relay must be omitted from open_pairing, got {:?}",
                opened.session.relay_url
            );
            let invite_id = opened.session.invite_id.clone();
            let invite = opened.session.invite_token.ok_or("missing invite")?;

            // Accept using ONLY the encoded invite (ZERO --direct-addr overrides).
            let peer_cloned = h.peer_client.clone();
            let jh = thread::spawn(move || {
                peer_cloned.accept_invite(&AcceptInviteRequest {
                    invite,
                    peer_label: Some(String::from("ux-viewer")),
                    direct_addrs: Vec::new(),
                    wait_for_decision: true,
                })
            });
            let (pid, sas) = wait_for_pending_sas(&h.host_client, &invite_id)?;
            let _ = h.host_client.confirm_pairing(&invite_id, &pid, &sas)?;
            let outcome = jh.join().map_err(|_| "accept thread panicked")??;
            assert_eq!(outcome.approved, Some(true));
            assert!(
                !outcome.direct_addrs.is_empty(),
                "invite must carry direct_addrs in direct mode"
            );
            assert!(
                outcome.relay_url.is_none(),
                "placeholder localhost relay must be omitted, got {:?}",
                outcome.relay_url
            );

            // Save under a friendly alias != actual daemon host_id.
            let hosts_path = h.dir.join("hosts.json");
            let alias = HostId::new("friendly-alias")?;
            let ep = build_paired_host_endpoint(&h.peer_client, &outcome, &[]);
            assert!(matches!(
                ep,
                Endpoint::Pair {
                    host_id: None,
                    relay_url: None,
                    ..
                }
            ));
            let reg = save_accepted_pair_host_at(&hosts_path, &alias, ep)?;
            let target = resolve_remote_target("friendly-alias", &reg)?;
            assert_eq!(target.expected_host_id, None);

            // Inspect and save succeed despite alias != daemon host_id.
            let state = match inspect_remote(&h.peer_client, &target)? {
                RemoteConfigInspect::Authorized(s) => s,
                other @ RemoteConfigInspect::ReadOnly { .. } => {
                    return Err(format!("expected Authorized, got {other:?}").into());
                }
            };
            assert_ne!(state.host_id.as_str(), "friendly-alias");
            let initial = DaemonSettings::default();
            let updated = DaemonSettings::new(500, 120)?;
            let saved = save_remote(&h.peer_client, &target, &state.host_id, initial, updated)?;
            assert!(saved.saved == updated && saved.restart_required);

            assert_revoked_inspect_fails_fast(&h, &target, &pid)
        })();
        h.shutdown();
        res
    }

    fn assert_revoked_inspect_fails_fast(
        h: &DirectUxHarness,
        target: &barod::remote_config::RemoteTarget,
        pid: &EndpointIdHex,
    ) -> TestResult {
        use barod::remote_config::{RemoteConfigError, inspect_remote};

        // Keep a live stream open so the peer helper caches the revocation close frame,
        // revoke on host, wait for EOF, and verify inspect_remote fails fast with PermissionDenied.
        let mut live_stream =
            h.peer_client
                .dial_baro_stream(&target.endpoint_id, None, &target.direct_addrs)?;
        let _ = live_stream.set_read_timeout(Some(Duration::from_secs(2)));
        assert!(h.host_client.revoke_peer(pid)?);
        let mut drain = [0_u8; 64];
        while matches!(live_stream.read(&mut drain), Ok(n) if n > 0) {}
        drop(live_stream);

        let started = Instant::now();
        match inspect_remote(&h.peer_client, target) {
            Err(err @ RemoteConfigError::PermissionDenied(_)) => {
                let msg = err.to_string().to_ascii_lowercase();
                assert!(
                    !msg.contains("helper rpc timed out"),
                    "revoked inspect timed out: {msg}"
                );
                assert!(
                    !msg.contains("permission denied: permission denied"),
                    "revoked inspect duplicated permission denied prefix: {msg}"
                );
                assert!(
                    started.elapsed() < Duration::from_secs(3),
                    "revoked inspect took too long: {:?}",
                    started.elapsed()
                );
                Ok(())
            }
            Err(err) => Err(format!("expected PermissionDenied after revoke, got {err}").into()),
            Ok(other) => {
                Err(format!("expected PermissionDenied after revoke, got {other:?}").into())
            }
        }
    }
}

#[cfg(unix)]
mod remote_admin_unit_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixStream;

    use baro_core::protocol::{RemoteConfigCommand, RemoteConfigReply};
    use baro_core::settings::DaemonSettings;
    use barod::server::{DaemonConfig, RemoteConfigRuntime};

    fn roundtrip_rc<S: io::Read + io::Write>(
        stream: &mut S,
        req: &ClientRequest,
    ) -> TestResult<Option<ServerMessage>> {
        write_frame(stream, req)?;
        Ok(read_frame_bounded(stream, Duration::from_secs(3), None)?)
    }

    fn rc_req(command: RemoteConfigCommand) -> ClientRequest {
        ClientRequest::RemoteConfig {
            protocol_version: PROTOCOL_VERSION,
            command,
        }
    }

    #[test]
    fn remote_admin_socket_enforces_policy_conflict_and_disables_shutdown() -> TestResult {
        let dir = unique_test_dir("rc-unit")?;
        let settings_path = dir.join("daemon.json");
        let policy_path = dir.join("device-policy.jsonc");
        let admin_sock = dir.join("barod-admin.sock");
        fs::write(
            &policy_path,
            r#"{"remote_pairing_enabled": true, "allowed_scopes": ["baro_read_only", "baro_remote_config"]}"#,
        )?;
        fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o644))?;

        let server = DaemonServer::spawn(
            SimCollector::with_scenario(13, SimScenario::MlDataloader),
            DaemonConfig {
                tick_ms: 1_000,
                history_capacity: NonZeroUsize::MIN.saturating_add(899),
                remote_config: Some(RemoteConfigRuntime {
                    settings_path,
                    persistent: true,
                    allow_restart: false,
                    policy_path: Some(policy_path.clone()),
                }),
                ..DaemonConfig::default()
            },
        )?;
        let admin_h = server.serve_admin_unix(&admin_sock)?;
        let (tcp_addr, tcp_h) = server.serve_tcp("127.0.0.1:0")?;
        let inspect = rc_req(RemoteConfigCommand::Inspect);

        let mut tcp = std::net::TcpStream::connect(tcp_addr)?;
        assert!(matches!(
            roundtrip_rc(&mut tcp, &inspect)?,
            Some(ServerMessage::RemoteConfig(
                RemoteConfigReply::Denied { .. }
            ))
        ));

        let mut adm = UnixStream::connect(&admin_sock)?;
        assert!(matches!(
            roundtrip_rc(&mut adm, &ClientRequest::Shutdown)?,
            Some(ServerMessage::Error { .. })
        ));
        let mut adm = UnixStream::connect(&admin_sock)?;
        let initial = DaemonSettings::default();
        let updated = DaemonSettings::new(500, 120)?;
        assert!(
            matches!(roundtrip_rc(&mut adm, &inspect)?, Some(ServerMessage::RemoteConfig(RemoteConfigReply::State(ref st))) if st.saved == initial)
        );
        let stale = rc_req(RemoteConfigCommand::Save {
            expected: DaemonSettings::new(750, 200)?,
            updated,
        });
        assert!(matches!(
            roundtrip_rc(&mut adm, &stale)?,
            Some(ServerMessage::RemoteConfig(
                RemoteConfigReply::Conflict { .. }
            ))
        ));
        let save = rc_req(RemoteConfigCommand::Save {
            expected: initial,
            updated,
        });
        assert!(
            matches!(roundtrip_rc(&mut adm, &save)?, Some(ServerMessage::RemoteConfig(RemoteConfigReply::State(ref st))) if st.saved == updated && st.active == initial && st.restart_required)
        );
        let restart = rc_req(RemoteConfigCommand::Restart { expected: updated });
        assert!(matches!(
            roundtrip_rc(&mut adm, &restart)?,
            Some(ServerMessage::RemoteConfig(
                RemoteConfigReply::Rejected { .. }
            ))
        ));

        fs::write(
            &policy_path,
            r#"{"remote_pairing_enabled": true, "allowed_scopes": ["baro_read_only"]}"#,
        )?;
        assert!(matches!(
            roundtrip_rc(&mut adm, &inspect)?,
            Some(ServerMessage::RemoteConfig(
                RemoteConfigReply::Denied { .. }
            ))
        ));

        server.shutdown();
        let _ = admin_h.join();
        let _ = tcp_h.join();
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}

fn decode_admin_token_hex(raw: &str) -> TestResult<[u8; 32]> {
    let trimmed = raw.trim();
    assert_eq!(trimmed.len(), 64, "token file must contain 64 hex chars");
    let mut secret = [0_u8; 32];
    let (chunks, rem) = trimmed.as_bytes().as_chunks::<2>();
    assert_eq!(rem, [] as [u8; 0]);
    for (idx, chunk) in chunks.iter().enumerate() {
        let pair = std::str::from_utf8(chunk)?;
        if let Some(slot) = secret.get_mut(idx) {
            *slot = u8::from_str_radix(pair, 16)?;
        }
    }
    Ok(secret)
}

#[test]
fn serve_admin_tcp_authenticated_enforces_token_and_privilege() -> TestResult<()> {
    use baro_core::protocol::{RemoteConfigCommand, RemoteConfigReply};
    use baro_core::settings::DaemonSettings;
    use barod::server::{DaemonConfig, DaemonServer, RemoteConfigRuntime, admin_token_path_for};
    use std::io::Write as _;

    let dir = unique_test_dir("admin-tcp-auth")?;
    let settings_path = dir.join("daemon.json");
    let policy_path = dir.join("device-policy.jsonc");
    let fake_sock = dir.join("barod.sock");
    let token_path = admin_token_path_for(&fake_sock);
    fs::write(
        &policy_path,
        r#"{"remote_pairing_enabled": true, "allowed_scopes": ["baro_read_only", "baro_remote_config"]}"#,
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o600))?;
    }

    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let config = DaemonConfig {
        preseed: sim.preseed_history(2),
        remote_config: Some(RemoteConfigRuntime {
            settings_path,
            persistent: true,
            allow_restart: false,
            policy_path: Some(policy_path),
        }),
        ..DaemonConfig::default()
    };
    let server = DaemonServer::spawn(sim, config)?;
    let (admin_addr, admin_h) = server.serve_admin_tcp_authenticated(&token_path)?;
    assert!(
        token_path.is_file(),
        "admin token file must exist while running"
    );
    let secret = decode_admin_token_hex(&fs::read_to_string(&token_path)?)?;

    let inspect = ClientRequest::RemoteConfig {
        protocol_version: baro_core::protocol::PROTOCOL_VERSION,
        command: RemoteConfigCommand::Inspect,
    };

    // Wrong 32-byte token must disconnect before replying.
    let mut wrong = std::net::TcpStream::connect(admin_addr)?;
    wrong.set_read_timeout(Some(Duration::from_secs(2)))?;
    wrong.write_all(&[0_u8; 32])?;
    wrong.flush()?;
    let _ = write_frame(&mut wrong, &inspect);
    assert!(matches!(
        read_frame_bounded::<_, ServerMessage>(&mut wrong, Duration::from_secs(2), None),
        Ok(None) | Err(_)
    ));

    // Short token must disconnect cleanly.
    let mut short = std::net::TcpStream::connect(admin_addr)?;
    short.set_read_timeout(Some(Duration::from_secs(2)))?;
    short.write_all(&[1_u8; 8])?;
    short.flush()?;
    short.shutdown(std::net::Shutdown::Write)?;
    assert!(matches!(
        read_frame_bounded::<_, ServerMessage>(&mut short, Duration::from_secs(2), None),
        Ok(None) | Err(_)
    ));

    // Valid token allows RemoteConfig::Inspect, still forbids Shutdown and PairingMutation.
    let mut authed = std::net::TcpStream::connect(admin_addr)?;
    authed.set_read_timeout(Some(Duration::from_secs(2)))?;
    authed.write_all(&secret)?;
    authed.flush()?;
    write_frame(&mut authed, &inspect)?;
    let reply = read_frame_bounded::<_, ServerMessage>(&mut authed, Duration::from_secs(2), None)?;
    assert!(matches!(
        reply,
        Some(ServerMessage::RemoteConfig(RemoteConfigReply::State(ref st)))
            if st.saved == DaemonSettings::default()
    ));

    write_frame(&mut authed, &ClientRequest::Shutdown)?;
    let sd_reply =
        read_frame_bounded::<_, ServerMessage>(&mut authed, Duration::from_secs(2), None)?;
    assert!(matches!(sd_reply, Some(ServerMessage::Error { .. })));

    let mut authed2 = std::net::TcpStream::connect(admin_addr)?;
    authed2.set_read_timeout(Some(Duration::from_secs(2)))?;
    authed2.write_all(&secret)?;
    authed2.flush()?;
    write_frame(
        &mut authed2,
        &ClientRequest::PairingMutation {
            action: String::from("confirm"),
        },
    )?;
    let pm_reply =
        read_frame_bounded::<_, ServerMessage>(&mut authed2, Duration::from_secs(2), None)?;
    assert!(matches!(pm_reply, Some(ServerMessage::Error { .. })));

    server.shutdown();
    let _ = admin_h.join();
    assert!(
        !token_path.exists(),
        "admin token file must be cleaned up on shutdown"
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn resolve_helper_binary_handles_symlink_and_libexec() -> TestResult<()> {
    let dir = unique_test_dir("resolve-helper")?;
    let helper_name = if cfg!(windows) {
        "baro-net-pair.exe"
    } else {
        "baro-net-pair"
    };
    let barod_name = if cfg!(windows) { "barod.exe" } else { "barod" };

    // Direct sibling layout.
    let sibling_dir = dir.join("direct");
    fs::create_dir_all(&sibling_dir)?;
    let direct_barod = sibling_dir.join(barod_name);
    let direct_helper = sibling_dir.join(helper_name);
    fs::write(&direct_barod, b"barod")?;
    fs::write(&direct_helper, b"helper")?;
    assert_eq!(
        barod::pairing::resolve_helper_binary_from(&direct_barod, None),
        Some(direct_helper)
    );

    // Homebrew-style `bin/barod` + `libexec/baro-net-pair` layout (via symlinked bin dir).
    #[cfg(unix)]
    {
        let cellar = dir.join("cellar");
        let bin_dir = cellar.join("bin");
        let libexec_dir = cellar.join("libexec");
        let link_dir = dir.join("opt-bin");
        fs::create_dir_all(&bin_dir)?;
        fs::create_dir_all(&libexec_dir)?;
        fs::create_dir_all(&link_dir)?;
        let real_barod = bin_dir.join(barod_name);
        let libexec_helper = libexec_dir.join(helper_name);
        let linked_barod = link_dir.join(barod_name);
        fs::write(&real_barod, b"barod")?;
        fs::write(&libexec_helper, b"helper")?;
        std::os::unix::fs::symlink(&real_barod, &linked_barod)?;
        assert_eq!(
            barod::pairing::resolve_helper_binary_from(&linked_barod, None),
            Some(fs::canonicalize(&libexec_helper)?)
        );
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
