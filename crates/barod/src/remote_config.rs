//! Shared remote `barod` configuration and confirmed-restart client (`#31`).
//!
//! Uses the authenticated `baro-admin` service tunnel bridged by `baro-net-pair` (`BaroRemoteConfig`).
//! Unauthenticated TCP and SSH session-only collectors are intentionally rejected rather than
//! falling back to the local daemon.

use std::fmt;
#[cfg(unix)]
use std::time::{Duration, Instant};

use baro_core::hosts::{Endpoint, HostRegistry};
use baro_core::pairing::{AccessScope, EndpointIdHex};
#[cfg(unix)]
use baro_core::protocol::{
    ClientRequest, PROTOCOL_VERSION, ProtocolError, RemoteConfigReply, ServerMessage,
    read_frame_bounded, write_frame,
};
use baro_core::protocol::{RemoteConfigCommand, RemoteConfigState};
use baro_core::settings::DaemonSettings;
use baro_core::types::HostId;

use crate::pairing::PairHelperClient;
#[cfg(unix)]
use crate::pairing::PairHelperError;

#[cfg(unix)]
const ADMIN_RPC_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(unix)]
const RESTART_RECONNECT_TIMEOUT: Duration = Duration::from_secs(12);
#[cfg(unix)]
const RESTART_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Resolved authenticated remote daemon target (`pair://` only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTarget {
    pub label: String,
    pub endpoint_id: EndpointIdHex,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub expected_host_id: Option<HostId>,
}

impl RemoteTarget {
    /// Human-readable transport summary safe for CLI, TUI, and GUI display.
    #[must_use]
    pub fn transport_label(&self) -> String {
        let id = self.endpoint_id.as_str();
        let short = id.get(..12).unwrap_or(id);
        format!("pair://{short}..")
    }
}

/// Structured failure returned by remote daemon inspection, edit, reset, or restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteConfigError {
    PermissionDenied(String),
    PolicyDisabled(String),
    NotSupported(String),
    UnsupportedTransport(String),
    UnsupportedVersion(String),
    IdentityChanged {
        expected: HostId,
        observed: HostId,
    },
    Conflict {
        message: String,
        current: RemoteConfigState,
    },
    Offline(String),
    UnknownOutcome {
        message: String,
        reconciled: Option<RemoteConfigState>,
    },
    RestartFailed {
        message: String,
        current: Option<RemoteConfigState>,
    },
    InvalidTarget(String),
}

impl fmt::Display for RemoteConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Self::PolicyDisabled(msg) => write!(f, "pairing disabled by device policy: {msg}"),
            Self::NotSupported(msg) => write!(f, "remote configuration not supported: {msg}"),
            Self::UnsupportedTransport(msg) => write!(f, "unsupported transport: {msg}"),
            Self::UnsupportedVersion(msg) => write!(f, "unsupported version: {msg}"),
            Self::IdentityChanged { expected, observed } => write!(
                f,
                "remote host identity changed (expected `{}`, observed `{}`); refusing action",
                expected.as_str(),
                observed.as_str()
            ),
            Self::Conflict { message, .. } => write!(f, "conflict: {message}"),
            Self::Offline(msg) => write!(f, "remote host offline: {msg}"),
            Self::UnknownOutcome { message, .. } => {
                write!(f, "unknown outcome (reconcile before retrying): {message}")
            }
            Self::RestartFailed { message, .. } => write!(f, "remote restart failed: {message}"),
            Self::InvalidTarget(msg) => write!(f, "invalid target: {msg}"),
        }
    }
}

impl std::error::Error for RemoteConfigError {}

/// Readout from inspecting a remote target (`baro-admin` authorized, or `BaroReadOnly` fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteConfigInspect {
    Authorized(RemoteConfigState),
    ReadOnly {
        host_id: HostId,
        active: DaemonSettings,
        access_scope: AccessScope,
        reason: String,
    },
}

/// Verified outcome of a confirmed remote `barod` self-restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRestartOutcome {
    pub state: RemoteConfigState,
    pub previous_instance_id: u64,
    pub history_discarded: bool,
    pub samples_resumed: bool,
}

