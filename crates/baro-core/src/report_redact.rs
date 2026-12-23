//! Strict default redaction and full-schema validation shared by report generation and offline reopen.

use std::collections::HashSet;
use std::net::IpAddr;

use crate::report::{
    IncidentMeasurements, IncidentReport, MAX_REPORT_GAPS, MAX_REPORT_MARKERS,
    MAX_REPORT_TIMELINE_POINTS, MAX_REPORT_WORKLOADS, MeasuredValue, REPORT_SCHEMA_ID,
    REPORT_SCHEMA_VERSION, RedactedFieldCategory, RedactedTaskMarker, RedactionMode, ReportError,
};

const MAX_CONTRADICTIONS: usize = 16;
const MAX_UNCERTAINTIES: usize = 32;
const MAX_UNAVAILABLE_SENSORS: usize = 32;
const MAX_DELTAS: usize = 32;
const MAX_TEXT_FIELD_CHARS: usize = 256;
const MAX_PRODUCER_ALIAS_CHARS: usize = 48;
const MAX_SCOPE_ALIAS_CHARS: usize = 64;

const ALLOWED_UNITS: &[&str] = &[
    "%", "ms", "MiB", "MiB/s", "W", "degC", "fps", "count", "count/s",
];

const SENSITIVE_KEYWORDS: &[&str] = &[
    "pid",
    "ppid",
    "uid",
    "gid",
    "tid",
    "uuid",
    "token",
    "secret",
    "password",
    "passwd",
    "apikey",
    "api_key",
    "bearer",
    "authorization",
    "session",
];

const SENSITIVE_DOT_SUFFIXES: &[&str] = &[
    "internal", "local", "lan", "corp", "home", "arpa", "example", "com", "net", "org", "io",
    "dev", "app", "cloud", "sh", "py", "rs", "ps1", "bat", "cmd", "json", "toml", "yaml", "yml",
    "log", "txt", "env", "pem", "key", "pt", "bin", "so", "dylib", "dll", "cfg", "conf", "ini",
];

const SECRET_PREFIXES: &[&str] = &[
    "sk-", "ghp_", "gho_", "ghs_", "ghu_", "xoxb-", "xoxp-", "akia", "aws_",
];

/// Conservative host alias check: ASCII `[A-Za-z0-9][A-Za-z0-9_-]{0,47}` only.
/// Structurally excludes whitespace, IPv4/IPv6, FQDNs, file extensions, paths, URIs, and credentials.
pub(crate) fn is_safe_host_alias(trimmed: &str, max_chars: usize) -> bool {
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    if trimmed.len() > max_chars {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Strict check for short unredacted identifier labels (producers, single scope tokens).
pub(crate) fn is_safe_identifier_label(raw: &str, max_chars: usize) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_chars || trimmed != raw {
        return false;
    }
    if !is_safe_host_alias(trimmed, max_chars) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if has_secret_prefix(&lower) || is_opaque_id_token(trimmed) {
        return false;
    }
    // Reject tokens that look like bare private ID keywords or `pid1234` / `uid1000`.
    for part in lower.split(['-', '_']) {
        if SENSITIVE_KEYWORDS.contains(&part) {
            return false;
        }
    }
    !(trimmed.len() >= 4 && trimmed.bytes().all(|b| b.is_ascii_digit()))
}

/// Strict check for unredacted scope labels (short ASCII words with spaces, `-`, `_`, zero paths/IDs/flags).
pub(crate) fn is_safe_scope_label(raw: &str, max_chars: usize) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_chars || trimmed != raw {
        return false;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
    {
        return false;
    }
    if contains_private_or_cmdline_token(trimmed) {
        return false;
    }
    let mut saw_token = false;
    for tok in trimmed.split_whitespace() {
        saw_token = true;
        if !is_safe_identifier_label(tok, max_chars) {
            return false;
        }
    }
    saw_token
}

/// Detects control chars, Unix/Windows paths, URIs, credentials, emails, IPs, hostnames/filenames,
/// private IDs (`pid=`, UUIDs, secret tokens), and command-line flags (`--flag`, `-p val`).
pub(crate) fn contains_private_or_cmdline_token(text: &str) -> bool {
    if text.chars().any(char::is_control) {
        return true;
    }
    if has_forbidden_substring(text) {
        return true;
    }
    if has_windows_drive_path(text) {
        return true;
    }
    let raw_words: Vec<&str> = text.split_whitespace().collect();
    if has_cli_flag_or_id_pair(&raw_words) {
        return true;
    }
    has_sensitive_delimited_token(text)
}

fn has_forbidden_substring(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("://")
        || lower.contains("bearer ")
        || lower.contains("authorization:")
        || lower.contains("~/")
        || lower.contains("~\\")
        || lower.contains("\\\\")
        || text.contains('\\')
        || text.contains('@')
        || contains_assignment_equals(text)
}

fn contains_assignment_equals(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'=' {
            continue;
        }
        // Reject every `=` in stored report strings (use `to` instead of `..=` in prose).
        let _ = idx;
        return true;
    }
    false
}

