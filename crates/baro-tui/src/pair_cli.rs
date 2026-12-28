//! Scriptable CLI subcommand handlers for `baro pair` (`#30`).
//!
//! Exit codes:
//! - `0`: command succeeded
//! - `1`: runtime failure, policy disabled, permission denied, or helper unavailable (`not_supported`)
//! - `2`: invalid arguments

use std::fmt;
use std::io::{self, Read as _};
use std::net::SocketAddr;

use baro_core::pairing::{
    AccessScope, EndpointIdHex, PeerGrant, SasCode, sanitize_untrusted_display_text,
};
use baro_core::types::HostId;
use barod::pairing::{
    AcceptInviteRequest, OpenPairingRequest, PairAvailability, PairHelperClient, PairHelperError,
    PairingStatus,
};
use barod::preferences::{build_paired_host_endpoint, save_accepted_pair_host};

/// Exit code for runtime errors, policy denials, and unavailable helper states.
pub const EXIT_RUNTIME: u8 = 1;
/// Exit code for invalid CLI arguments or malformed identifiers.
pub const EXIT_INVALID_ARGS: u8 = 2;

/// Typed CLI error carrying a documented exit code (`1` or `2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairCliError {
    pub exit_code: u8,
    pub message: String,
}

impl PairCliError {
    #[must_use]
    pub fn runtime(message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_RUNTIME,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_INVALID_ARGS,
            message: message.into(),
        }
    }
}

impl fmt::Display for PairCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PairCliError {}

impl From<PairHelperError> for PairCliError {
    fn from(err: PairHelperError) -> Self {
        match err {
            PairHelperError::InvalidArgument(msg) => Self::invalid_args(msg),
            other => Self::runtime(other.to_string()),
        }
    }
}

/// Options for `baro pair open`.
#[derive(Debug, Clone)]
pub struct PairOpenArgs {
    pub scope: AccessScope,
    pub ttl_secs: u64,
    pub grant_ttl_secs: Option<u64>,
    pub host_label: Option<String>,
    pub terminal_cols: Option<usize>,
    pub terminal_rows: Option<usize>,
    pub json: bool,
}

/// Options for `baro pair accept`.
#[derive(Debug, Clone)]
pub struct PairAcceptArgs {
    pub invite: String,
    pub peer_label: Option<String>,
    pub direct_addrs: Vec<String>,
    pub wait_for_decision: bool,
    pub save_host: Option<String>,
    pub json: bool,
}

/// Options for `baro pair confirm`.
#[derive(Debug, Clone)]
pub struct PairConfirmArgs {
    pub device_id: String,
    pub invite_id: Option<String>,
    pub sas: String,
    pub json: bool,
}

/// Options for `baro pair reject`.
#[derive(Debug, Clone)]
pub struct PairRejectArgs {
    pub device_id: String,
    pub invite_id: Option<String>,
    pub reason: Option<String>,
    pub json: bool,
}

/// Runs `baro pair status`.
///
/// # Errors
/// Returns [`PairCliError`] on helper transport/protocol errors or I/O errors.
pub fn run_pair_status(
    client: &PairHelperClient,
    json: bool,
    out: &mut impl io::Write,
) -> Result<PairingStatus, PairCliError> {
    let status = client.status()?;
    if json {
        write_json(out, &status)?;
        return Ok(status);
    }

    let state_line = match &status.availability {
        PairAvailability::Idle => String::from("idle (zero outbound connections)"),
        PairAvailability::Online => String::from("online (post-quantum X25519MLKEM768)"),
        PairAvailability::NotSupported { reason } => format!("not supported ({reason})"),
        PairAvailability::PolicyDisabled { reason } => format!("disabled by policy ({reason})"),
    };
    write_io(writeln!(out, "Pairing status: {state_line}"))?;
    write_io(writeln!(
        out,
        "Policy: {} ({})",
        if status.policy_enabled {
            "enabled"
        } else {
            "disabled"
        },
        status.policy_path
    ))?;
    if let Some(ref eid) = status.endpoint_id {
        write_io(writeln!(
            out,
            "Device ID: {} ({})",
            eid.short_id(),
            eid.as_str()
        ))?;
    }
    if let Some(ref relay) = status.relay_url {
        write_io(writeln!(out, "Relay: {relay}"))?;
    }
    write_io(writeln!(
        out,
        "Active grants: {}   Pending requests: {}",
        status.grants.len(),
        status.pending_sessions.len()
    ))?;
    for pending in &status.pending_sessions {
        let peer = pending
            .peer_id
            .as_ref()
            .map_or("waiting for peer", EndpointIdHex::short_id);
        let sas = pending
            .sas_code
            .as_ref()
            .map_or_else(|| String::from("pending"), SasCode::formatted);
        let label = pending.peer_label.as_deref().map_or_else(
            || String::from("-"),
            |s| sanitize_untrusted_display_text(s, 64),
        );
        write_io(writeln!(
            out,
            "  pending  invite={}  peer={peer} ({label})  sas={sas}  scope={}",
            sanitize_untrusted_display_text(&pending.invite_id, 64),
            pending.scope.cli_name()
        ))?;
    }
    Ok(status)
}

