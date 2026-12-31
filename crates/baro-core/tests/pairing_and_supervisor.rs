#![forbid(unsafe_code)]

use proptest::prelude::*;

use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::pairing::{
    AccessScope, ConnectionSupervisorState, DataFreshness, DevicePolicy, EndpointIdHex, GapReason,
    PairingSession, PeerCapability, PeerGrant, PolicyParseError, RouteKind, SasCode,
    StaleGapMarker, SupervisorAction, SupervisorConfig, SupervisorEvent, TransportHealth,
    sanitize_untrusted_display_text,
};
use baro_core::types::HostId;

const EID_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const EID_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

#[test]
fn endpoint_pair_parses_normalizes_displays_and_serde_round_trips() {
    let upper = EID_A.to_ascii_uppercase();
    let uri = format!(
        "pair://{upper}?relay=https://eu1.relay.example.com/&host_id=ws-ml&addr=192.168.1.20:51234"
    );
    let parsed = Endpoint::parse(&uri).expect("valid pair uri");
    assert_eq!(
        parsed,
        Endpoint::Pair {
            endpoint_id: EID_A.to_owned(),
            relay_url: Some(String::from("https://eu1.relay.example.com/")),
            host_id: Some(String::from("ws-ml")),
            direct_addrs: vec![String::from("192.168.1.20:51234")],
        }
    );

    let displayed = parsed.to_string();
    assert_eq!(
        displayed,
        format!(
            "pair://{EID_A}?relay=https://eu1.relay.example.com/&host_id=ws-ml&addr=192.168.1.20:51234"
        )
    );
    assert_eq!(Endpoint::parse(&displayed).expect("reparse"), parsed);

    // Reverse query parameter order also parses identically.
    let reversed = format!(
        "pair://{EID_A}?addr=192.168.1.20:51234&host_id=ws-ml&relay=https://eu1.relay.example.com/"
    );
    assert_eq!(Endpoint::parse(&reversed).expect("reversed"), parsed);

    // Bare pair://<eid> without query parameters.
    let bare = Endpoint::parse(&format!("pair://{EID_A}")).expect("bare pair");
    assert_eq!(bare.to_string(), format!("pair://{EID_A}"));

    // JSON serde round-trip (and uppercase normalization on deserialize).
    let json = serde_json::to_string(&parsed).expect("serialize");
    let decoded: Endpoint = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(decoded, parsed);

    let upper_json = format!(r#"{{"Pair":{{"endpoint_id":"{upper}"}}}}"#);
    let normalized: Endpoint = serde_json::from_str(&upper_json).expect("normalize hex");
    assert_eq!(
        normalized,
        Endpoint::Pair {
            endpoint_id: EID_A.to_owned(),
            relay_url: None,
            host_id: None,
            direct_addrs: Vec::new(),
        }
    );
}

#[test]
fn endpoint_pair_rejects_malformed_ids_relays_and_queries() {
    let invalid_cases = [
        "pair://",
        "pair://not-hex",
        "pair://0123456789abcdef",
        "pair://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg",
        &format!("pair://{EID_A}?"),
        &format!("pair://{EID_A}?unknown=1"),
        &format!("pair://{EID_A}?relay=ftp://bad.example.com"),
        &format!("pair://{EID_A}?relay=https://bad.example.com&relay=https://dup.example.com"),
        &format!("pair://{EID_A}?relay=https://bad.example.com:0"),
        &format!("pair://{EID_A}?host_id=ws-1&host_id=ws-2"),
        &format!("pair://{EID_A}?host_id="),
        &format!("pair://{EID_A}?addr=not-a-socket"),
        &format!("pair://{EID_A}?addr=127.0.0.1:0"),
    ];
    for case in invalid_cases {
        assert!(
            Endpoint::parse(case).is_err(),
            "expected error for invalid pair URI `{case}`"
        );
    }

    let bad_json = r#"{"Pair":{"endpoint_id":"short"}}"#;
    assert!(serde_json::from_str::<Endpoint>(bad_json).is_err());
}

#[test]
fn host_registry_deduplicates_by_stable_host_id_and_orders_routes() {
    let mut reg = HostRegistry::default();
    let ws_id = HostId::new("ws-fedora").expect("id");

    // Existing entry discovered via SSH and public TCP first.
    reg.upsert(HostEntry {
        label: ws_id.clone(),
        endpoints: vec![
            Endpoint::parse("ssh://matt@ws-fedora").expect("ssh"),
            Endpoint::parse("tcp://203.0.113.20:47621").expect("public tcp"),
        ],
        icon: None,
    });

    // Pair route + Tailscale/LAN + Unix socket arrive for the exact same stable host_id.
    reg.upsert_by_host_id(
        &ws_id,
        HostId::new("ws-pair-alias").expect("alias"),
        vec![
            Endpoint::parse(&format!("pair://{EID_A}?relay=https://relay.example.com/"))
                .expect("pair"),
            Endpoint::parse("tcp://ws-fedora.ts.net:47621").expect("tailscale"),
            Endpoint::parse("tcp://10.0.0.12:47621").expect("lan"),
            Endpoint::parse("unix:///run/user/1000/baro/barod.sock").expect("unix"),
            Endpoint::parse("ssh://matt@ws-fedora").expect("dup ssh"),
        ],
        Some(String::from("gpu")),
    );

    assert_eq!(reg.list().len(), 1, "entries must deduplicate by host_id");
    let entry = reg.list().first().expect("single entry");
    assert_eq!(entry.stable_host_id(), "ws-fedora");
    assert_eq!(entry.icon.as_deref(), Some("gpu"));

    // Verify canonical priority order: unix -> tailnet/LAN -> pair -> other tcp -> ssh.
    let priorities: Vec<u8> = entry
        .endpoints
        .iter()
        .map(Endpoint::route_priority)
        .collect();
    assert_eq!(priorities, vec![0, 1, 1, 2, 3, 4]);
    assert!(matches!(entry.endpoints.first(), Some(Endpoint::Unix(_))));
    assert!(matches!(
        entry.endpoints.get(3),
        Some(Endpoint::Pair {
            host_id: Some(hid),
            ..
        }) if hid == "ws-fedora"
    ));
    assert!(matches!(entry.endpoints.last(), Some(Endpoint::Ssh { .. })));

    // Second entry with different label but identical Pair host_id also collapses on deduplicate.
    reg.hosts.push(HostEntry {
        label: HostId::new("duplicate-ws").expect("dup"),
        endpoints: vec![
            Endpoint::parse(&format!("pair://{EID_B}?host_id=ws-fedora")).expect("pair b"),
        ],
        icon: None,
    });
    reg.deduplicate_by_host_id();
    assert_eq!(reg.list().len(), 1);
}

#[test]
fn host_registry_upsert_paired_label_preserves_host_id_and_merges_addrs() {
    let mut reg = HostRegistry::default();
    let mac_alias = HostId::new("mac-peer").expect("alias");
    let renamed_alias = HostId::new("mbp-desk").expect("renamed");
    let verified_id = HostId::new("Matthews-MacBook-Pro").expect("verified");

    // Initial accept leaves host_id None even when saved under a friendly label.
    reg.upsert_paired_label(
        mac_alias.clone(),
        Endpoint::Pair {
            endpoint_id: EID_A.to_owned(),
            relay_url: Some(String::from("https://relay.one.example.com/")),
            host_id: None,
            direct_addrs: vec![
                String::from("192.168.1.10:5000"),
                String::from("192.168.1.11:5000"),
            ],
        },
    );
    assert_eq!(reg.list().len(), 1);
    let first = reg.get("mac-peer").expect("mac-peer");
    assert!(matches!(
        first.endpoints.as_slice(),
        [Endpoint::Pair {
            endpoint_id,
            host_id: None,
            direct_addrs,
            ..
        }] if endpoint_id == EID_A && direct_addrs == &vec!["192.168.1.10:5000", "192.168.1.11:5000"]
    ));

    // Pin a verified host_id on the existing entry, then re-pair under a new friendly label
    // with host_id: None and fresh addresses (including > 8 total across old + new).
    if let Some(Endpoint::Pair { host_id, .. }) =
        reg.hosts.first_mut().and_then(|e| e.endpoints.first_mut())
    {
        *host_id = Some(verified_id.as_str().to_owned());
    }
    let fresh_addrs: Vec<String> = (20..26).map(|n| format!("10.0.0.{n}:5000")).collect();
    reg.upsert_paired_label(
        renamed_alias,
        Endpoint::Pair {
            endpoint_id: EID_A.to_owned(),
            relay_url: None,
            host_id: None,
            direct_addrs: fresh_addrs.clone(),
        },
    );
    assert_eq!(reg.list().len(), 1, "must not duplicate endpoint_id");
    assert!(reg.get("mac-peer").is_none());
    let updated = reg.get("mbp-desk").expect("mbp-desk");
    assert!(matches!(
        updated.endpoints.as_slice(),
        [Endpoint::Pair {
            relay_url: Some(relay),
            host_id: Some(hid),
            direct_addrs,
            ..
        }] if relay == "https://relay.one.example.com/"
            && hid == "Matthews-MacBook-Pro"
            && direct_addrs.len() == 8
            && direct_addrs.get(..6) == Some(fresh_addrs.as_slice())
            && direct_addrs.get(6).map(String::as_str) == Some("192.168.1.10:5000")
            && direct_addrs.get(7).map(String::as_str) == Some("192.168.1.11:5000")
    ));

    // A 10-address merge caps cleanly at 8 with fresh entries first.
    let overflow_addrs: Vec<String> = (1..=7).map(|n| format!("172.16.0.{n}:5000")).collect();
    reg.upsert_paired_label(
        HostId::new("mbp-desk").expect("id"),
        Endpoint::Pair {
            endpoint_id: EID_A.to_owned(),
            relay_url: Some(String::from("https://relay.two.example.com/")),
            host_id: None,
            direct_addrs: overflow_addrs.clone(),
        },
    );
    let capped = reg.get("mbp-desk").expect("capped");
    assert!(matches!(
        capped.endpoints.as_slice(),
        [Endpoint::Pair {
            relay_url: Some(relay),
            host_id: Some(hid),
            direct_addrs,
            ..
        }] if relay == "https://relay.two.example.com/"
            && hid == "Matthews-MacBook-Pro"
            && direct_addrs.len() == 8
            && direct_addrs.get(..7) == Some(overflow_addrs.as_slice())
            && direct_addrs.get(7).map(String::as_str) == Some("10.0.0.20:5000")
    ));
}

#[test]
fn pairing_keeps_an_inactive_host_with_imported_routes_inactive() {
    let id = |label: &str| HostId::new(label).expect("id");
    let pair = || Endpoint::parse(&format!("pair://{EID_A}")).expect("pair");
    let imported = |uris: &[&str]| {
        let mut reg = HostRegistry::default();
        reg.upsert(HostEntry {
            label: id("lab"),
            endpoints: uris
                .iter()
                .map(|uri| Endpoint::parse(uri).expect("uri"))
                .collect(),
            icon: None,
        });
        reg.mark_inactive("lab");
        reg
    };

    let mut by_label = imported(&["tcp://10.0.0.5:47621"]);
    by_label.upsert_paired_label(id("lab"), pair());
    assert!(by_label.is_inactive("lab"));
    assert_eq!(by_label.active_registry().list(), []);
    assert!(by_label.validate().is_ok());

    // Matching by endpoint id renames the entry, and inactivity follows the new label.
    by_label.upsert_paired_label(id("bench"), pair());
    assert!(by_label.is_inactive("bench") && !by_label.is_inactive("lab"));
    assert!(by_label.validate().is_ok());

    let mut by_host_id = imported(&["ssh://me@lab"]);
    by_host_id.upsert_by_host_id(&id("lab"), id("lab"), vec![pair()], None);
    assert!(by_host_id.is_inactive("lab"));

    // With only paired routes left there is nothing unreviewed, so pairing enables the host.
    let mut paired_only = imported(&[&format!("pair://{EID_B}")]);
    paired_only.upsert_paired_label(id("lab"), pair());
    assert!(!paired_only.is_inactive("lab"));
}

#[test]
fn host_registry_upsert_paired_label_rekeys_and_resolves_collisions() {
    let mut reg = HostRegistry::default();
    reg.upsert_paired_label(
        HostId::new("mbp-desk").expect("id"),
        Endpoint::Pair {
            endpoint_id: EID_A.to_owned(),
            relay_url: Some(String::from("https://relay.one.example.com/")),
            host_id: Some(String::from("Matthews-MacBook-Pro")),
            direct_addrs: vec![String::from("192.168.1.10:5000")],
        },
    );
    // Re-pairing the same label with a new endpoint_id replaces the stale Pair route (keeping non-Pair routes).
    if let Some(entry) = reg.hosts.first_mut() {
        entry
            .endpoints
            .push(Endpoint::parse("ssh://matt@mbp-desk").expect("ssh"));
    }
    reg.upsert_paired_label(
        HostId::new("mbp-desk").expect("id"),
        Endpoint::Pair {
            endpoint_id: EID_B.to_owned(),
            relay_url: None,
            host_id: None,
            direct_addrs: vec![String::from("192.168.1.77:51234")],
        },
    );
    let rekeyed = reg.get("mbp-desk").expect("rekeyed");
    assert!(matches!(
        rekeyed.endpoints.as_slice(),
        [
            Endpoint::Pair {
                endpoint_id,
                host_id: None,
                direct_addrs,
                ..
            },
            Endpoint::Ssh { .. }
        ] if endpoint_id == EID_B && direct_addrs == &vec![String::from("192.168.1.77:51234")]
    ));

    // Cross-entry collision: label matches entry B while entry A already holds EID_A with pinned host_id.
    reg.upsert(HostEntry {
        label: HostId::new("old-a").expect("old-a"),
        endpoints: vec![Endpoint::Pair {
            endpoint_id: EID_A.to_owned(),
            relay_url: None,
            host_id: Some(String::from("pinned-a")),
            direct_addrs: Vec::new(),
        }],
        icon: None,
    });
    reg.upsert_paired_label(
        HostId::new("mbp-desk").expect("mbp-desk"),
        Endpoint::Pair {
            endpoint_id: EID_A.to_owned(),
            relay_url: None,
            host_id: None,
            direct_addrs: vec![String::from("192.168.1.88:51234")],
        },
    );
    assert!(reg.get("old-a").is_none());
    let moved = reg.get("mbp-desk").expect("moved");
    assert!(matches!(
        moved.endpoints.as_slice(),
        [
            Endpoint::Pair {
                endpoint_id,
                host_id: Some(hid),
                direct_addrs,
                ..
            },
            Endpoint::Ssh { .. }
        ] if endpoint_id == EID_A && hid == "pinned-a" && direct_addrs == &vec![String::from("192.168.1.88:51234")]
    ));
}

#[test]
fn device_policy_jsonc_parses_comments_and_fails_closed_on_invalid_input() {
    let valid_jsonc = r#"
    // Enterprise workstation pairing policy
    {
        /* Keep monitoring read-only and pin relay */
        "remote_pairing_enabled": true,
        "allowed_scopes": ["baro_read_only", "oap_viewer"],
        "allow_lan_mdns": false,
        "relay_urls": ["https://eu1.relay.example.com/"],
        "max_grant_ttl_secs": 3600
    }
    "#;
    let policy = DevicePolicy::parse_jsonc(valid_jsonc).expect("valid policy");
    assert!(policy.remote_pairing_enabled);
    assert!(policy.allows_scope(AccessScope::MonitoringReadOnly));
    assert!(!policy.allows_scope(AccessScope::RemoteConfig));
    assert!(policy.allows_relay_url("https://EU1.RELAY.EXAMPLE.COM:443/"));
    assert!(!policy.allows_relay_url("https://rogue.example.com/"));
    assert_eq!(policy.effective_grant_ttl(Some(7200)), Some(3600));
    assert_eq!(policy.effective_grant_ttl(None), Some(3600));
    assert_eq!(policy.effective_grant_ttl(Some(600)), Some(600));

    // Comment markers inside strings must NOT be stripped.
    let url_in_string = r#"{
        "remote_pairing_enabled": true,
        "relay_urls": ["https://relay.example.com/path"]
    }"#;
    assert!(DevicePolicy::parse_jsonc(url_in_string).is_ok());

    // Unknown field -> rejected (fail-closed).
    let unknown_field = r#"{
        "remote_pairing_enabled": true,
        "unexpected_flag": true
    }"#;
    assert!(matches!(
        DevicePolicy::parse_jsonc(unknown_field),
        Err(PolicyParseError::InvalidSchema(_))
    ));

    // Wrong type -> rejected.
    let wrong_type = r#"{"remote_pairing_enabled": "yes"}"#;
    assert!(matches!(
        DevicePolicy::parse_jsonc(wrong_type),
        Err(PolicyParseError::InvalidSchema(_))
    ));

    // Unterminated block comment -> rejected.
    let unterminated = r#"/* never closed {"remote_pairing_enabled": true}"#;
    assert_eq!(
        DevicePolicy::parse_jsonc(unterminated),
        Err(PolicyParseError::UnterminatedComment)
    );

    // Non-HTTP(S) relay URL -> rejected.
    let bad_relay = r#"{"remote_pairing_enabled": true, "relay_urls": ["file:///etc/passwd"]}"#;
    assert!(matches!(
        DevicePolicy::parse_jsonc(bad_relay),
        Err(PolicyParseError::InvalidRelayUrl(_))
    ));
}