fn has_windows_drive_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b':'
            && idx > 0
            && bytes.get(idx - 1).is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(idx + 1).is_some_and(|&n| n == b'\\' || n == b'/')
        {
            return true;
        }
    }
    false
}

fn has_cli_flag_or_id_pair(words: &[&str]) -> bool {
    for (idx, &word) in words.iter().enumerate() {
        let trimmed = word
            .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '"' | '\'' | ',' | ';'));
        if trimmed.starts_with("--")
            && trimmed
                .as_bytes()
                .get(2)
                .is_some_and(u8::is_ascii_alphabetic)
        {
            return true;
        }
        if trimmed.len() == 2
            && trimmed.starts_with('-')
            && trimmed
                .as_bytes()
                .get(1)
                .is_some_and(u8::is_ascii_alphabetic)
            && words.get(idx + 1).is_some()
        {
            return true;
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some((prefix, _rest)) = lower.split_once(':')
            && SENSITIVE_KEYWORDS.contains(&prefix)
        {
            return true;
        }
        if SENSITIVE_KEYWORDS.contains(&lower.as_str())
            && words.get(idx + 1).is_some_and(|next| {
                next.trim_matches(|c: char| !c.is_ascii_alphanumeric())
                    .bytes()
                    .any(|b| b.is_ascii_digit())
            })
        {
            return true;
        }
    }
    false
}

fn has_sensitive_delimited_token(text: &str) -> bool {
    let mut seen: HashSet<&str> = HashSet::new();
    for raw_tok in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ',' | ';' | '(' | ')' | '[' | ']' | '"' | '\'' | '<' | '>'
            )
    }) {
        let tok = raw_tok.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
        if tok.is_empty() || !seen.insert(tok) {
            continue;
        }
        if is_sensitive_token(tok) {
            return true;
        }
    }
    false
}

fn is_sensitive_token(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    if has_secret_prefix(&lower) || is_opaque_id_token(tok) || is_ip_or_hostport(tok) {
        return true;
    }
    if tok.contains('/') && !is_allowed_slash_token(tok) {
        return true;
    }
    if is_hostname_or_filename_token(&lower) {
        return true;
    }
    false
}

fn is_ip_or_hostport(tok: &str) -> bool {
    if tok.parse::<IpAddr>().is_ok() {
        return true;
    }
    if let Some((host, _port)) = tok.rsplit_once(':')
        && host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()
    {
        return true;
    }
    false
}