/// Runs `baro pair open`.
///
/// # Errors
/// Returns [`PairCliError`] with exit code `2` on invalid TTL/label or `1` when policy/helper rejects.
pub fn run_pair_open(
    client: &PairHelperClient,
    args: &PairOpenArgs,
    out: &mut impl io::Write,
) -> Result<(), PairCliError> {
    if args.ttl_secs < 10 || args.ttl_secs > 3_600 {
        return Err(PairCliError::invalid_args(
            "--ttl must be between 10 and 3600 seconds",
        ));
    }
    if let Some(grant_ttl) = args.grant_ttl_secs
        && grant_ttl == 0
    {
        return Err(PairCliError::invalid_args(
            "--grant-ttl must be greater than 0 seconds",
        ));
    }
    if let Some(ref lbl) = args.host_label
        && (lbl.trim().is_empty() || lbl.chars().any(char::is_control))
    {
        return Err(PairCliError::invalid_args(
            "--label cannot be empty or contain control characters",
        ));
    }

    let outcome = client.open_pairing(&OpenPairingRequest {
        scope: args.scope,
        ttl_secs: args.ttl_secs,
        grant_ttl_secs: args.grant_ttl_secs,
        host_label: args.host_label.clone(),
        terminal_cols: args.terminal_cols,
        terminal_rows: args.terminal_rows,
    })?;

    if args.json {
        let payload = serde_json::json!({
            "invite_id": outcome.session.invite_id,
            "invite": outcome.session.invite_token,
            "scope": outcome.session.scope.cli_name(),
            "host_endpoint_id": outcome.host_endpoint_id,
            "relay_url": outcome.session.relay_url,
            "direct_addrs": outcome.direct_addrs,
            "expires_at_unix": outcome.session.expires_at_unix,
            "qr": outcome.session.qr_text,
            "qr_error": outcome.session.qr_error,
        });
        write_json(out, &payload)?;
        return Ok(());
    }

    write_io(writeln!(
        out,
        "Pairing window open (invite_id={}, scope={}, ttl={}s)",
        outcome.session.invite_id,
        outcome.session.scope.cli_name(),
        args.ttl_secs
    ))?;
    write_io(writeln!(
        out,
        "Host device ID: {}",
        outcome.host_endpoint_id.as_str()
    ))?;
    if let Some(ref invite) = outcome.session.invite_token {
        write_io(writeln!(out, "Invite: {invite}"))?;
    }
    if !outcome.direct_addrs.is_empty() {
        write_io(writeln!(
            out,
            "Direct addrs: {}",
            outcome.direct_addrs.join(", ")
        ))?;
    }
    if let Some(ref qr) = outcome.session.qr_text {
        write_io(writeln!(out, "{qr}"))?;
    } else if let Some(ref qr_err) = outcome.session.qr_error {
        write_io(writeln!(out, "QR omitted: {qr_err}"))?;
    }
    write_io(writeln!(
        out,
        "Inspect pending SAS via `baro pair status`, then confirm locally with `baro pair confirm <device-id> --sas <6-digits>`."
    ))?;
    Ok(())
}