/// Resolves a host label or `pair://` URI strictly to an authenticated [`RemoteTarget`].
///
/// Rejects local targets, unauthenticated TCP-only endpoints, and SSH session-only targets.
///
/// # Errors
/// Returns [`RemoteConfigError`] when the target is unknown, invalid, local, or lacks `pair://`.
pub fn resolve_remote_target(
    spec: &str,
    registry: &HostRegistry,
) -> Result<RemoteTarget, RemoteConfigError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(RemoteConfigError::InvalidTarget(String::from(
            "target host must not be empty",
        )));
    }
    if trimmed.eq_ignore_ascii_case("local") {
        return Err(RemoteConfigError::InvalidTarget(String::from(
            "omit --host to manage the local daemon",
        )));
    }

    if let Ok(ep) = Endpoint::parse(trimmed) {
        return target_from_endpoint(trimmed, &ep, None);
    }

    let Some(entry) = registry
        .list()
        .iter()
        .find(|entry| entry.label.as_str().eq_ignore_ascii_case(trimmed))
    else {
        return Err(RemoteConfigError::InvalidTarget(format!(
            "unknown host `{trimmed}` (check `baro hosts list` or pass a pair:// endpoint)"
        )));
    };

    resolve_remote_target_from_endpoints(entry.label.as_str(), &entry.endpoints)
}

/// Resolves an authenticated [`RemoteTarget`] from a label and its configured endpoints.
///
/// Selects the first `pair://` route and rejects local-only, TCP-only, or SSH-only lists.
///
/// # Errors
/// Returns [`RemoteConfigError`] when no `pair://` route exists or an endpoint fails validation.
pub fn resolve_remote_target_from_endpoints(
    label: &str,
    endpoints: &[Endpoint],
) -> Result<RemoteTarget, RemoteConfigError> {
    for ep in endpoints {
        if let Endpoint::Pair {
            endpoint_id,
            relay_url,
            host_id,
            direct_addrs,
        } = ep
        {
            let eid = EndpointIdHex::new(endpoint_id)
                .map_err(|err| RemoteConfigError::InvalidTarget(err.to_string()))?;
            let expected_host_id = host_id.as_deref().and_then(|raw| HostId::new(raw).ok());
            return Ok(RemoteTarget {
                label: label.to_owned(),
                endpoint_id: eid,
                relay_url: relay_url.clone(),
                direct_addrs: direct_addrs.clone(),
                expected_host_id,
            });
        }
    }

    Err(RemoteConfigError::UnsupportedTransport(format!(
        "host `{label}` has no authenticated pair:// route; remote daemon configuration requires pairing with remote-config access (never allowed over unauthenticated TCP or SSH)"
    )))
}

fn target_from_endpoint(
    label: &str,
    endpoint: &Endpoint,
    expected_host_id: Option<HostId>,
) -> Result<RemoteTarget, RemoteConfigError> {
    match endpoint {
        Endpoint::Pair {
            endpoint_id,
            relay_url,
            host_id,
            direct_addrs,
        } => {
            let eid = EndpointIdHex::new(endpoint_id)
                .map_err(|err| RemoteConfigError::InvalidTarget(err.to_string()))?;
            let resolved_hid = expected_host_id
                .or_else(|| host_id.as_deref().and_then(|raw| HostId::new(raw).ok()));
            Ok(RemoteTarget {
                label: label.to_owned(),
                endpoint_id: eid,
                relay_url: relay_url.clone(),
                direct_addrs: direct_addrs.clone(),
                expected_host_id: resolved_hid,
            })
        }
        Endpoint::Unix(_) => Err(RemoteConfigError::InvalidTarget(String::from(
            "unix:// endpoints target a local daemon; omit --host to manage local settings",
        ))),
        Endpoint::Tcp { .. } | Endpoint::Ssh { .. } => {
            Err(RemoteConfigError::UnsupportedTransport(String::from(
                "remote daemon configuration requires an authenticated pair:// route with remote-config access (unauthenticated TCP and SSH session collectors are rejected)",
            )))
        }
    }
}