#[test]
fn peer_grant_enforces_scope_expiry_revocation_and_redaction() {
    let peer_id = EndpointIdHex::new(EID_A).expect("eid");
    let mut ro_grant = PeerGrant {
        peer_id: peer_id.clone(),
        label: Some(String::from("mbp-gui")),
        scope: AccessScope::MonitoringReadOnly,
        created_at_unix: 1_000,
        expires_at_unix: Some(2_000),
        verified_host_id: Some(HostId::new("mbp-m4").expect("host")),
        revoked: false,
    };

    assert!(ro_grant.authorizes(PeerCapability::ReadTelemetry, 1_500));
    assert!(ro_grant.authorizes(PeerCapability::RequestBackfill, 1_500));
    assert!(!ro_grant.authorizes(PeerCapability::Shutdown, 1_500));
    assert!(!ro_grant.authorizes(PeerCapability::RemoteConfig, 1_500));
    assert!(!ro_grant.authorizes(PeerCapability::LocalPairingAdmin, 1_500));

    // Expiry boundary is exclusive (`now_unix < expires_at_unix`).
    assert!(!ro_grant.is_active(2_000));
    assert!(!ro_grant.authorizes(PeerCapability::ReadTelemetry, 2_000));

    // Explicit revocation blocks immediately even before expiry.
    ro_grant.revoked = true;
    assert!(!ro_grant.is_active(1_500));
    assert!(!ro_grant.authorizes(PeerCapability::ReadTelemetry, 1_500));

    // RemoteConfig permits remote config + monitoring, still blocks LocalPairingAdmin & Shutdown.
    let remote_cfg_grant = PeerGrant {
        peer_id,
        label: None,
        scope: AccessScope::RemoteConfig,
        created_at_unix: 1_000,
        expires_at_unix: None,
        verified_host_id: None,
        revoked: false,
    };
    assert!(remote_cfg_grant.authorizes(PeerCapability::RemoteConfig, 9_999));
    assert!(remote_cfg_grant.authorizes(PeerCapability::ReadTelemetry, 9_999));
    assert!(!remote_cfg_grant.authorizes(PeerCapability::LocalPairingAdmin, 9_999));
    assert!(!remote_cfg_grant.authorizes(PeerCapability::Shutdown, 9_999));

    // SAS constant-time check & PairingSession redaction.
    let sas = SasCode::parse("482 913").expect("sas");
    assert_eq!(sas.digits(), "482913");
    assert_eq!(sas.formatted(), "482 913");
    assert!(sas.matches("482913"));
    assert!(sas.matches("482-913"));
    assert!(!sas.matches("482914"));
    assert!(SasCode::parse("12345").is_err());

    let session = PairingSession {
        invite_id: String::from("inv-1"),
        invite_token: Some(String::from("pair-invite/1:SECRET_TOKEN_MATERIAL")),
        scope: AccessScope::MonitoringReadOnly,
        peer_id: None,
        peer_label: None,
        sas_code: Some(sas),
        expires_at_unix: 5_000,
        relay_url: Some(String::from("https://relay.example.com/")),
        qr_text: Some(String::from("████")),
        qr_error: None,
    };
    let redacted = session.redacted();
    assert!(redacted.invite_token.is_none());
    assert!(redacted.qr_text.is_none());
    assert_eq!(redacted.invite_id, "inv-1");
}