fn resolve_accept_inputs(args: &PairAcceptArgs) -> Result<(String, Vec<String>), PairCliError> {
    let raw_invite = if args.invite.trim() == "-" {
        let mut buf = String::new();
        io::stdin()
            .take(4 * 1024)
            .read_to_string(&mut buf)
            .map_err(|err| {
                PairCliError::runtime(format!("failed reading invite from stdin: {err}"))
            })?;
        buf
    } else {
        args.invite.clone()
    };
    let trimmed = raw_invite.trim();
    if trimmed.is_empty()
        || (!trimmed.starts_with("pair-invite/1:")
            && !trimmed.starts_with("https://")
            && !trimmed.starts_with("http://"))
    {
        return Err(PairCliError::invalid_args(
            "invite must start with `pair-invite/1:` or an invite `#fragment` URL",
        ));
    }
    let mut validated_addrs = Vec::with_capacity(args.direct_addrs.len());
    for raw in &args.direct_addrs {
        let parsed: SocketAddr = raw.trim().parse().map_err(|_| {
            PairCliError::invalid_args(format!("invalid --direct-addr `{raw}` (expected ip:port)"))
        })?;
        if parsed.port() == 0 {
            return Err(PairCliError::invalid_args(
                "--direct-addr port must be non-zero",
            ));
        }
        let canonical = parsed.to_string();
        if !validated_addrs.contains(&canonical) {
            validated_addrs.push(canonical);
        }
    }
    if let Some(ref save_label) = args.save_host {
        let _ =
            HostId::new(save_label).map_err(|err| PairCliError::invalid_args(err.to_string()))?;
    }
    Ok((trimmed.to_owned(), validated_addrs))
}

/// Runs `baro pair accept <invite>` (or `-` to read the invite token from stdin).
///
/// Never echoes the raw invite token in stdout, JSON, or error diagnostics.
///
/// # Errors
/// Returns [`PairCliError`] with exit code `2` on invalid invite/host label or `1` if rejected/unavailable.
pub fn run_pair_accept(
    client: &PairHelperClient,
    args: &PairAcceptArgs,
    out: &mut impl io::Write,
) -> Result<(), PairCliError> {
    let (invite, validated_addrs) = resolve_accept_inputs(args)?;

    let outcome = client.accept_invite(&AcceptInviteRequest {
        invite,
        peer_label: args.peer_label.clone(),
        direct_addrs: validated_addrs.clone(),
        wait_for_decision: args.wait_for_decision,
    })?;

    let mut saved_host: Option<String> = None;
    let mut saved_inactive = false;
    let mut save_error: Option<String> = None;
    if let Some(ref save_label) = args.save_host
        && outcome.approved != Some(false)
    {
        let label =
            HostId::new(save_label).map_err(|err| PairCliError::invalid_args(err.to_string()))?;
        let ep = build_paired_host_endpoint(client, &outcome, &validated_addrs);
        match save_accepted_pair_host(&label, ep) {
            Ok(registry) => {
                saved_inactive = registry.is_inactive(label.as_str());
                saved_host = Some(label.as_str().to_owned());
            }
            Err(err) => save_error = Some(err.to_string()),
        }
    }

    if args.json {
        let payload = serde_json::json!({
            "invite_id": outcome.invite_id,
            "host_endpoint_id": outcome.host_endpoint_id,
            "sas": outcome.sas_code.digits(),
            "sas_formatted": outcome.sas_code.formatted(),
            "idempotent_retry": outcome.idempotent_retry,
            "approved": outcome.approved,
            "scope": outcome.scope.map(AccessScope::cli_name),
            "reason": outcome.reason,
            "direct_addrs": outcome.direct_addrs,
            "saved_host": saved_host,
            "saved_host_inactive": saved_inactive,
            "save_error": save_error,
        });
        write_json(out, &payload)?;
    } else {
        write_io(writeln!(
            out,
            "Host: {} ({})   SAS: {}",
            outcome.host_endpoint_id.short_id(),
            outcome.host_endpoint_id.as_str(),
            outcome.sas_code.formatted()
        ))?;
        match outcome.approved {
            Some(true) => {
                let scope_lbl = outcome
                    .scope
                    .map_or("monitoring-read-only", AccessScope::cli_name);
                write_io(writeln!(out, "Status: approved ({scope_lbl})"))?;
            }
            Some(false) => {
                let reason = outcome.reason.as_deref().map_or_else(
                    || String::from("rejected by host"),
                    |r| sanitize_untrusted_display_text(r, 160),
                );
                write_io(writeln!(out, "Status: rejected ({reason})"))?;
            }
            None => {
                write_io(writeln!(
                    out,
                    "Status: pending local host confirmation (invite_id={}) — verify SAS {} on host before confirming",
                    sanitize_untrusted_display_text(&outcome.invite_id, 64),
                    outcome.sas_code.formatted()
                ))?;
            }
        }
        if let Some(ref lbl) = saved_host {
            write_io(writeln!(out, "Saved paired host `{lbl}` in hosts.json."))?;
            if saved_inactive {
                write_io(writeln!(
                    out,
                    "Still inactive because it has imported routes. Run `baro hosts enable {lbl}` to connect."
                ))?;
            }
        }
        if let Some(ref err) = save_error {
            write_io(writeln!(out, "Warning: could not save hosts.json: {err}"))?;
        }
    }

    if outcome.approved == Some(false) {
        let reason = outcome.reason.as_deref().map_or_else(
            || String::from("rejected by host"),
            |r| sanitize_untrusted_display_text(r, 160),
        );
        return Err(PairCliError::runtime(format!("pairing rejected: {reason}")));
    }
    if let Some(err) = save_error {
        return Err(PairCliError::runtime(format!(
            "joined host (SAS {}) but failed to save hosts.json: {err}",
            outcome.sas_code.formatted()
        )));
    }
    Ok(())
}