/// Inspects a remote daemon's configuration and access scope via `baro-admin`, falling back
/// cleanly to read-only telemetry identity inspection when the peer only holds `BaroReadOnly`.
///
/// # Errors
/// Returns [`RemoteConfigError`] on policy blocks, identity mismatch, offline peers, or transport failures.
pub fn inspect_remote(
    client: &PairHelperClient,
    target: &RemoteTarget,
) -> Result<RemoteConfigInspect, RemoteConfigError> {
    #[cfg(not(unix))]
    {
        let _ = (client, target);
        Err(RemoteConfigError::NotSupported(String::from(
            "baro-net-pair remote configuration is not yet available on this platform",
        )))
    }

    #[cfg(unix)]
    {
        match call_admin_rpc(client, target, RemoteConfigCommand::Inspect) {
            Ok(RemoteConfigReply::State(state)) => {
                verify_identity(target.expected_host_id.as_ref(), &state.host_id)?;
                Ok(RemoteConfigInspect::Authorized(state))
            }
            Ok(RemoteConfigReply::Denied { message }) => {
                probe_readonly_fallback(client, target, message)
            }
            Ok(RemoteConfigReply::Rejected { message }) => Err(map_rejected_message(&message)),
            Ok(RemoteConfigReply::Conflict { message, current }) => {
                Err(RemoteConfigError::Conflict { message, current })
            }
            Ok(RemoteConfigReply::Restarting { .. }) => Err(RemoteConfigError::NotSupported(
                String::from("unexpected restart reply while inspecting"),
            )),
            Err(RemoteConfigError::PermissionDenied(reason)) => {
                probe_readonly_fallback(client, target, reason)
            }
            Err(err) => Err(err),
        }
    }
}

/// Saves validated settings on the remote persistent daemon without restarting it.
///
/// On a lost reply after writing, reconciles once with `Inspect` and returns
/// [`RemoteConfigError::UnknownOutcome`] instead of retrying blindly.
///
/// # Errors
/// Returns [`RemoteConfigError`] on denial, conflict, identity mismatch, or unknown outcome.
pub fn save_remote(
    client: &PairHelperClient,
    target: &RemoteTarget,
    expected_host_id: &HostId,
    expected: DaemonSettings,
    updated: DaemonSettings,
) -> Result<RemoteConfigState, RemoteConfigError> {
    send_remote_mutation(
        client,
        target,
        expected_host_id,
        RemoteConfigCommand::Save { expected, updated },
        "save",
    )
}

/// Resets the remote persistent daemon's saved settings to defaults without restarting it.
///
/// # Errors
/// Returns [`RemoteConfigError`] on denial, conflict, identity mismatch, or unknown outcome.
pub fn reset_remote(
    client: &PairHelperClient,
    target: &RemoteTarget,
    expected_host_id: &HostId,
    expected: DaemonSettings,
) -> Result<RemoteConfigState, RemoteConfigError> {
    send_remote_mutation(
        client,
        target,
        expected_host_id,
        RemoteConfigCommand::Reset { expected },
        "reset",
    )
}

fn send_remote_mutation(
    client: &PairHelperClient,
    target: &RemoteTarget,
    expected_host_id: &HostId,
    command: RemoteConfigCommand,
    op_label: &str,
) -> Result<RemoteConfigState, RemoteConfigError> {
    #[cfg(not(unix))]
    {
        let _ = (client, target, expected_host_id, command, op_label);
        Err(RemoteConfigError::NotSupported(String::from(
            "baro-net-pair remote configuration is not yet available on this platform",
        )))
    }

    #[cfg(unix)]
    {
        verify_target_expected_host(target, expected_host_id)?;
        match call_admin_rpc_after_send(client, target, command) {
            Ok(RemoteConfigReply::State(state)) => {
                verify_identity(Some(expected_host_id), &state.host_id)?;
                Ok(state)
            }
            Ok(RemoteConfigReply::Conflict { message, current }) => {
                verify_identity(Some(expected_host_id), &current.host_id)?;
                Err(RemoteConfigError::Conflict { message, current })
            }
            Ok(RemoteConfigReply::Denied { message }) => {
                Err(RemoteConfigError::PermissionDenied(message))
            }
            Ok(RemoteConfigReply::Rejected { message }) => Err(map_rejected_message(&message)),
            Ok(RemoteConfigReply::Restarting { .. }) => Err(RemoteConfigError::UnknownOutcome {
                message: format!("unexpected restart reply during remote {op_label}"),
                reconciled: None,
            }),
            Err(AdminRpcFailure::AfterSend(msg)) => {
                let reconciled = reconcile_after_send(client, target, expected_host_id)?;
                Err(RemoteConfigError::UnknownOutcome {
                    message: format!("lost reply after sending remote {op_label}: {msg}"),
                    reconciled,
                })
            }
            Err(AdminRpcFailure::BeforeSend(err)) => Err(*err),
        }
    }
}