fn laptop_supervisor_config() -> SupervisorConfig {
    SupervisorConfig {
        always_on: false,
        candidate_routes: vec![RouteKind::TailnetLan, RouteKind::PairRelay, RouteKind::Ssh],
        upgrade_probe_interval_ms: 10_000,
        stale_threshold_ms: 5_000,
        gap_threshold_ms: 3_000,
    }
}

#[test]
fn supervisor_make_before_break_upgrade_and_data_freshness() {
    let mut sup = ConnectionSupervisorState::new(laptop_supervisor_config());
    assert_eq!(sup.transport_health(), &TransportHealth::Idle);
    assert_eq!(sup.data_freshness(1_000), DataFreshness::NoData);

    let actions = sup.step(SupervisorEvent::ConsumerAttached);
    assert_eq!(
        actions,
        vec![SupervisorAction::ProbeRoutes(vec![
            RouteKind::TailnetLan,
            RouteKind::PairRelay,
            RouteKind::Ssh,
        ])]
    );

    assert_eq!(
        sup.step(SupervisorEvent::ProbeResult {
            route: RouteKind::TailnetLan,
            reachable: false,
        }),
        Vec::new()
    );
    let conn_actions = sup.step(SupervisorEvent::ProbeResult {
        route: RouteKind::PairRelay,
        reachable: true,
    });
    assert_eq!(
        conn_actions,
        vec![SupervisorAction::Connect {
            route: RouteKind::PairRelay,
            since_ts_ms: None,
        }]
    );
    let _ = sup.step(SupervisorEvent::Connected {
        route: RouteKind::PairRelay,
        now_ms: 1_000,
    });
    assert_eq!(sup.last_working_route(), Some(RouteKind::PairRelay));

    assert_eq!(
        sup.step(SupervisorEvent::SampleReceived {
            sample_ts_ms: 10_000,
            now_ms: 1_500,
            from_backfill: false,
        }),
        Vec::new()
    );
    assert_eq!(
        sup.data_freshness(2_000),
        DataFreshness::Fresh { age_ms: 500 }
    );
    assert_eq!(
        sup.data_freshness(8_000),
        DataFreshness::Stale {
            age_ms: 6_500,
            threshold_ms: 5_000,
        }
    );

    let tick_actions = sup.step(SupervisorEvent::Tick { now_ms: 12_000 });
    assert_eq!(
        tick_actions,
        vec![SupervisorAction::ProbeRoutes(vec![RouteKind::TailnetLan])]
    );
    let standby_actions = sup.step(SupervisorEvent::ProbeResult {
        route: RouteKind::TailnetLan,
        reachable: true,
    });
    assert_eq!(
        standby_actions,
        vec![SupervisorAction::EstablishStandby {
            route: RouteKind::TailnetLan,
            since_ts_ms: Some(10_000),
        }]
    );
    let _ = sup.step(SupervisorEvent::StandbyFailed {
        route: RouteKind::TailnetLan,
    });
    assert_eq!(
        sup.transport_health(),
        &TransportHealth::Connected {
            active_route: RouteKind::PairRelay,
            standby_route: None,
        }
    );

    let _ = sup.step(SupervisorEvent::NetworkChanged { now_ms: 13_000 });
    let _ = sup.step(SupervisorEvent::ProbeResult {
        route: RouteKind::TailnetLan,
        reachable: true,
    });
    let promote = sup.step(SupervisorEvent::StandbyReady {
        route: RouteKind::TailnetLan,
    });
    assert_eq!(
        promote,
        vec![SupervisorAction::PromoteStandby {
            from: RouteKind::PairRelay,
            to: RouteKind::TailnetLan,
        }]
    );
    assert_eq!(sup.last_working_route(), Some(RouteKind::TailnetLan));
}