/// Runs `baro pair confirm <device-id> --sas <6-digits>`.
///
/// # Errors
/// Returns [`PairCliError`] with exit code `2` on invalid SAS/device-id or `1` if helper rejects.
pub fn run_pair_confirm(
    client: &PairHelperClient,
    args: &PairConfirmArgs,
    out: &mut impl io::Write,
) -> Result<PeerGrant, PairCliError> {
    let sas = SasCode::parse(&args.sas)
        .map_err(|err| PairCliError::invalid_args(format!("invalid --sas: {err}")))?;
    let (peer_id, invite_id) =
        resolve_pending_peer_and_invite(client, &args.device_id, args.invite_id.as_deref())?;
    let grant = client.confirm_pairing(&invite_id, &peer_id, &sas)?;

    if args.json {
        write_json(out, &grant)?;
    } else {
        let label = grant.label.as_deref().map_or_else(
            || String::from("-"),
            |s| sanitize_untrusted_display_text(s, 64),
        );
        write_io(writeln!(
            out,
            "Confirmed pairing for {} ({label}) with scope {}",
            grant.peer_id.short_id(),
            grant.scope.cli_name()
        ))?;
    }
    Ok(grant)
}

/// Runs `baro pair reject <device-id>`.
///
/// # Errors
/// Returns [`PairCliError`] with exit code `2` on invalid args or `1` if helper rejects.
pub fn run_pair_reject(
    client: &PairHelperClient,
    args: &PairRejectArgs,
    out: &mut impl io::Write,
) -> Result<(), PairCliError> {
    let (peer_id, invite_id) =
        resolve_pending_peer_and_invite(client, &args.device_id, args.invite_id.as_deref())?;
    client.reject_pairing(&invite_id, args.reason.as_deref())?;

    if args.json {
        let payload = serde_json::json!({
            "rejected": true,
            "invite_id": invite_id,
            "peer_id": peer_id,
        });
        write_json(out, &payload)?;
    } else {
        write_io(writeln!(
            out,
            "Rejected pending pairing request for {} (invite_id={invite_id})",
            peer_id.short_id()
        ))?;
    }
    Ok(())
}

/// Runs `baro pair grants`.
///
/// # Errors
/// Returns [`PairCliError`] on helper or output failure.
pub fn run_pair_grants(
    client: &PairHelperClient,
    json: bool,
    out: &mut impl io::Write,
) -> Result<Vec<PeerGrant>, PairCliError> {
    let status = client.status()?;
    if json {
        let payload = serde_json::json!({
            "availability": status.availability,
            "policy_enabled": status.policy_enabled,
            "grants": status.grants,
        });
        write_json(out, &payload)?;
        return Ok(status.grants);
    }

    match &status.availability {
        PairAvailability::NotSupported { reason } => {
            write_io(writeln!(out, "Pairing not supported: {reason}"))?;
            return Ok(status.grants);
        }
        PairAvailability::PolicyDisabled { reason } => {
            write_io(writeln!(out, "Pairing disabled by policy: {reason}"))?;
            return Ok(status.grants);
        }
        PairAvailability::Idle | PairAvailability::Online => {}
    }

    if status.grants.is_empty() {
        write_io(writeln!(out, "No active peer access grants."))?;
        return Ok(status.grants);
    }
    for grant in &status.grants {
        let label = grant.label.as_deref().unwrap_or("-");
        let host = grant.verified_host_id.as_ref().map_or("-", HostId::as_str);
        write_io(writeln!(
            out,
            "{}\t{}\thost={host}\tscope={}",
            grant.peer_id.short_id(),
            label,
            grant.scope.cli_name()
        ))?;
    }
    Ok(status.grants)
}