/// Requests a confirmed remote daemon self-restart, waits for reconnect to the same host and
/// a new `instance_id`, checks that active settings match `expected`, and confirms telemetry resumed.
///
/// # Errors
/// Returns [`RemoteConfigError`] on denial, conflict, identity mismatch, unknown outcome, or failed restart.
pub fn restart_remote(
    client: &PairHelperClient,
    target: &RemoteTarget,
    expected_host_id: &HostId,
    expected: DaemonSettings,
) -> Result<RemoteRestartOutcome, RemoteConfigError> {
    #[cfg(not(unix))]
    {
        let _ = (client, target, expected_host_id, expected);
        Err(RemoteConfigError::NotSupported(String::from(
            "baro-net-pair remote restart is not yet available on this platform",
        )))
    }

    #[cfg(unix)]
    {
        verify_target_expected_host(target, expected_host_id)?;
        let prev_instance = match call_admin_rpc_after_send(
            client,
            target,
            RemoteConfigCommand::Restart { expected },
        ) {
            Ok(RemoteConfigReply::Restarting {
                host_id,
                previous_instance_id,
                ..
            }) => {
                verify_identity(Some(expected_host_id), &host_id)?;
                Some(previous_instance_id)
            }
            Ok(RemoteConfigReply::Conflict { message, current }) => {
                verify_identity(Some(expected_host_id), &current.host_id)?;
                return Err(RemoteConfigError::Conflict { message, current });
            }
            Ok(RemoteConfigReply::Denied { message }) => {
                return Err(RemoteConfigError::PermissionDenied(message));
            }
            Ok(RemoteConfigReply::Rejected { message }) => {
                return Err(map_rejected_message(&message));
            }
            Ok(RemoteConfigReply::State(_)) => {
                return Err(RemoteConfigError::RestartFailed {
                    message: String::from("unexpected state reply during remote restart"),
                    current: None,
                });
            }
            Err(AdminRpcFailure::BeforeSend(err)) => return Err(*err),
            Err(AdminRpcFailure::AfterSend(msg)) => {
                let reconciled = reconcile_after_send(client, target, expected_host_id)?;
                return Err(RemoteConfigError::UnknownOutcome {
                    message: format!("lost reply after sending remote restart: {msg}"),
                    reconciled,
                });
            }
        };

        wait_for_restarted_daemon(
            client,
            target,
            expected_host_id,
            expected,
            prev_instance.unwrap_or(0),
        )
    }
}

#[cfg(unix)]
fn reconcile_after_send(
    client: &PairHelperClient,
    target: &RemoteTarget,
    expected_host_id: &HostId,
) -> Result<Option<RemoteConfigState>, RemoteConfigError> {
    match inspect_remote(client, target) {
        Ok(RemoteConfigInspect::Authorized(state)) => {
            verify_identity(Some(expected_host_id), &state.host_id)?;
            Ok(Some(state))
        }
        Err(err @ RemoteConfigError::IdentityChanged { .. }) => Err(err),
        _ => Ok(None),
    }
}

#[cfg(unix)]
fn wait_for_restarted_daemon(
    client: &PairHelperClient,
    target: &RemoteTarget,
    expected_host_id: &HostId,
    expected: DaemonSettings,
    previous_instance_id: u64,
) -> Result<RemoteRestartOutcome, RemoteConfigError> {
    let deadline = Instant::now() + RESTART_RECONNECT_TIMEOUT;
    let mut last_state: Option<RemoteConfigState> = None;
    let mut last_err = String::from("daemon did not reconnect before timeout");

    while Instant::now() < deadline {
        std::thread::sleep(RESTART_POLL_INTERVAL);
        match call_admin_rpc(client, target, RemoteConfigCommand::Inspect) {
            Ok(RemoteConfigReply::State(state)) => {
                verify_identity(Some(expected_host_id), &state.host_id)?;
                if state.instance_id != previous_instance_id {
                    if state.active != expected || state.restart_required {
                        return Err(RemoteConfigError::RestartFailed {
                            message: format!(
                                "restarted daemon reported active {} ms / {} frames instead of saved {} ms / {} frames",
                                state.active.tick_ms(),
                                state.active.history_frames(),
                                expected.tick_ms(),
                                expected.history_frames(),
                            ),
                            current: Some(state),
                        });
                    }
                    let samples_resumed =
                        wait_for_resumed_samples(client, target, expected_host_id, deadline)?;
                    return Ok(RemoteRestartOutcome {
                        state,
                        previous_instance_id,
                        history_discarded: true,
                        samples_resumed,
                    });
                }
                last_state = Some(state);
            }
            Ok(RemoteConfigReply::Denied { message }) => {
                return Err(RemoteConfigError::PermissionDenied(message));
            }
            Ok(RemoteConfigReply::Rejected { message }) => {
                last_err = message;
            }
            Ok(RemoteConfigReply::Conflict { message, current }) => {
                last_err = message;
                last_state = Some(current);
            }
            Ok(RemoteConfigReply::Restarting { .. }) => {}
            Err(err) => {
                last_err = err.to_string();
            }
        }
    }

    Err(RemoteConfigError::RestartFailed {
        message: last_err,
        current: last_state,
    })
}