#[test]
fn supervisor_wake_recovery_gap_markers_and_laptop_awareness() {
    let mut sup = ConnectionSupervisorState::new(laptop_supervisor_config());
    let _ = sup.step(SupervisorEvent::ConsumerAttached);
    let _ = sup.step(SupervisorEvent::Connected {
        route: RouteKind::TailnetLan,
        now_ms: 1_000,
    });
    let _ = sup.step(SupervisorEvent::SampleReceived {
        sample_ts_ms: 10_000,
        now_ms: 1_500,
        from_backfill: false,
    });

    let suspend_actions = sup.step(SupervisorEvent::SystemSuspend { now_ms: 20_000 });
    assert_eq!(suspend_actions, vec![SupervisorAction::Disconnect]);
    assert_eq!(sup.transport_health(), &TransportHealth::Suspended);
    assert_eq!(
        sup.step(SupervisorEvent::ConnectionLost {
            now_ms: 21_000,
            reason: String::from("socket closed during sleep"),
        }),
        Vec::new()
    );

    let wake_actions = sup.step(SupervisorEvent::SystemWake { now_ms: 50_000 });
    assert_eq!(
        wake_actions,
        vec![SupervisorAction::ProbeRoutes(vec![
            RouteKind::TailnetLan,
            RouteKind::PairRelay,
            RouteKind::Ssh,
        ])]
    );
    let _ = sup.step(SupervisorEvent::Connected {
        route: RouteKind::TailnetLan,
        now_ms: 50_100,
    });

    let gap_actions = sup.step(SupervisorEvent::SampleReceived {
        sample_ts_ms: 40_000,
        now_ms: 50_200,
        from_backfill: false,
    });
    assert_eq!(
        gap_actions,
        vec![SupervisorAction::RecordGap(StaleGapMarker {
            from_ts_ms: 10_000,
            to_ts_ms: 40_000,
            reason: GapReason::SystemSuspendWake,
        })]
    );
    assert_eq!(sup.stale_gaps().len(), 1);

    assert_eq!(
        sup.step(SupervisorEvent::ConsumerDetached),
        vec![SupervisorAction::Disconnect]
    );
    assert_eq!(sup.transport_health(), &TransportHealth::Idle);
    assert_eq!(
        sup.step(SupervisorEvent::SystemSuspend { now_ms: 60_000 }),
        Vec::new()
    );
    assert_eq!(
        sup.step(SupervisorEvent::SystemWake { now_ms: 90_000 }),
        Vec::new()
    );
    assert_eq!(sup.transport_health(), &TransportHealth::Idle);
}