/// Runs `baro pair revoke <device-id>`.
///
/// # Errors
/// Returns [`PairCliError`] with exit code `2` on invalid device-id or `1` if helper/revocation fails.
pub fn run_pair_revoke(
    client: &PairHelperClient,
    device_id: &str,
    json: bool,
    out: &mut impl io::Write,
) -> Result<bool, PairCliError> {
    let peer_id = resolve_device_id_from_grants(client, device_id)?;
    let revoked = client.revoke_peer(&peer_id)?;
    if json {
        let payload = serde_json::json!({
            "peer_id": peer_id,
            "revoked": revoked,
        });
        write_json(out, &payload)?;
    } else if revoked {
        write_io(writeln!(
            out,
            "Revoked access grant for {}",
            peer_id.short_id()
        ))?;
    } else {
        write_io(writeln!(
            out,
            "No active grant found for {}",
            peer_id.short_id()
        ))?;
    }
    Ok(revoked)
}

fn validate_hex_prefix(raw: &str) -> Result<String, PairCliError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() < 6 || trimmed.len() > 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PairCliError::invalid_args(
            "device-id must be a 64-character hex endpoint ID (or 6+ hex char prefix)",
        ));
    }
    Ok(trimmed)
}

fn resolve_pending_peer_and_invite(
    client: &PairHelperClient,
    raw_device: &str,
    explicit_invite: Option<&str>,
) -> Result<(EndpointIdHex, String), PairCliError> {
    let prefix = validate_hex_prefix(raw_device)?;
    if prefix.len() == 64
        && let Some(inv) = explicit_invite
    {
        let trimmed_inv = inv.trim();
        if trimmed_inv.is_empty() {
            return Err(PairCliError::invalid_args("--invite-id cannot be empty"));
        }
        let eid = EndpointIdHex::new(&prefix)
            .map_err(|err| PairCliError::invalid_args(err.to_string()))?;
        return Ok((eid, trimmed_inv.to_owned()));
    }

    let status = client.status()?;
    let matches: Vec<_> = status
        .pending_sessions
        .iter()
        .filter_map(|s| {
            let pid = s.peer_id.as_ref()?;
            if !pid.as_str().starts_with(&prefix) {
                return None;
            }
            if let Some(inv) = explicit_invite
                && s.invite_id != inv.trim()
            {
                return None;
            }
            Some((pid.clone(), s.invite_id.clone()))
        })
        .collect();

    match matches.as_slice() {
        [(pid, inv)] => Ok((pid.clone(), inv.clone())),
        [] => Err(PairCliError::runtime(format!(
            "no pending pairing request found matching device `{raw_device}`"
        ))),
        _ => Err(PairCliError::invalid_args(format!(
            "multiple pending pairing requests match `{raw_device}`; pass full device-id and --invite-id"
        ))),
    }
}

fn resolve_device_id_from_grants(
    client: &PairHelperClient,
    raw_device: &str,
) -> Result<EndpointIdHex, PairCliError> {
    let prefix = validate_hex_prefix(raw_device)?;
    if prefix.len() == 64 {
        return EndpointIdHex::new(&prefix)
            .map_err(|err| PairCliError::invalid_args(err.to_string()));
    }
    let status = client.status()?;
    let matches: Vec<EndpointIdHex> = status
        .grants
        .into_iter()
        .filter(|g| g.peer_id.as_str().starts_with(&prefix))
        .map(|g| g.peer_id)
        .collect();
    match matches.as_slice() {
        [only] => Ok(only.clone()),
        [] => Err(PairCliError::runtime(format!(
            "no active peer grant matching prefix `{raw_device}`"
        ))),
        _ => Err(PairCliError::invalid_args(format!(
            "multiple active peer grants match prefix `{raw_device}`; specify the full 64-char device-id"
        ))),
    }
}

fn write_json(out: &mut impl io::Write, value: &impl serde::Serialize) -> Result<(), PairCliError> {
    serde_json::to_writer_pretty(&mut *out, value)
        .map_err(|err| PairCliError::runtime(err.to_string()))?;
    write_io(writeln!(out))
}

fn write_io(res: io::Result<()>) -> Result<(), PairCliError> {
    res.map_err(|err| PairCliError::runtime(err.to_string()))
}