#[cfg(unix)]
enum AdminRpcFailure {
    BeforeSend(Box<RemoteConfigError>),
    AfterSend(String),
}

#[cfg(unix)]
fn call_admin_rpc(
    client: &PairHelperClient,
    target: &RemoteTarget,
    command: RemoteConfigCommand,
) -> Result<RemoteConfigReply, RemoteConfigError> {
    match call_admin_rpc_after_send(client, target, command) {
        Ok(reply) => Ok(reply),
        Err(AdminRpcFailure::BeforeSend(err)) => Err(*err),
        Err(AdminRpcFailure::AfterSend(msg)) => Err(RemoteConfigError::Offline(msg)),
    }
}

#[cfg(unix)]
fn call_admin_rpc_after_send(
    client: &PairHelperClient,
    target: &RemoteTarget,
    command: RemoteConfigCommand,
) -> Result<RemoteConfigReply, AdminRpcFailure> {
    let mut stream = client
        .dial_baro_admin_stream(
            &target.endpoint_id,
            target.relay_url.as_deref(),
            &target.direct_addrs,
        )
        .map_err(|err| AdminRpcFailure::BeforeSend(Box::new(map_pair_error(err))))?;
    let _ = stream.set_write_timeout(Some(ADMIN_RPC_TIMEOUT));
    let req = ClientRequest::RemoteConfig {
        protocol_version: PROTOCOL_VERSION,
        command,
    };
    write_frame(&mut stream, &req)
        .map_err(|err| AdminRpcFailure::BeforeSend(Box::new(map_protocol_error(&err))))?;

    match read_frame_bounded::<_, ServerMessage>(&mut stream, ADMIN_RPC_TIMEOUT, None) {
        Ok(Some(ServerMessage::RemoteConfig(reply))) => Ok(reply),
        Ok(Some(ServerMessage::Error { message })) => Err(AdminRpcFailure::BeforeSend(Box::new(
            map_server_error(&message),
        ))),
        Ok(Some(other)) => Err(AdminRpcFailure::AfterSend(format!(
            "unexpected server message: {other:?}"
        ))),
        Ok(None) => Err(AdminRpcFailure::AfterSend(String::from(
            "connection closed before reply",
        ))),
        Err(err) => Err(AdminRpcFailure::AfterSend(err.to_string())),
    }
}

#[cfg(unix)]
fn probe_readonly_fallback(
    client: &PairHelperClient,
    target: &RemoteTarget,
    reason: String,
) -> Result<RemoteConfigInspect, RemoteConfigError> {
    let mut stream = client
        .dial_baro_stream(
            &target.endpoint_id,
            target.relay_url.as_deref(),
            &target.direct_addrs,
        )
        .map_err(|_| RemoteConfigError::PermissionDenied(reason.clone()))?;
    let req = ClientRequest::RequestBackfill {
        protocol_version: PROTOCOL_VERSION,
        since_ts_ms: Some(u64::MAX),
    };
    if write_frame(&mut stream, &req).is_err() {
        return Err(RemoteConfigError::PermissionDenied(reason));
    }
    match read_frame_bounded::<_, ServerMessage>(&mut stream, ADMIN_RPC_TIMEOUT, None) {
        Ok(Some(ServerMessage::Hello {
            protocol_version,
            host_id,
            history_capacity,
            tick_ms,
            ..
        })) => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(RemoteConfigError::UnsupportedVersion(format!(
                    "peer uses protocol v{protocol_version}, expected v{PROTOCOL_VERSION}"
                )));
            }
            verify_identity(target.expected_host_id.as_ref(), &host_id)?;
            let active = DaemonSettings::new(tick_ms, history_capacity)
                .map_err(|err| RemoteConfigError::NotSupported(err.to_owned()))?;
            Ok(RemoteConfigInspect::ReadOnly {
                host_id,
                active,
                access_scope: AccessScope::MonitoringReadOnly,
                reason,
            })
        }
        _ => Err(RemoteConfigError::PermissionDenied(reason)),
    }
}