#[test]
fn sanitize_untrusted_display_text_neutralizes_ansi_bidi_and_control_chars() {
    let hostile = "\x1b[2J\x1b[Hfake\u{202E}319284\r\n\x1b]0;pwn\x07\tdevice\x00name";
    let clean = sanitize_untrusted_display_text(hostile, 64);
    assert!(!clean.contains('\x1b'));
    assert!(!clean.contains('\u{202E}'));
    assert!(!clean.contains('\n'));
    assert!(!clean.contains('\r'));
    assert!(!clean.contains('\0'));
    assert_eq!(clean, "fake319284 devicename");

    let capped = sanitize_untrusted_display_text("abcdefghijklmnopqrstuvwxyz", 10);
    assert_eq!(capped, "abcdefghij");
}

#[test]
fn supervisor_slow_sampling_interval_avoids_false_gaps_and_staleness() {
    let mut sup = ConnectionSupervisorState::new(SupervisorConfig {
        gap_threshold_ms: 3_000,
        stale_threshold_ms: 5_000,
        ..SupervisorConfig::default()
    });
    sup.set_sample_interval_ms(5_000);
    assert_eq!(sup.effective_gap_threshold_ms(), 15_000);
    assert_eq!(sup.effective_stale_threshold_ms(), 25_000);

    let _ = sup.step(SupervisorEvent::ConsumerAttached);
    let _ = sup.step(SupervisorEvent::Connected {
        route: RouteKind::TailnetLan,
        now_ms: 1_000,
    });
    assert_eq!(
        sup.step(SupervisorEvent::SampleReceived {
            sample_ts_ms: 10_000,
            now_ms: 1_000,
            from_backfill: false,
        }),
        Vec::new()
    );
    // Healthy 5-second sample must NOT emit a false disconnect gap!
    assert_eq!(
        sup.step(SupervisorEvent::SampleReceived {
            sample_ts_ms: 15_000,
            now_ms: 6_000,
            from_backfill: false,
        }),
        Vec::new()
    );
    // Still fresh 10s after last sample because threshold scaled to 25s (5 * tick_ms).
    assert_eq!(
        sup.data_freshness(16_000),
        DataFreshness::Fresh { age_ms: 10_000 }
    );
    // Real 20-second jump still records a real Disconnect gap (> 15s).
    let gaps = sup.step(SupervisorEvent::SampleReceived {
        sample_ts_ms: 35_000,
        now_ms: 26_000,
        from_backfill: false,
    });
    assert_eq!(gaps.len(), 1);
}