fn is_allowed_slash_token(tok: &str) -> bool {
    if tok == "/"
        || matches!(
            tok,
            "I/O" | "B/s" | "KB/s" | "MB/s" | "GB/s" | "KiB/s" | "MiB/s" | "GiB/s" | "count/s"
        )
    {
        return true;
    }
    if let Some(prefix) = tok.strip_suffix("/s")
        && !prefix.is_empty()
        && prefix.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return true;
    }
    // Allow simple numeric fractions like `12/900` or `0/16` (no letters/paths).
    if let Some((a, b)) = tok.split_once('/')
        && !b.contains('/')
        && !a.is_empty()
        && !b.is_empty()
        && a.bytes().all(|c| c.is_ascii_digit() || c == b'.')
        && b.bytes().all(|c| c.is_ascii_digit() || c == b'.')
    {
        return true;
    }
    false
}

fn is_hostname_or_filename_token(lower: &str) -> bool {
    if !lower.contains('.') {
        return false;
    }
    // Ignore pure numbers/semvers like `12.5` or `0.1.0`.
    if lower
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'%' | b'+' | b'-'))
    {
        return false;
    }
    // Ignore canonical Baro schema ID and metric identifiers.
    if lower == REPORT_SCHEMA_ID
        || lower.starts_with("cpu.")
        || lower.starts_with("memory.")
        || lower.starts_with("gpu.")
        || lower.starts_with("storage.")
        || lower.starts_with("network.")
        || lower.starts_with("frame.")
        || lower.starts_with("power.")
    {
        return false;
    }
    if let Some((head, tail)) = lower.rsplit_once('.')
        && !head.is_empty()
        && SENSITIVE_DOT_SUFFIXES.contains(&tail)
    {
        return true;
    }
    // Reject multi-dot hostname-like labels (`a.b.c` with alphabetic segments).
    let dot_parts: Vec<&str> = lower.split('.').collect();
    dot_parts.len() >= 3
        && dot_parts.iter().all(|seg| {
            !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && dot_parts
            .iter()
            .any(|seg| seg.bytes().any(|b| b.is_ascii_alphabetic()))
}

fn has_secret_prefix(lower: &str) -> bool {
    SECRET_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn is_opaque_id_token(tok: &str) -> bool {
    // Standard 36-char UUID (`8-4-4-4-12` hex).
    if tok.len() == 36 {
        let bytes = tok.as_bytes();
        let dashes = bytes.get(8) == Some(&b'-')
            && bytes.get(13) == Some(&b'-')
            && bytes.get(18) == Some(&b'-')
            && bytes.get(23) == Some(&b'-');
        if dashes
            && bytes
                .iter()
                .enumerate()
                .all(|(i, &b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
        {
            return true;
        }
    }
    // Long uninterrupted hex string (>= 16 hex chars) or mixed alnum secret token (>= 20 chars).
    if tok.len() >= 16 && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if tok.len() >= 20
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && tok.bytes().any(|b| b.is_ascii_digit())
        && tok.bytes().any(|b| b.is_ascii_uppercase())
        && tok.bytes().any(|b| b.is_ascii_lowercase())
    {
        return true;
    }
    false
}

/// Validates every schema, redaction, bound, unit, text, and finiteness invariant on an [`IncidentReport`].
pub(crate) fn validate_complete_report(report: &IncidentReport) -> Result<(), ReportError> {
    if report.schema != REPORT_SCHEMA_ID || report.schema_version != REPORT_SCHEMA_VERSION {
        return Err(ReportError::UnsupportedSchema {
            version: report.schema_version,
        });
    }
    validate_redaction_receipt(report)?;
    validate_bounds_and_ranges(report)?;
    validate_text_and_provenance(report)?;
    validate_measurements_and_deltas(report)?;
    validate_workloads_and_markers(report)?;
    Ok(())
}

fn validate_redaction_receipt(report: &IncidentReport) -> Result<(), ReportError> {
    if report.redaction.mode != RedactionMode::StrictDefault {
        return Err(ReportError::InvalidData(String::from(
            "redaction mode must be strict_default",
        )));
    }
    if report.redaction.automatic_upload {
        return Err(ReportError::InvalidData(String::from(
            "automatic_upload must always be false",
        )));
    }
    let cats: HashSet<RedactedFieldCategory> = report
        .redaction
        .omitted_categories
        .iter()
        .copied()
        .collect();
    let complete = report.redaction.omitted_categories.len() == 4
        && cats.contains(&RedactedFieldCategory::CommandLines)
        && cats.contains(&RedactedFieldCategory::AbsolutePaths)
        && cats.contains(&RedactedFieldCategory::PrivateIds)
        && cats.contains(&RedactedFieldCategory::UnapprovedTaskText);
    if !complete {
        return Err(ReportError::InvalidData(String::from(
            "redaction receipt must omit all four mandatory categories",
        )));
    }
    Ok(())
}

fn validate_bounds_and_ranges(report: &IncidentReport) -> Result<(), ReportError> {
    if report.workloads.len() > MAX_REPORT_WORKLOADS
        || report.timeline.len() > MAX_REPORT_TIMELINE_POINTS
        || report.coverage.sampling_gaps.len() > MAX_REPORT_GAPS
        || report.task_markers.markers.len() > MAX_REPORT_MARKERS
        || report.contradictory_evidence.len() > MAX_CONTRADICTIONS
        || report.uncertainties.len() > MAX_UNCERTAINTIES
        || report.coverage.unavailable_sensors.len() > MAX_UNAVAILABLE_SENSORS
        || report.deltas.len() > MAX_DELTAS
    {
        return Err(ReportError::InvalidData(String::from(
            "collection length exceeds report bound",
        )));
    }
    if let (Some(a), Some(b)) = (report.requested_range.from_ms, report.requested_range.to_ms)
        && a > b
    {
        return Err(ReportError::InvalidRange {
            from_ms: a,
            to_ms: b,
        });
    }
    if let (Some(from), Some(target)) = (
        report.requested_range.from_ms,
        report.requested_range.target_ms,
    ) && target < from
    {
        return Err(ReportError::InvalidRange {
            from_ms: from,
            to_ms: target,
        });
    }
    if let (Some(to), Some(target)) = (
        report.requested_range.to_ms,
        report.requested_range.target_ms,
    ) && target > to
    {
        return Err(ReportError::InvalidRange {
            from_ms: target,
            to_ms: to,
        });
    }
    if let (Some(a), Some(b)) = (report.observed_range.start_ms, report.observed_range.end_ms)
        && a > b
    {
        return Err(ReportError::InvalidRange {
            from_ms: a,
            to_ms: b,
        });
    }
    Ok(())
}

fn validate_text_and_provenance(report: &IncidentReport) -> Result<(), ReportError> {
    if !report.exported_by.starts_with("baro ")
        || report.exported_by.len() > 48
        || contains_private_or_cmdline_token(&report.exported_by)
    {
        return Err(ReportError::InvalidData(String::from(
            "invalid exported_by header",
        )));
    }
    if let Some(ctx) = &report.host_context {
        validate_safe_text(&ctx.os_name, 48, "host_context.os_name")?;
        validate_safe_text(&ctx.hardware_summary, 128, "host_context.hardware_summary")?;
    }
    validate_safe_text(
        &report.baseline.rationale,
        MAX_TEXT_FIELD_CHARS,
        "baseline.rationale",
    )?;
    validate_safe_text(
        &report.provenance.baro_version,
        32,
        "provenance.baro_version",
    )?;
    validate_safe_text(
        &report.provenance.replay_hint,
        128,
        "provenance.replay_hint",
    )?;

    for sensor in &report.coverage.unavailable_sensors {
        if sensor.is_empty()
            || sensor.len() > 48
            || !sensor
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_'))
        {
            return Err(ReportError::InvalidData(String::from(
                "invalid unavailable_sensors entry",
            )));
        }
    }
    for item in &report.contradictory_evidence {
        validate_code_field(&item.code, "contradictory_evidence.code")?;
        validate_safe_text(&item.summary, 160, "contradictory_evidence.summary")?;
        validate_safe_text(
            &item.detail,
            MAX_TEXT_FIELD_CHARS,
            "contradictory_evidence.detail",
        )?;
    }
    for item in &report.uncertainties {
        validate_code_field(&item.code, "uncertainties.code")?;
        validate_safe_text(&item.summary, 160, "uncertainties.summary")?;
        validate_safe_text(&item.detail, MAX_TEXT_FIELD_CHARS, "uncertainties.detail")?;
    }
    Ok(())
}

fn validate_measurements_and_deltas(report: &IncidentReport) -> Result<(), ReportError> {
    for delta in &report.deltas {
        if delta.metric.is_empty()
            || delta.metric.len() > 48
            || !delta
                .metric
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_'))
            || !ALLOWED_UNITS.contains(&delta.unit.as_str())
            || !delta.target.is_finite()
            || delta.baseline.is_some_and(|v| !v.is_finite())
            || delta.delta.is_some_and(|v| !v.is_finite())
        {
            return Err(ReportError::InvalidData(String::from(
                "invalid metric delta field",
            )));
        }
    }
    for pt in &report.timeline {
        let finite = pt.cpu_pct.is_finite()
            && pt.memory_used_pct.is_finite()
            && pt.memory_pressure_pct.is_finite()
            && pt.storage_busy_pct.is_finite()
            && pt.storage_await_ms.is_finite()
            && pt.gpu_max_busy_pct.is_none_or(f64::is_finite)
            && pt.frametime_ms.is_none_or(f64::is_finite);
        if !finite {
            return Err(ReportError::InvalidData(String::from(
                "non-finite numeric value in timeline",
            )));
        }
    }
    if let Some(m) = &report.baseline_measurements {
        validate_measurements(m)?;
    }
    if let Some(m) = &report.target_measurements {
        validate_measurements(m)?;
    }
    Ok(())
}

fn validate_measurements(m: &IncidentMeasurements) -> Result<(), ReportError> {
    if let Some(title) = &m.anomaly_title {
        validate_safe_text(title, 128, "measurements.anomaly_title")?;
    }
    if let Some(detail) = &m.anomaly_detail {
        validate_safe_text(detail, 200, "measurements.anomaly_detail")?;
    }
    let required: [&MeasuredValue; 15] = [
        &m.cpu_total,
        &m.cpu_run_queue,
        &m.memory_used,
        &m.memory_available,
        &m.memory_total,
        &m.memory_active_anon,
        &m.memory_cache,
        &m.memory_swap_used,
        &m.memory_pressure,
        &m.storage_read_rate,
        &m.storage_write_rate,
        &m.storage_busy,
        &m.storage_await,
        &m.network_recv_rate,
        &m.network_send_rate,
    ];
    for mv in required {
        validate_measured_value(mv)?;
    }
    validate_measured_value(&m.network_drops_rate)?;
    validate_measured_value(&m.network_errs_rate)?;

    let optional: [Option<&MeasuredValue>; 20] = [
        m.cpu_psi_some10.as_ref(),
        m.cpu_psi_full10.as_ref(),
        m.cpu_irq_psi_some10.as_ref(),
        m.cpu_irq_psi_full10.as_ref(),
        m.cpu_temp.as_ref(),
        m.cpu_power.as_ref(),
        m.memory_psi_some10.as_ref(),
        m.memory_psi_full10.as_ref(),
        m.gpu_max_busy.as_ref(),
        m.gpu_total_vram_used.as_ref(),
        m.gpu_total_vram_total.as_ref(),
        m.gpu_max_temp.as_ref(),
        m.gpu_total_power.as_ref(),
        m.storage_psi_some10.as_ref(),
        m.storage_psi_full10.as_ref(),
        m.frame_frametime.as_ref(),
        m.frame_gpu_busy.as_ref(),
        m.frame_one_pct_low.as_ref(),
        m.total_power.as_ref(),
        None,
    ];
    for mv in optional.into_iter().flatten() {
        validate_measured_value(mv)?;
    }
    Ok(())
}

fn validate_measured_value(mv: &MeasuredValue) -> Result<(), ReportError> {
    if !mv.value.is_finite() || !ALLOWED_UNITS.contains(&mv.unit.as_str()) {
        return Err(ReportError::InvalidData(String::from(
            "invalid measurement value or unit",
        )));
    }
    Ok(())
}

fn validate_workloads_and_markers(report: &IncidentReport) -> Result<(), ReportError> {
    for wl in &report.workloads {
        if !is_prefixed_numeric_alias(&wl.workload_alias, "workload-") {
            return Err(ReportError::InvalidData(String::from(
                "workload_alias must use redacted workload-N format",
            )));
        }
        if !wl.private_id_redacted {
            return Err(ReportError::InvalidData(String::from(
                "workload private_id_redacted must be true",
            )));
        }
        if wl.application.is_empty()
            || wl.application.len() > 64
            || wl.application.contains(['/', '\\'])
            || wl.application.chars().any(char::is_whitespace)
            || contains_private_or_cmdline_token(&wl.application)
        {
            return Err(ReportError::InvalidData(String::from(
                "workload application contains forbidden path or private token",
            )));
        }
        validate_safe_text(&wl.note, MAX_TEXT_FIELD_CHARS, "workload.note")?;
        validate_measured_value(&wl.cpu)?;
        validate_measured_value(&wl.rss)?;
        validate_measured_value(&wl.vram)?;
        validate_measured_value(&wl.io_rate)?;
        let deltas_finite = wl.cpu_delta_pp.is_none_or(f64::is_finite)
            && wl.rss_delta_mib.is_none_or(f64::is_finite)
            && wl.vram_delta_mib.is_none_or(f64::is_finite)
            && wl.io_delta_mib_per_sec.is_none_or(f64::is_finite);
        if !deltas_finite {
            return Err(ReportError::InvalidData(String::from(
                "non-finite workload delta",
            )));
        }
    }
    validate_task_markers(&report.task_markers.markers)
}

fn validate_task_markers(markers: &[RedactedTaskMarker]) -> Result<(), ReportError> {
    for mk in markers {
        if let Some(end) = mk.end_timestamp_ms
            && end < mk.timestamp_ms
        {
            return Err(ReportError::InvalidData(String::from(
                "task marker end_timestamp_ms precedes timestamp_ms",
            )));
        }
        if !is_safe_identifier_label(&mk.producer, MAX_PRODUCER_ALIAS_CHARS) {
            return Err(ReportError::InvalidData(String::from(
                "task marker producer failed strict redaction check",
            )));
        }
        if !is_safe_scope_label(&mk.scope, MAX_SCOPE_ALIAS_CHARS) {
            return Err(ReportError::InvalidData(String::from(
                "task marker scope failed strict redaction check",
            )));
        }
        if !is_prefixed_numeric_alias(&mk.task_alias, "task-") {
            return Err(ReportError::InvalidData(String::from(
                "task_alias must use redacted task-N format",
            )));
        }
        if let Some(summary) = &mk.approved_summary {
            validate_safe_text(summary, 160, "task_marker.approved_summary")?;
        }
    }
    Ok(())
}

fn is_prefixed_numeric_alias(val: &str, prefix: &str) -> bool {
    let Some(num) = val.strip_prefix(prefix) else {
        return false;
    };
    !num.is_empty() && num.len() <= 8 && num.bytes().all(|b| b.is_ascii_digit())
}

fn validate_code_field(val: &str, field: &'static str) -> Result<(), ReportError> {
    if val.is_empty()
        || val.len() > 64
        || !val
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ReportError::InvalidData(format!(
            "{field} contains invalid characters"
        )));
    }
    Ok(())
}

fn validate_safe_text(val: &str, max_chars: usize, field: &'static str) -> Result<(), ReportError> {
    if val.chars().count() > max_chars || contains_private_or_cmdline_token(val) {
        return Err(ReportError::InvalidData(format!(
            "{field} violates strict redaction or length bounds"
        )));
    }
    Ok(())
}