#[cfg(unix)]
fn wait_for_resumed_samples(
    client: &PairHelperClient,
    target: &RemoteTarget,
    expected_host_id: &HostId,
    deadline: Instant,
) -> Result<bool, RemoteConfigError> {
    loop {
        if let Ok(mut stream) = client.dial_baro_stream(
            &target.endpoint_id,
            target.relay_url.as_deref(),
            &target.direct_addrs,
        ) && write_frame(
            &mut stream,
            &ClientRequest::RequestBackfill {
                protocol_version: PROTOCOL_VERSION,
                since_ts_ms: None,
            },
        )
        .is_ok()
        {
            match read_frame_bounded::<_, ServerMessage>(&mut stream, Duration::from_secs(3), None)
            {
                Ok(Some(ServerMessage::Hello {
                    host_id,
                    history_len,
                    ..
                })) => {
                    verify_identity(Some(expected_host_id), &host_id)?;
                    if history_len > 0 {
                        return Ok(true);
                    }
                }
                Ok(Some(ServerMessage::Backfill { frames, .. })) if !frames.is_empty() => {
                    return Ok(true);
                }
                _ => {}
            }
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(RESTART_POLL_INTERVAL);
    }
}

#[cfg(unix)]
fn verify_target_expected_host(
    target: &RemoteTarget,
    expected_host_id: &HostId,
) -> Result<(), RemoteConfigError> {
    verify_identity(target.expected_host_id.as_ref(), expected_host_id)
}

#[cfg(unix)]
fn verify_identity(expected: Option<&HostId>, observed: &HostId) -> Result<(), RemoteConfigError> {
    if let Some(exp) = expected
        && exp != observed
    {
        return Err(RemoteConfigError::IdentityChanged {
            expected: exp.clone(),
            observed: observed.clone(),
        });
    }
    Ok(())
}

#[cfg(unix)]
fn map_pair_error(err: PairHelperError) -> RemoteConfigError {
    match err {
        PairHelperError::PermissionDenied(msg) => RemoteConfigError::PermissionDenied(msg),
        PairHelperError::PolicyDisabled(msg) => RemoteConfigError::PolicyDisabled(msg),
        PairHelperError::NotSupported(msg) => RemoteConfigError::NotSupported(msg),
        PairHelperError::InvalidArgument(msg) => RemoteConfigError::InvalidTarget(msg),
        PairHelperError::HelperRejected {
            status: 403,
            message,
        } => RemoteConfigError::PermissionDenied(message),
        PairHelperError::HelperRejected {
            status: 404,
            message,
        } => RemoteConfigError::NotSupported(message),
        PairHelperError::HelperRejected { message, .. } => RemoteConfigError::Offline(message),
        PairHelperError::Transport(msg) => RemoteConfigError::Offline(msg),
    }
}

#[cfg(unix)]
fn map_protocol_error(err: &ProtocolError) -> RemoteConfigError {
    match err {
        ProtocolError::VersionMismatch { .. } => {
            RemoteConfigError::UnsupportedVersion(err.to_string())
        }
        _ => RemoteConfigError::Offline(err.to_string()),
    }
}

#[cfg(unix)]
fn map_server_error(message: &str) -> RemoteConfigError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("permission_denied") || lower.contains("forbids") {
        RemoteConfigError::PermissionDenied(message.to_owned())
    } else if lower.contains("protocol") && lower.contains("version") {
        RemoteConfigError::UnsupportedVersion(message.to_owned())
    } else {
        RemoteConfigError::NotSupported(message.to_owned())
    }
}

#[cfg(unix)]
fn map_rejected_message(message: &str) -> RemoteConfigError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("protocol") && lower.contains("version") {
        RemoteConfigError::UnsupportedVersion(message.to_owned())
    } else {
        RemoteConfigError::NotSupported(message.to_owned())
    }
}