proptest! {
    #[test]
    fn prop_pair_endpoint_display_parse_roundtrip(
        hex_bytes in prop::array::uniform32(any::<u8>()),
        use_relay in any::<bool>(),
        use_addr in any::<bool>(),
        host_suffix in 1u16..9999u16,
    ) {
        let mut eid = String::with_capacity(64);
        for b in hex_bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut eid, "{b:02x}");
        }
        let ep = Endpoint::Pair {
            endpoint_id: eid,
            relay_url: use_relay.then(|| String::from("https://relay.example.com/")),
            host_id: Some(format!("node-{host_suffix}")),
            direct_addrs: if use_addr {
                vec![format!("192.168.1.10:{}", 1024 + host_suffix)]
            } else {
                Vec::new()
            },
        };
        let uri = ep.to_string();
        let reparsed = Endpoint::parse(&uri).expect("valid roundtrip");
        prop_assert_eq!(reparsed, ep);
    }

    #[test]
    fn prop_sas_code_roundtrip_and_format(code in 0u32..1_000_000u32) {
        let raw = format!("{code:06}");
        let sas = SasCode::parse(&raw).expect("6 digits");
        prop_assert_eq!(sas.digits(), raw.clone());
        prop_assert!(sas.matches(&sas.formatted()));
        let wrong = format!("{:06}", (code + 1) % 1_000_000);
        prop_assert!(!sas.matches(&wrong));
    }

    #[test]
    fn prop_supervisor_never_reconnects_while_suspended_and_bounds_gaps(
        deltas in prop::collection::vec(1_000u64..20_000u64, 1..90)
    ) {
        let mut sup = ConnectionSupervisorState::new(SupervisorConfig::default());
        let _ = sup.step(SupervisorEvent::ConsumerAttached);
        let _ = sup.step(SupervisorEvent::Connected {
            route: RouteKind::PairDirect,
            now_ms: 1_000,
        });
        let mut ts = 1_000_u64;
        for d in deltas {
            ts = ts.saturating_add(d);
            let _ = sup.step(SupervisorEvent::SampleReceived {
                sample_ts_ms: ts,
                now_ms: ts,
                from_backfill: false,
            });
        }
        prop_assert!(sup.stale_gaps().len() <= 64);

        let _ = sup.step(SupervisorEvent::SystemSuspend { now_ms: ts + 100 });
        let net_acts = sup.step(SupervisorEvent::NetworkChanged { now_ms: ts + 200 });
        let tick_acts = sup.step(SupervisorEvent::Tick { now_ms: ts + 50_000 });
        let lost_acts = sup.step(SupervisorEvent::ConnectionLost {
            now_ms: ts + 300,
            reason: String::from("drop"),
        });
        prop_assert!(net_acts.is_empty());
        prop_assert!(tick_acts.is_empty());
        prop_assert!(lost_acts.is_empty());
    }
}

