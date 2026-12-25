#![forbid(unsafe_code)]

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use baro_core::hosts::HostRegistry;
use baro_core::pairing::{AccessScope, EndpointIdHex, PairingSession, PeerGrant, SasCode};
use baro_core::types::HostId;
use baro_tui::app::{AppState, InputMode};
use baro_tui::host_manager::{HostCommand, HostEvent, HostManagerView, PairSubMode};
use baro_tui::theme::{ThemeKind, ThemePalette};
use barod::pairing::{AcceptInviteOutcome, OpenPairingOutcome, PairAvailability, PairingStatus};
use common::{assert_no_box_corners, render_to_string};

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

const EID_HOST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const EID_PEER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn temp_dir(tag: &str) -> std::io::Result<PathBuf> {
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("baro-tui-pair-{tag}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
// REASON(2026-12-23): Black-box CLI test runs the compiled `baro` binary to assert JSON output and exact exit codes (0/1/2).
#[allow(clippy::disallowed_types)]
fn cli_pair_exit_codes_policy_disabled_and_not_supported() {
    let dir = temp_dir("cli-codes").expect("mkdir");
    let bin = env!("CARGO_BIN_EXE_baro");

    // 1. Missing helper -> `baro pair status --json` exits 0 with state = not_supported.
    let status_out = std::process::Command::new(bin)
        .args(["pair", "status", "--json"])
        .env("BARO_PAIR_HELPER_SOCK", dir.join("missing.sock"))
        .env("BARO_DEVICE_POLICY_PATH", dir.join("absent-policy.jsonc"))
        .env("PATH", &dir)
        .output()
        .expect("run status");
    assert_eq!(status_out.status.code(), Some(0));
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("valid status json");
    assert_eq!(
        status_json
            .get("availability")
            .and_then(|a| a.get("state"))
            .and_then(serde_json::Value::as_str),
        Some("not_supported")
    );

    // 2. Invalid arguments -> exit code 2!
    for args in [
        vec!["pair", "open", "--ttl", "5"],
        vec!["pair", "confirm", EID_PEER, "--sas", "12ab"],
        vec!["pair", "accept", "not-a-valid-invite"],
    ] {
        let out = std::process::Command::new(bin)
            .args(&args)
            .env("BARO_PAIR_HELPER_SOCK", dir.join("missing.sock"))
            .env("BARO_DEVICE_POLICY_PATH", dir.join("absent-policy.jsonc"))
            .env("PATH", &dir)
            .output()
            .expect("run invalid args");
        assert_eq!(out.status.code(), Some(2), "args {args:?} must exit 2");
    }

    // 3. Policy disabled -> `status --json` exits 0 (`policy_disabled`) and `open` exits 1!
    let policy_path = dir.join("device-policy.jsonc");
    fs::write(&policy_path, "{\"remote_pairing_enabled\": false}").expect("write policy");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o644)).expect("chmod");
    }
    let disabled_status = std::process::Command::new(bin)
        .args(["pair", "status", "--json"])
        .env("BARO_PAIR_HELPER_SOCK", dir.join("missing.sock"))
        .env("BARO_DEVICE_POLICY_PATH", &policy_path)
        .env("PATH", &dir)
        .output()
        .expect("run disabled status");
    assert_eq!(disabled_status.status.code(), Some(0));
    let disabled_json: serde_json::Value =
        serde_json::from_slice(&disabled_status.stdout).expect("json");
    assert_eq!(
        disabled_json
            .get("availability")
            .and_then(|a| a.get("state"))
            .and_then(serde_json::Value::as_str),
        Some("policy_disabled")
    );

    let disabled_open = std::process::Command::new(bin)
        .args(["pair", "open", "--scope", "monitoring-read-only"])
        .env("BARO_PAIR_HELPER_SOCK", dir.join("missing.sock"))
        .env("BARO_DEVICE_POLICY_PATH", &policy_path)
        .env("PATH", &dir)
        .output()
        .expect("run disabled open");
    assert_eq!(
        disabled_open.status.code(),
        Some(1),
        "policy-disabled open must exit 1"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
mod cli_flow_unix {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    fn handle_cli_mock_request(stream: &mut UnixStream, granted: &Mutex<bool>, relay_url: &str) {
        let _ = stream.set_nonblocking(false);
        let mut buf = Vec::new();
        let mut b = [0_u8; 1];
        while let Ok(1) = stream.read(&mut b) {
            if b[0] == b'\n' {
                break;
            }
            buf.push(b[0]);
        }
        let req: serde_json::Value =
            serde_json::from_slice(&buf).unwrap_or(serde_json::Value::Null);
        let method = req
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let mut is_granted = match granted.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let resp = build_cli_mock_response(method, &mut is_granted, relay_url);
        if let Ok(mut out) = serde_json::to_vec(&resp) {
            out.push(b'\n');
            let _ = stream.write_all(&out);
            let _ = stream.flush();
        }
    }

    fn build_cli_mock_response(
        method: &str,
        is_granted: &mut bool,
        relay_url: &str,
    ) -> serde_json::Value {
        match method {
            "status" => {
                let grants = if *is_granted {
                    serde_json::json!([{
                        "peer_eid": EID_PEER,
                        "label": "laptop-cli",
                        "scope": "baro_read_only",
                        "created_at_unix": 1_700_000_000_u64,
                        "expires_at_unix": null,
                        "revoked": false,
                        "verified_host_id": "laptop-cli"
                    }])
                } else {
                    serde_json::json!([])
                };
                let pending = if *is_granted {
                    serde_json::json!([])
                } else {
                    serde_json::json!([{
                        "invite_id": "inv-42",
                        "scope": "baro_read_only",
                        "reserved_by": EID_PEER,
                        "pending_sas": "482913",
                        "peer_label": "laptop-cli",
                        "expires_at_unix": 2_000_000_000_u64
                    }])
                };
                serde_json::json!({
                    "ok": true,
                    "status": 200,
                    "result": {
                        "endpoint_id": EID_HOST,
                        "endpoint_online": true,
                        "relay_url": relay_url,
                        "direct_addrs": [],
                        "policy_enabled": true,
                        "active_peers": if *is_granted { vec![EID_PEER] } else { Vec::new() },
                        "pending_invites": pending,
                        "grants": grants,
                    }
                })
            }
            "pairing.open" => serde_json::json!({
                "ok": true,
                "status": 200,
                "result": {
                    "invite_id": "inv-42",
                    "invite": "pair-invite/1:SUPER_SECRET_TOKEN_999",
                    "host_eid": EID_HOST,
                    "relay_url": relay_url,
                    "direct_addrs": []
                }
            }),
            "join" => serde_json::json!({
                "ok": true,
                "status": 200,
                "result": {
                    "invite_id": "inv-42",
                    "host_eid": EID_HOST,
                    "sas": "482913",
                    "idempotent_retry": false,
                    "approved": null,
                    "scope": null,
                    "reason": null,
                    "direct_addrs": ["192.168.1.99:51234"],
                    "relay_url": "https://localhost/"
                }
            }),
            "pairing.confirm" => {
                *is_granted = true;
                serde_json::json!({
                    "ok": true,
                    "status": 200,
                    "result": {
                        "peer_eid": EID_PEER,
                        "label": "laptop-cli",
                        "scope": "baro_read_only",
                        "created_at_unix": 1_700_000_000_u64,
                        "expires_at_unix": null,
                        "revoked": false
                    }
                })
            }
            "pairing.revoke" => {
                let was = *is_granted;
                *is_granted = false;
                serde_json::json!({ "ok": true, "status": 200, "result": { "revoked": was } })
            }
            _ => serde_json::json!({ "ok": false, "status": 404, "error": "unknown" }),
        }
    }

    // REASON(2026-12-23): Black-box CLI helper spawns `baro pair accept -` to verify stdin invite reading without secret leakage.
    #[allow(clippy::disallowed_types)]
    fn assert_stdin_accept_no_leak(
        bin: &str,
        sock_path: &std::path::Path,
        dir: &std::path::Path,
        cfg_home: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut child = std::process::Command::new(bin)
            .args(["pair", "accept", "-", "--json"])
            .env("BARO_PAIR_HELPER_SOCK", sock_path)
            .env("BARO_PAIR_STATE_DIR", dir.join("state"))
            .env("BARO_DEVICE_POLICY_PATH", dir.join("absent-policy.jsonc"))
            .env("XDG_CONFIG_HOME", cfg_home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        if let Some(mut child_in) = child.stdin.take() {
            child_in.write_all(b"pair-invite/1:STDIN_ONLY_SECRET_777\n")?;
        }
        let out = child.wait_with_output()?;
        if out.status.code() != Some(0) {
            return Err(format!("stdin accept failed: {:?}", out.status.code()).into());
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stdout.contains("STDIN_ONLY_SECRET_777") || stderr.contains("STDIN_ONLY_SECRET_777") {
            return Err("stdin invite token leaked in output".into());
        }
        Ok(())
    }

    fn assert_accept_saved_friendly_host(
        accept: &std::process::Output,
        cfg_home: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(accept.status.code(), Some(0));
        let accept_stdout = String::from_utf8_lossy(&accept.stdout);
        let accept_stderr = String::from_utf8_lossy(&accept.stderr);
        assert!(
            !accept_stdout.contains("SUPER_SECRET_TOKEN_999")
                && !accept_stderr.contains("SUPER_SECRET_TOKEN_999"),
            "accept must never leak invite token secret!"
        );
        assert!(accept_stdout.contains("482913"));
        let accept_json: serde_json::Value = serde_json::from_slice(&accept.stdout)?;
        assert_eq!(
            accept_json
                .get("direct_addrs")
                .and_then(serde_json::Value::as_array)
                .map(|arr| arr
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()),
            Some(vec!["192.168.1.99:51234"])
        );

        let saved_hosts = fs::read_to_string(cfg_home.join("baro").join("hosts.json"))?;
        assert!(saved_hosts.contains("ws-paired"));
        assert!(saved_hosts.contains("127.0.0.1:41234"));
        assert!(saved_hosts.contains("192.168.1.99:51234"));
        assert!(
            !saved_hosts.contains("host_id=ws-paired")
                && !saved_hosts.contains(r#""host_id": "ws-paired""#)
                && !saved_hosts.contains(r#""host_id":"ws-paired""#),
            "friendly --save-host must not stamp label into host_id: {saved_hosts}"
        );
        assert!(
            !saved_hosts.contains("localhost"),
            "placeholder https://localhost/ relay must not be persisted: {saved_hosts}"
        );
        Ok(())
    }

    fn assert_status_pending_relay(
        status_out: &std::process::Output,
        expected: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(status_out.status.code(), Some(0));
        let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout)?;
        let expected_val = expected.map(|url| serde_json::Value::String(String::from(url)));
        assert_eq!(status_json.get("relay_url"), expected_val.as_ref());
        let pending = status_json
            .get("pending_sessions")
            .and_then(serde_json::Value::as_array)
            .ok_or("missing pending_sessions array")?;
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending.first().and_then(|s| s.get("relay_url")),
            expected_val.as_ref()
        );
        Ok(())
    }

    #[test]
    // REASON(2026-12-23): Black-box CLI test exercises full `baro pair` JSON flow against an isolated local fake UDS helper.
    #[allow(clippy::disallowed_types)]
    fn cli_pair_full_json_flow_without_secret_leakage() {
        let dir = temp_dir("cli-flow").expect("mkdir");
        let sock_path = dir.join("fake-helper.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind uds");
        listener.set_nonblocking(true).expect("nonblock");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let granted = Arc::new(Mutex::new(false));
        let granted_t = Arc::clone(&granted);

        let server_thread = thread::spawn(move || {
            while !stop_t.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        handle_cli_mock_request(&mut s, &granted_t, "https://relay.example.com/");
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let bin = env!("CARGO_BIN_EXE_baro");
        let cfg_home = dir.join("cfg");
        let run_cli = |args: &[&str]| {
            std::process::Command::new(bin)
                .args(args)
                .env("BARO_PAIR_HELPER_SOCK", &sock_path)
                .env("BARO_PAIR_STATE_DIR", dir.join("state"))
                .env("BARO_DEVICE_POLICY_PATH", dir.join("absent-policy.jsonc"))
                .env("XDG_CONFIG_HOME", &cfg_home)
                .output()
                .expect("run baro")
        };

        let open = run_cli(&["pair", "open", "--ttl", "120", "--json"]);
        assert_eq!(open.status.code(), Some(0));
        let open_json: serde_json::Value = serde_json::from_slice(&open.stdout).expect("open json");
        assert_eq!(
            open_json
                .get("invite_id")
                .and_then(serde_json::Value::as_str),
            Some("inv-42")
        );
        assert_eq!(
            open_json
                .get("relay_url")
                .and_then(serde_json::Value::as_str),
            Some("https://relay.example.com/")
        );
        let status_before = run_cli(&["pair", "status", "--json"]);
        assert_status_pending_relay(&status_before, Some("https://relay.example.com/"))
            .expect("status relay");

        let accept = run_cli(&[
            "pair",
            "accept",
            "pair-invite/1:SUPER_SECRET_TOKEN_999",
            "--direct-addr",
            "127.0.0.1:41234",
            "--save-host",
            "ws-paired",
            "--json",
        ]);
        assert_accept_saved_friendly_host(&accept, &cfg_home).expect("accept saved host");

        assert_stdin_accept_no_leak(bin, &sock_path, &dir, &cfg_home).expect("stdin accept");

        let confirm = run_cli(&[
            "pair",
            "confirm",
            "bbbbbbbbbb",
            "--sas",
            "482 913",
            "--json",
        ]);
        assert_eq!(confirm.status.code(), Some(0));

        let grants = run_cli(&["pair", "grants", "--json"]);
        assert_eq!(grants.status.code(), Some(0));
        let grants_json: serde_json::Value =
            serde_json::from_slice(&grants.stdout).expect("grants json");
        assert_eq!(
            grants_json
                .get("grants")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(1)
        );

        let revoke = run_cli(&["pair", "revoke", "bbbbbbbbbb", "--json"]);
        assert_eq!(revoke.status.code(), Some(0));
        let revoke_json: serde_json::Value =
            serde_json::from_slice(&revoke.stdout).expect("revoke json");
        assert_eq!(
            revoke_json
                .get("revoked")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );

        stop.store(true, Ordering::Release);
        let _ = server_thread.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    // REASON(2026-12-25): Black-box CLI regression test verifies placeholder localhost relays are omitted on open and status.
    #[allow(clippy::disallowed_types)]
    fn cli_omits_placeholder_localhost_relay_on_open_and_status() {
        let dir = temp_dir("cli-placeholder-relay").expect("mkdir");
        let sock_path = dir.join("fake-helper.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind uds");
        listener.set_nonblocking(true).expect("nonblock");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let granted = Arc::new(Mutex::new(false));
        let granted_t = Arc::clone(&granted);

        let server_thread = thread::spawn(move || {
            while !stop_t.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        handle_cli_mock_request(&mut s, &granted_t, "https://localhost/");
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let bin = env!("CARGO_BIN_EXE_baro");
        let cfg_home = dir.join("cfg");
        let run_cli = |args: &[&str]| {
            std::process::Command::new(bin)
                .args(args)
                .env("BARO_PAIR_HELPER_SOCK", &sock_path)
                .env("BARO_PAIR_STATE_DIR", dir.join("state"))
                .env("BARO_DEVICE_POLICY_PATH", dir.join("absent-policy.jsonc"))
                .env("XDG_CONFIG_HOME", &cfg_home)
                .output()
                .expect("run baro")
        };

        let open = run_cli(&["pair", "open", "--ttl", "120", "--json"]);
        assert_eq!(open.status.code(), Some(0));
        let open_json: serde_json::Value = serde_json::from_slice(&open.stdout).expect("open json");
        assert_eq!(open_json.get("relay_url"), Some(&serde_json::Value::Null));

        let status_json_out = run_cli(&["pair", "status", "--json"]);
        assert_status_pending_relay(&status_json_out, None).expect("status placeholder relay");

        let status_text = run_cli(&["pair", "status"]);
        assert_eq!(status_text.status.code(), Some(0));
        let text = String::from_utf8_lossy(&status_text.stdout);
        assert!(!text.contains("https://localhost/"), "{text}");
        assert!(!text.contains("Relay:"), "{text}");

        stop.store(true, Ordering::Release);
        let _ = server_thread.join();
        let _ = fs::remove_dir_all(&dir);
    }
}

fn open_pair_view_state() -> AppState {
    let mut state = AppState::with_palette(ThemePalette::from_kind(ThemeKind::Dark));
    state.handle_key(key(KeyCode::Char('h')));
    state.handle_key(key(KeyCode::Char('m')));
    assert_eq!(state.input_mode, InputMode::HostManager);
    let _ = state.take_host_command();
    state.apply_host_event(HostEvent::Reloaded(Ok(HostRegistry::default())));

    let list_58 = render_to_string(&state, 58, 24);
    assert_no_box_corners(&list_58);
    assert!(list_58.contains("[p]Pair"));

    state.handle_key(key(KeyCode::Char('p')));
    assert_eq!(state.take_host_command(), Some(HostCommand::PairRefresh));
    state
}

#[test]
fn tui_58_col_pair_handles_not_supported_and_policy_disabled() {
    let mut state = open_pair_view_state();

    state.apply_host_event(HostEvent::PairStatusLoaded(Ok(PairingStatus {
        availability: PairAvailability::NotSupported {
            reason: String::from("baro-net-pair not installed"),
        },
        policy_enabled: true,
        policy_path: String::from("/etc/baro/device-policy.jsonc"),
        policy_error: None,
        helper_available: false,
        endpoint_online: false,
        endpoint_id: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        grants: Vec::new(),
        pending_sessions: Vec::new(),
    })));
    let ns_58 = render_to_string(&state, 58, 24);
    assert_no_box_corners(&ns_58);
    assert!(ns_58.contains("Not supported"));
    assert_no_box_corners(&render_to_string(&state, 45, 12));

    state.handle_key(key(KeyCode::Char('o')));
    assert_eq!(state.take_host_command(), None);

    state.apply_host_event(HostEvent::PairStatusLoaded(Ok(PairingStatus {
        availability: PairAvailability::PolicyDisabled {
            reason: String::from("remote_pairing_enabled is false"),
        },
        policy_enabled: false,
        policy_path: String::from("/etc/baro/device-policy.jsonc"),
        policy_error: None,
        helper_available: true,
        endpoint_online: false,
        endpoint_id: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        grants: Vec::new(),
        pending_sessions: Vec::new(),
    })));
    let pd_58 = render_to_string(&state, 58, 24);
    assert_no_box_corners(&pd_58);
    assert!(pd_58.contains("Disabled by policy"));
}

fn sample_online_pair_status(
    host_eid: &EndpointIdHex,
    peer_eid: &EndpointIdHex,
    sas: &SasCode,
) -> PairingStatus {
    PairingStatus {
        availability: PairAvailability::Online,
        policy_enabled: true,
        policy_path: String::from("/etc/baro/device-policy.jsonc"),
        policy_error: None,
        helper_available: true,
        endpoint_online: true,
        endpoint_id: Some(host_eid.clone()),
        relay_url: Some(String::from("https://relay.example.com/")),
        direct_addrs: Vec::new(),
        grants: vec![PeerGrant {
            peer_id: peer_eid.clone(),
            label: Some(String::from("mbp-gui")),
            scope: AccessScope::MonitoringReadOnly,
            created_at_unix: 1_700_000_000,
            expires_at_unix: None,
            verified_host_id: HostId::new("mbp-m4").ok(),
            revoked: false,
        }],
        pending_sessions: vec![PairingSession {
            invite_id: String::from("inv-99"),
            invite_token: None,
            scope: AccessScope::MonitoringReadOnly,
            peer_id: Some(peer_eid.clone()),
            peer_label: Some(String::from("work-laptop")),
            sas_code: Some(sas.clone()),
            expires_at_unix: 2_000_000_000,
            relay_url: None,
            qr_text: None,
            qr_error: None,
        }],
    }
}

#[test]
fn tui_58_col_pair_open_confirm_reject_and_revoke_flows() {
    let mut state = open_pair_view_state();
    let host_eid = EndpointIdHex::new(EID_HOST).expect("host");
    let peer_eid = EndpointIdHex::new(EID_PEER).expect("peer");
    let sas = SasCode::parse("482913").expect("sas");

    state.apply_host_event(HostEvent::PairStatusLoaded(Ok(sample_online_pair_status(
        &host_eid, &peer_eid, &sas,
    ))));

    let online_58 = render_to_string(&state, 58, 24);
    assert_no_box_corners(&online_58);
    assert!(online_58.contains("482 913"));
    assert!(online_58.contains("mbp-gui"));

    state.handle_key(key(KeyCode::Char('o')));
    assert_eq!(
        state.take_host_command(),
        Some(HostCommand::PairOpen {
            scope: AccessScope::MonitoringReadOnly,
            ttl_secs: 300,
        })
    );
    state.apply_host_event(HostEvent::PairOpened(Ok(OpenPairingOutcome {
        session: PairingSession {
            invite_id: String::from("inv-100"),
            invite_token: Some(String::from("pair-invite/1:TESTINVITE")),
            scope: AccessScope::MonitoringReadOnly,
            peer_id: None,
            peer_label: None,
            sas_code: None,
            expires_at_unix: 2_000_000_000,
            relay_url: None,
            qr_text: None,
            qr_error: None,
        },
        host_endpoint_id: host_eid,
        direct_addrs: vec![String::from("192.168.1.20:51234")],
    })));
    assert_eq!(state.take_host_command(), Some(HostCommand::PairRefresh));
    let opened_58 = render_to_string(&state, 58, 24);
    assert_no_box_corners(&opened_58);
    assert!(opened_58.contains("pair-invite/1:TESTINVITE"));
    assert!(opened_58.contains("192.168.1.20:51234"));

    state.handle_key(key(KeyCode::Char('c')));
    assert_eq!(
        state.take_host_command(),
        Some(HostCommand::PairConfirm {
            invite_id: String::from("inv-99"),
            peer_id: peer_eid.clone(),
            sas,
        })
    );
    state.apply_host_event(HostEvent::PairActionDone {
        summary: String::from("Confirmed."),
        status: Err(String::new()),
    });

    state.handle_key(key(KeyCode::Char('x')));
    assert_eq!(
        state.take_host_command(),
        Some(HostCommand::PairReject {
            invite_id: String::from("inv-99"),
        })
    );
    state.apply_host_event(HostEvent::PairActionDone {
        summary: String::from("Rejected."),
        status: Err(String::new()),
    });

    state.handle_key(key(KeyCode::Char('j')));
    state.handle_key(key(KeyCode::Char('r')));
    assert!(matches!(
        &state.host_manager.view,
        HostManagerView::Pair(p) if matches!(p.mode, PairSubMode::ConfirmRevoke { .. })
    ));
    assert_no_box_corners(&render_to_string(&state, 58, 24));
    state.handle_key(key(KeyCode::Char('y')));
    assert_eq!(
        state.take_host_command(),
        Some(HostCommand::PairRevoke { peer_id: peer_eid })
    );
}

#[test]
fn tui_58_col_pair_accept_invite_and_esc_unwind() {
    let mut state = open_pair_view_state();
    let host_eid = EndpointIdHex::new(EID_HOST).expect("host");
    let peer_eid = EndpointIdHex::new(EID_PEER).expect("peer");
    let sas = SasCode::parse("482913").expect("sas");
    state.apply_host_event(HostEvent::PairStatusLoaded(Ok(sample_online_pair_status(
        &host_eid, &peer_eid, &sas,
    ))));

    state.handle_key(key(KeyCode::Char('i')));
    for ch in "pair-invite/1:ACCEPTME".chars() {
        state.handle_key(key(KeyCode::Char(ch)));
    }
    state.handle_key(key(KeyCode::Tab));
    for ch in "viewer-box".chars() {
        state.handle_key(key(KeyCode::Char(ch)));
    }
    state.handle_key(key(KeyCode::Tab));
    for ch in "192.168.1.20:51234".chars() {
        state.handle_key(key(KeyCode::Char(ch)));
    }
    state.handle_key(key(KeyCode::Tab));
    for ch in "paired-ws".chars() {
        state.handle_key(key(KeyCode::Char(ch)));
    }
    assert_no_box_corners(&render_to_string(&state, 58, 24));
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(
        state.take_host_command(),
        Some(HostCommand::PairAccept {
            invite: String::from("pair-invite/1:ACCEPTME"),
            peer_label: Some(String::from("viewer-box")),
            direct_addrs: vec![String::from("192.168.1.20:51234")],
            save_host: Some(String::from("paired-ws")),
        })
    );
    let mut updated_reg = HostRegistry::default();
    updated_reg.upsert_by_host_id(
        &HostId::new("paired-ws").expect("id"),
        HostId::new("paired-ws").expect("id"),
        vec![
            baro_core::hosts::Endpoint::parse(&format!(
                "pair://{EID_HOST}?addr=192.168.1.20:51234"
            ))
            .expect("pair ep"),
        ],
        None,
    );
    state.apply_host_event(HostEvent::PairAccepted {
        outcome: Ok(AcceptInviteOutcome {
            invite_id: String::from("inv-join"),
            host_endpoint_id: host_eid.clone(),
            sas_code: sas.clone(),
            idempotent_retry: false,
            approved: None,
            scope: None,
            reason: None,
            direct_addrs: Vec::new(),
            relay_url: None,
        }),
        hosts: Some(updated_reg),
        save_error: None,
    });
    // Must stay inside Pair view (NEVER kick out to List via HostCommand::Reload) so user sees SAS!
    assert_eq!(state.take_host_command(), None);
    assert!(matches!(state.host_manager.view, HostManagerView::Pair(_)));
    assert_eq!(state.host_manager.registry.list().len(), 1);
    let post_accept_58 = render_to_string(&state, 58, 24);
    assert_no_box_corners(&post_accept_58);
    assert!(post_accept_58.contains("482 913"));

    // Save error must ALSO keep Pair view open and show BOTH 6-digit SAS and save failure!
    state.apply_host_event(HostEvent::PairAccepted {
        outcome: Ok(AcceptInviteOutcome {
            invite_id: String::from("inv-join-2"),
            host_endpoint_id: host_eid,
            sas_code: sas,
            idempotent_retry: false,
            approved: None,
            scope: None,
            reason: None,
            direct_addrs: Vec::new(),
            relay_url: None,
        }),
        hosts: None,
        save_error: Some(String::from("disk full")),
    });
    assert!(matches!(state.host_manager.view, HostManagerView::Pair(_)));
    let banner = state
        .host_manager
        .banner
        .as_ref()
        .map_or("", |b| b.text.as_str());
    assert!(banner.contains("482 913") && banner.contains("disk full"));

    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.host_manager.view, HostManagerView::List);
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
}

#[test]
fn tui_header_renders_active_stale_gap_cleanly_at_58_cols() {
    use baro_core::collector::Collector as _;
    use baro_core::pairing::{GapReason, StaleGapMarker};
    use baro_core::sim::{SimCollector, SimScenario};
    use barod::client::PeerUpdate;

    let mut sim = SimCollector::with_scenario(3, SimScenario::MlDataloader);
    let preseed = sim.preseed_history(3);
    let latest_ts = preseed.last().map_or(60_000, |s| s.timestamp_ms);
    let mut state = AppState::with_history(preseed, ThemePalette::from_kind(ThemeKind::Dark));
    state.apply_peer_update(PeerUpdate::StaleGap {
        host_idx: 0,
        gap: StaleGapMarker {
            from_ts_ms: latest_ts.saturating_sub(30_000),
            to_ts_ms: latest_ts,
            reason: GapReason::SystemSuspendWake,
        },
    });
    assert_eq!(state.active_stale_gaps().len(), 1);
    let narrow = render_to_string(&state, 58, 24);
    assert_no_box_corners(&narrow);
    assert!(narrow.contains("Gap 30s"));
    let wide = render_to_string(&state, 110, 28);
    assert_no_box_corners(&wide);
    assert!(wide.contains("Live · gap 30s"));

    // Once healthy samples advance past the 60s recency window, the header returns cleanly to "Live".
    let mut later_snap = sim.collect().expect("sim collect");
    later_snap.timestamp_ms = latest_ts.saturating_add(70_000);
    state.push_snapshot(later_snap);
    let expired = render_to_string(&state, 110, 28);
    assert!(!expired.contains("gap 30s"));
    assert!(expired.contains("Live"));
}