#[test]
fn remote_config_protocol_round_trips_and_policy_defaults_allow_remote_config() {
    use baro_core::protocol::{
        ClientRequest, PROTOCOL_VERSION, RemoteConfigCommand, RemoteConfigReply, RemoteConfigState,
        ServerMessage,
    };
    use baro_core::settings::DaemonSettings;

    assert_eq!(PROTOCOL_VERSION, 4);
    let default_policy = DevicePolicy::default_workstation();
    assert!(default_policy.allows_scope(AccessScope::MonitoringReadOnly));
    assert!(default_policy.allows_scope(AccessScope::RemoteConfig));

    let restricted = DevicePolicy::parse_jsonc(
        r#"{"remote_pairing_enabled": true, "allowed_scopes": ["baro_read_only"]}"#,
    )
    .expect("restricted policy");
    assert!(restricted.allows_scope(AccessScope::MonitoringReadOnly));
    assert!(!restricted.allows_scope(AccessScope::RemoteConfig));

    let saved = DaemonSettings::new(500, 120).expect("saved");
    let active = DaemonSettings::new(1000, 900).expect("active");
    let host_id = HostId::new("lab-box").expect("host id");

    let req = ClientRequest::RemoteConfig {
        protocol_version: PROTOCOL_VERSION,
        command: RemoteConfigCommand::Save {
            expected: active,
            updated: saved,
        },
    };
    let req_bytes = postcard::to_allocvec(&req).expect("encode req");
    let decoded_req: ClientRequest = postcard::from_bytes(&req_bytes).expect("decode req");
    assert_eq!(decoded_req, req);

    let reply = ServerMessage::RemoteConfig(RemoteConfigReply::State(RemoteConfigState {
        host_id,
        instance_id: 42,
        protocol_version: PROTOCOL_VERSION,
        access_scope: AccessScope::RemoteConfig,
        persistent_daemon: true,
        saved,
        active,
        restart_required: true,
        supported_operations: vec![
            String::from("inspect"),
            String::from("save"),
            String::from("reset"),
            String::from("restart"),
        ],
    }));
    let reply_bytes = postcard::to_allocvec(&reply).expect("encode reply");
    let decoded_reply: ServerMessage = postcard::from_bytes(&reply_bytes).expect("decode reply");
    assert_eq!(decoded_reply, reply);

    // Existing v3 Ping/Pong frames remain binary-identical.
    let ping = ClientRequest::Ping { nonce: 99 };
    let ping_bytes = postcard::to_allocvec(&ping).expect("encode ping");
    let decoded_ping: ClientRequest = postcard::from_bytes(&ping_bytes).expect("decode ping");
    assert_eq!(decoded_ping, ping);
}
