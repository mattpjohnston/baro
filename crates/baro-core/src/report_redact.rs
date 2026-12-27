//! Strict default redaction, safe non-following file opens, and full-schema validation
//! shared by report generation, marker parsing, and offline reopen.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::net::IpAddr;
use std::path::Path;

use serde_json::error::Category;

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

const CANONICAL_UNAVAILABLE_SENSORS: &[&str] = &[
    "all_telemetry",
    "cpu.psi",
    "cpu.irq_psi",
    "cpu.temp_c",
    "cpu.power_w",
    "memory.psi",
    "storage.psi",
    "gpu",
    "gpu.power_w",
    "gpu.power_w_partial",
    "gpu.temp_c",
    "gpu.temp_c_partial",
    "power.total_w_partial",
    "frame_pacing",
];

const CANONICAL_DELTAS: &[(&str, &str)] = &[
    ("cpu.total", "%"),
    ("cpu.irq_psi_full10", "%"),
    ("memory.used", "%"),
    ("memory.pressure", "pts"),
    // Accept legacy v1 "%" alongside canonical "pts" for backward-compatible offline reopen.
    ("memory.pressure", "%"),
    ("storage.busy", "%"),
    ("storage.await", "ms"),
    ("storage.read_rate", "MiB/s"),
    ("storage.psi_some10", "%"),
    ("network.drops_rate", "count/s"),
    ("gpu.max_busy", "%"),
    ("frame.frametime", "ms"),
    ("power.total", "W"),
    ("power.gpu_total", "W"),
];

const CANONICAL_CONTRADICTION_CODES: &[&str] = &[
    "high_cpu_without_saturation",
    "pressure_without_pressured_workload",
    "competing_subsystem_warnings",
    "network_drops_not_workload_causal",
];

const CANONICAL_UNCERTAINTY_CODES: &[&str] = &[
    "no_retained_samples",
    "requested_window_outside_retention",
    "requested_window_after_retention",
    "requested_window_in_sampling_gap",
    "requested_window_between_samples",
    "requested_target_unavailable",
    "partial_expired_history",
    "partial_missing_after_retention",
    "aged_process_compaction",
    "sampling_gaps",
    "no_healthy_baseline",
    "insufficient_baseline_history",
    "short_baseline_window",
    "pinned_baseline_expired",
    "unavailable_sensors",
    "task_marker_drops",
    "task_markers_truncated",
    "task_markers_evicted",
    "task_markers_lower_priority_dropped",
    "task_markers_stale_source",
    "custom_lens_preset_thresholds",
];

const SENSITIVE_KEYWORDS: &[&str] = &[
    "pid",
    "ppid",
    "uid",
    "gid",
    "tid",
    "sid",
    "ssn",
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
    "user",
    "account",
    "acct",
    "cookie",
    "jwt",
];

const SENSITIVE_DOT_SUFFIXES: &[&str] = &[
    "internal", "local", "lan", "corp", "home", "arpa", "example", "com", "net", "org", "io",
    "dev", "app", "cloud", "sh", "py", "rs", "ps1", "bat", "cmd", "json", "toml", "yaml", "yml",
    "log", "txt", "env", "pem", "key", "pt", "bin", "so", "dylib", "dll", "cfg", "conf", "ini",
];

const SECRET_PREFIXES: &[&str] = &[
    "sk-", "ghp_", "gho_", "ghs_", "ghu_", "xoxb-", "xoxp-", "akia", "aws_",
];

/// Converts untrusted `serde_json` decoder errors into sanitized category + location diagnostics
/// so unknown field names, private paths, or secret enum values are never echoed to stderr/UI.
pub(crate) fn sanitize_json_error(err: &serde_json::Error) -> String {
    let line = err.line();
    let col = err.column();
    match err.classify() {
        Category::Io => String::from("JSON input I/O error"),
        Category::Syntax => format!("malformed JSON syntax at line {line}, column {col}"),
        Category::Data => {
            format!("invalid JSON schema or field value at line {line}, column {col}")
        }
        Category::Eof => format!("unexpected end of JSON input at line {line}, column {col}"),
    }
}

/// Applies platform-safe no-follow and non-blocking open flags without `unsafe` or `libc`.
pub(crate) fn apply_no_follow_nonblock_flags(opts: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = opts.custom_flags(unix_no_follow_nonblock_flags());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_OPEN_REPARSE_POINT prevents transparently following symlinks on open.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let _ = opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

#[cfg(unix)]
const fn unix_no_follow_nonblock_flags() -> i32 {
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        )
    ))]
    {
        0x8000 | 0x0800
    }
    #[cfg(all(target_os = "linux", any(target_arch = "mips", target_arch = "mips64")))]
    {
        0x20000 | 0x0080
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    {
        0x20000 | 0x4000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k",
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    ))]
    {
        0x20000 | 0x0800
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100 | 0x0004
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        0
    }
}

/// Opens an existing regular file read-only without following symlinks or blocking on FIFOs.
pub(crate) fn open_regular_file_readonly(path: &Path) -> Result<(File, u64), &'static str> {
    let pre_meta = fs::symlink_metadata(path).map_err(|_| "unable to inspect file metadata")?;
    if pre_meta.file_type().is_symlink() {
        return Err("refusing to read through a symlink");
    }
    if !pre_meta.file_type().is_file() {
        return Err("path must point to a regular file");
    }

    let mut opts = OpenOptions::new();
    let _ = opts.read(true);
    apply_no_follow_nonblock_flags(&mut opts);
    let file = opts.open(path).map_err(|_| "unable to open regular file")?;

    let handle_meta = file
        .metadata()
        .map_err(|_| "unable to verify file handle")?;
    if handle_meta.file_type().is_symlink() || !handle_meta.file_type().is_file() {
        return Err("opened handle is not a regular file");
    }
    Ok((file, handle_meta.len()))
}

/// Opens or creates a private (`0o600` on Unix) regular file read-write without following symlinks
/// or blocking on FIFOs.
pub(crate) fn open_regular_file_rw_create(path: &Path) -> Result<File, &'static str> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err("refusing to open destination through a symlink");
        }
        if !meta.file_type().is_file() {
            return Err("destination must be a regular file");
        }
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|_| "unable to create parent directory")?;
    }

    let mut opts = OpenOptions::new();
    let _ = opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = opts.mode(0o600);
    }
    apply_no_follow_nonblock_flags(&mut opts);

    let file = opts
        .open(path)
        .map_err(|_| "unable to open destination file safely")?;
    let handle_meta = file
        .metadata()
        .map_err(|_| "unable to verify destination handle")?;
    if handle_meta.file_type().is_symlink() || !handle_meta.file_type().is_file() {
        return Err("destination handle is not a regular file");
    }
    Ok(file)
}

/// Conservative host alias check: ASCII `[A-Za-z0-9][A-Za-z0-9_-]{0,47}` only, and never a UUID,
/// credential prefix, opaque hex/token ID, bare 4+ digit number, or sensitive ID keyword (`pid424242`).
pub(crate) fn is_safe_host_alias(trimmed: &str, max_chars: usize) -> bool {
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() || trimmed.len() > max_chars {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if has_secret_prefix(&lower) || is_opaque_id_token(trimmed) {
        return false;
    }
    if trimmed.len() >= 4 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    !lower.split(['-', '_']).any(is_sensitive_keyword_or_id)
}

/// Strict check for short unredacted identifier labels (producers, single scope tokens).
pub(crate) fn is_safe_identifier_label(raw: &str, max_chars: usize) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_chars || trimmed != raw {
        return false;
    }
    is_safe_host_alias(trimmed, max_chars)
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

fn camel_to_snake_lower(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len().saturating_add(4));
    for (idx, &ch) in chars.iter().enumerate() {
        if matches!(ch, '-' | '.') {
            out.push('_');
            continue;
        }
        let prev = idx.checked_sub(1).and_then(|i| chars.get(i).copied());
        let next = chars.get(idx + 1).copied();
        let split_lower_to_upper = ch.is_ascii_uppercase()
            && prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit());
        let split_acronym_to_word = ch.is_ascii_uppercase()
            && prev.is_some_and(|p| p.is_ascii_uppercase())
            && next.is_some_and(|n| n.is_ascii_lowercase());
        if split_lower_to_upper || split_acronym_to_word {
            out.push('_');
        }
        out.push(ch.to_ascii_lowercase());
    }
    out
}

const SENSITIVE_KEY_PREFIXES: &[&str] = &[
    "api",
    "auth",
    "secret",
    "private",
    "access",
    "session",
    "client",
    "signing",
    "master",
    "encryption",
];

fn is_sensitive_key_pair(left_lower: &str, right_lower: &str) -> bool {
    (matches!(right_lower, "key" | "keys") && SENSITIVE_KEY_PREFIXES.contains(&left_lower))
        || SENSITIVE_KEYWORDS.contains(&format!("{left_lower}_{right_lower}").as_str())
}

fn is_normalized_sensitive_key(normalized: &str) -> bool {
    if SENSITIVE_KEYWORDS.contains(&normalized) || is_keyword_plus_digits(normalized) {
        return true;
    }
    let parts: Vec<&str> = normalized.split('_').filter(|s| !s.is_empty()).collect();
    if parts
        .iter()
        .any(|&seg| SENSITIVE_KEYWORDS.contains(&seg) || is_keyword_plus_digits(seg))
    {
        return true;
    }
    parts.windows(2).any(|pair| {
        pair.first()
            .zip(pair.get(1))
            .is_some_and(|(&a, &b)| is_sensitive_key_pair(a, b))
    })
}

const UNAMBIGUOUS_SECRET_SUFFIXES: &[&str] = &[
    "password",
    "passwords",
    "passwd",
    "secret",
    "secrets",
    "token",
    "bearer",
    "cookie",
    "cookies",
    "authorization",
    "credential",
    "credentials",
];

fn is_sensitive_keyword_or_id(raw_part: &str) -> bool {
    // Check plain case-insensitive normalization (`PassWord` -> `password`),
    // camelCase/acronym normalization (`DBPassword` -> `db_password`, `signingKey` -> `signing_key`),
    // and compact alphanumeric secret/key suffixes (`DBPassWord`, `secretkey`, `accesskey`, `credentials`)
    // without matching benign ML terms like `tokenizer`, `tokenization`, or `tokens`.
    let plain: String = raw_part
        .chars()
        .map(|c| {
            if matches!(c, '-' | '.') {
                '_'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    if is_normalized_sensitive_key(&plain) {
        return true;
    }
    let camel = camel_to_snake_lower(raw_part);
    if camel != plain && is_normalized_sensitive_key(&camel) {
        return true;
    }
    let compact: String = raw_part
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let compact_alpha = compact.trim_end_matches(|c: char| c.is_ascii_digit());
    if UNAMBIGUOUS_SECRET_SUFFIXES
        .iter()
        .any(|suffix| compact_alpha.ends_with(suffix))
    {
        return true;
    }
    compact_alpha
        .strip_suffix("key")
        .or_else(|| compact_alpha.strip_suffix("keys"))
        .is_some_and(|head| {
            SENSITIVE_KEY_PREFIXES
                .iter()
                .any(|prefix| head.ends_with(prefix))
        })
}

/// Detects control chars, Unix/Windows paths, URIs, credentials, emails, IPs, hostnames/filenames,
/// private IDs (`pid=`, `pid424242`, UUIDs, secret tokens), and command-line flags (`--flag`, `-p val`).
pub(crate) fn contains_private_or_cmdline_token(text: &str) -> bool {
    if text.chars().any(char::is_control) {
        return true;
    }
    if has_forbidden_substring(text) {
        return true;
    }
    if has_windows_drive_path(text) || has_sensitive_key_before_colon(text) {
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
        || text.contains('=')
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

fn is_quote_delimiter(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | '\u{201c}' | '\u{201d}' | '\u{2018}' | '\u{2019}'
    )
}

fn is_label_wrapper_char(c: char) -> bool {
    c.is_whitespace() || is_quote_delimiter(c) || matches!(c, '`' | '*' | '~' | '_' | ']' | '}')
}

fn split_balanced_trailing_paren(s: &str) -> Option<(&str, &str)> {
    if !s.ends_with(')') {
        return None;
    }
    let mut depth = 0_usize;
    let mut matched_open = None;
    for (idx, ch) in s.char_indices().rev() {
        match ch {
            ')' => depth = depth.saturating_add(1),
            '(' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    matched_open = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let open_idx = matched_open?;
    let before = s.get(..open_idx)?.trim_end();
    let inside = s.get(open_idx + 1..s.len().saturating_sub(1))?.trim();
    (!before.is_empty()).then_some((before, inside))
}

fn strip_inline_label_markup(word: &str) -> &str {
    word.trim_matches(|c: char| is_quote_delimiter(c) || matches!(c, '`' | '*' | '~' | '_'))
}

fn is_trailing_label_qualifier(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "value"
            | "values"
            | "val"
            | "header"
            | "headers"
            | "confirmation"
            | "name"
            | "number"
            | "field"
            | "hash"
            | "string"
            | "id"
    )
}

enum QualifierAction<'a> {
    Stripped(&'a str),
    Sensitive,
}

fn strip_balanced_trailing_quoted_qualifiers(s: &str) -> Option<QualifierAction<'_>> {
    const EMPHASIS: [char; 3] = ['*', '~', '_'];
    let trimmed = s.trim_end_matches(EMPHASIS);
    let (open, close) = [
        ('"', '"'),
        ('\'', '\''),
        ('`', '`'),
        ('\u{201c}', '\u{201d}'),
        ('\u{2018}', '\u{2019}'),
    ]
    .into_iter()
    .find(|&(_, close)| trimmed.ends_with(close))?;
    let without_close = trimmed.strip_suffix(close)?;
    let open_idx = without_close.rfind(open)?;
    let mut inner_cur = without_close.get(open_idx + open.len_utf8()..)?.trim();
    if inner_cur.is_empty() {
        return None;
    }
    loop {
        let t = inner_cur.trim_end_matches(EMPHASIS).trim_end();
        if let Some((before_paren, paren_inside)) = split_balanced_trailing_paren(t) {
            if !paren_inside.is_empty() && label_span_is_sensitive(paren_inside) {
                return Some(QualifierAction::Sensitive);
            }
            inner_cur = before_paren;
            continue;
        }
        let (rest, last_word) = match t.rfind(char::is_whitespace) {
            Some(idx) => (t.get(..idx)?.trim_end(), t.get(idx..)?.trim()),
            None => ("", t),
        };
        let cleaned = last_word.trim_matches(['`', '*', '~', '_']);
        if !cleaned.is_empty() && is_trailing_label_qualifier(cleaned) {
            inner_cur = rest;
            if inner_cur.is_empty() {
                break;
            }
            continue;
        }
        return None;
    }
    let before_open = trimmed.get(..open_idx)?.trim_end_matches(EMPHASIS);
    // Require whitespace before the standalone quoted qualifier group so JSON keys like
    // `{"header value": ...}` are never stripped across `{`.
    if !before_open.ends_with(char::is_whitespace) {
        return None;
    }
    let before = before_open.trim_end();
    (!before.is_empty()).then_some(QualifierAction::Stripped(before))
}

fn strip_trailing_label_qualifier(s: &str) -> Option<QualifierAction<'_>> {
    if let Some(action) = strip_balanced_trailing_quoted_qualifiers(s) {
        return Some(action);
    }
    let split_idx = s.rfind(char::is_whitespace)?;
    let last_word = s.get(split_idx..)?.trim();
    // Do not cross an unmatched opening quote delimiter (e.g. `user "metric name": 10` stops at `"metric`).
    let cleaned = last_word.trim_matches(['`', '*', '~', '_']);
    if cleaned.is_empty() || !is_trailing_label_qualifier(cleaned) {
        return None;
    }
    let before = s.get(..split_idx)?.trim_end();
    (!before.is_empty()).then_some(QualifierAction::Stripped(before))
}

fn label_span_is_sensitive(span: &str) -> bool {
    let mut words: Vec<&str> = span
        .split_whitespace()
        .map(strip_inline_label_markup)
        .filter(|w| !w.is_empty())
        .collect();
    while words.len() >= 2 && words.last().is_some_and(|w| is_trailing_label_qualifier(w)) {
        let _ = words.pop();
    }
    let Some(&last) = words.last() else {
        return false;
    };
    if is_sensitive_keyword_or_id(last) {
        return true;
    }
    if let Some(&prev) = words.len().checked_sub(2).and_then(|i| words.get(i)) {
        let last_clean = last.to_ascii_lowercase();
        let prev_clean = prev.to_ascii_lowercase();
        if is_sensitive_key_pair(&prev_clean, &last_clean) {
            return true;
        }
    }
    false
}

/// Scans every `:` in `text` and inspects the immediately preceding label (and any stripped
/// parenthesized or trailing value/header qualifiers) across JSON/YAML quotes, Markdown
/// emphasis/backticks, dotted/hyphenated keys, plural keys, and quoted-key + qualifier pairs
/// while preserving telemetry prose like `Token count: 1024`, `User CPU: 30%`, and
/// `Session duration: 20s`.
fn has_sensitive_key_before_colon(text: &str) -> bool {
    for (colon_idx, ch) in text.char_indices() {
        if ch != ':' {
            continue;
        }
        let Some(prefix) = text.get(..colon_idx) else {
            continue;
        };
        let mut cur = prefix;
        loop {
            let trimmed_ws = cur.trim_end();
            match strip_trailing_label_qualifier(trimmed_ws) {
                Some(QualifierAction::Sensitive) => return true,
                Some(QualifierAction::Stripped(before)) => {
                    cur = before;
                    continue;
                }
                None => {}
            }
            let trimmed = trimmed_ws.trim_end_matches(is_label_wrapper_char);
            if let Some((before, inside)) = split_balanced_trailing_paren(trimmed) {
                if !inside.is_empty() && label_span_is_sensitive(inside) {
                    return true;
                }
                cur = before;
                continue;
            }
            match strip_trailing_label_qualifier(trimmed) {
                Some(QualifierAction::Sensitive) => return true,
                Some(QualifierAction::Stripped(before)) => {
                    cur = before;
                    continue;
                }
                None => {}
            }
            let without_paren = trimmed.trim_end_matches(')');
            if without_paren.len() < trimmed.len() {
                cur = without_paren;
                continue;
            }
            cur = trimmed;
            break;
        }
        if cur.is_empty() {
            continue;
        }
        let span = cur
            .rsplit(|c: char| {
                is_quote_delimiter(c)
                    || matches!(
                        c,
                        ',' | ';' | '{' | '}' | '(' | ')' | '[' | ']' | ':' | '|' | '\n'
                    )
            })
            .next()
            .unwrap_or(cur)
            .trim();
        if label_span_is_sensitive(span) {
            return true;
        }
    }
    false
}

fn has_cli_flag_or_id_pair(words: &[&str]) -> bool {
    for (idx, &word) in words.iter().enumerate() {
        let trimmed = word.trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '/' | '.' | ':')
        });
        if trimmed.starts_with("--")
            && trimmed
                .as_bytes()
                .get(2)
                .is_some_and(u8::is_ascii_alphabetic)
        {
            return true;
        }
        if trimmed.starts_with('-')
            && trimmed.len() >= 2
            && trimmed
                .as_bytes()
                .get(1)
                .is_some_and(u8::is_ascii_alphabetic)
        {
            return true;
        }
        if let Some((prefix, _rest)) = trimmed.split_once(':')
            && is_sensitive_keyword_or_id(prefix)
        {
            return true;
        }
        // Catch credential keys separated from `:` by whitespace (e.g. `X-API-Key : samplevalue`, `password : val`).
        if words.get(idx + 1).is_some_and(|next| next.starts_with(':'))
            && trimmed
                .trim_end_matches(':')
                .rsplit(':')
                .next()
                .is_some_and(|seg| !seg.is_empty() && is_sensitive_keyword_or_id(seg))
        {
            return true;
        }
        let lower = trimmed.to_ascii_lowercase();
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

/// Scans every `.` boundary in `raw` (skipping canonical Baro dotted identifiers like
/// `memory.pressure` or `baro.incident_report.v1`) for an immediately following ASCII
/// alphanumeric extension matching `SENSITIVE_DOT_SUFFIXES`.
///
/// Naturally catches emoji/symbol stems (`💰.env`, `$.env`), Unicode punctuation (`客户.py：失败`),
/// parenthesized or colon-delimited tokens (`payroll(1).py(42): failed`), and >64-char filenames
/// without brittle delimiter trimming.
pub(crate) fn has_sensitive_dot_suffix(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    let trimmed = raw
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '_')
        .trim_end_matches('.');
    if !trimmed.is_empty() && is_canonical_dotted_identifier(&trimmed.to_ascii_lowercase()) {
        return false;
    }
    for (dot_idx, _) in raw.match_indices('.') {
        let Some(after_dot) = raw.get(dot_idx + 1..) else {
            continue;
        };
        let ext_len = after_dot
            .bytes()
            .take_while(u8::is_ascii_alphanumeric)
            .count();
        let Some(ext) = after_dot.get(..ext_len) else {
            continue;
        };
        if !ext.is_empty() && SENSITIVE_DOT_SUFFIXES.contains(&ext.to_ascii_lowercase().as_str()) {
            return true;
        }
    }
    false
}

/// Maps redacted script basenames (`.py`, `.sh`, `.ps1`, `.bat`, `.cmd`) to a static
/// privacy-safe runtime label without leaking any characters from the filename stem.
pub(crate) fn script_runtime_label(raw_basename: &str) -> Option<&'static str> {
    if raw_basename.starts_with('-') || raw_basename.contains(':') {
        return None;
    }
    let (stem, ext) = raw_basename.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    match ext.to_ascii_lowercase().as_str() {
        "py" => Some("python-script"),
        "sh" => Some("shell-script"),
        "ps1" => Some("powershell-script"),
        "bat" | "cmd" => Some("batch-script"),
        _ => None,
    }
}

fn has_sensitive_delimited_token(text: &str) -> bool {
    let mut seen: HashSet<&str> = HashSet::new();
    for raw_word in text.split_whitespace() {
        // Allow literal `I/O` and `I/O-limited` strictly as standalone whitespace-bounded
        // diagnostic tokens (never inside paths or compound tokens like `I/O-limited(1).py`).
        if matches!(raw_word, "I/O" | "I/O-limited") {
            continue;
        }
        if has_sensitive_dot_suffix(raw_word) {
            return true;
        }
        for raw_tok in raw_word.split(|c: char| {
            !c.is_ascii_alphanumeric()
                && !matches!(c, '.' | ':' | '/' | '\\' | '-' | '_' | '[' | ']')
        }) {
            if raw_tok.is_empty() {
                continue;
            }
            // Check IP / IPv6 / host:port BEFORE stripping trailing colons so `fd12:3456:789a::` is never corrupted.
            let bare = raw_tok.trim_matches('.');
            if is_ip_or_hostport(bare) {
                return true;
            }
            // Catch trailing-colon credential keys even when their value is separated by whitespace or quotes
            // (e.g. `db:password: samplevalue`, `db:password:"samplevalue"`, `token: "abc"`).
            if bare.ends_with(':')
                && !bare.contains("::")
                && let Some(last_seg) = bare.trim_end_matches(':').rsplit(':').next()
                && !last_seg.is_empty()
                && is_sensitive_keyword_or_id(last_seg)
            {
                return true;
            }
            let tok = if bare.contains("::") {
                bare
            } else {
                bare.trim_matches(':')
            };
            if tok.is_empty() || !seen.insert(tok) {
                continue;
            }
            if is_sensitive_token(tok) {
                return true;
            }
        }
    }
    false
}

fn is_sensitive_token(tok: &str) -> bool {
    if is_sensitive_atom(tok) {
        return true;
    }
    if tok.contains('[') || tok.contains(']') {
        if has_bracketed_ip(tok) {
            return true;
        }
        if tok
            .split(['[', ']'])
            .any(|part| !part.is_empty() && part != tok && is_sensitive_token(part))
        {
            return true;
        }
    }
    tok.contains(':') && has_sensitive_colon_structure(tok)
}

fn has_bracketed_ip(tok: &str) -> bool {
    let mut rest = tok;
    while let Some(open) = rest.find('[') {
        let Some(after_open) = rest.get(open + 1..) else {
            break;
        };
        let Some(close) = after_open.find(']') else {
            break;
        };
        if let Some(inner) = after_open.get(..close)
            && inner.parse::<IpAddr>().is_ok()
        {
            return true;
        }
        rest = after_open.get(close + 1..).unwrap_or("");
    }
    false
}

fn has_sensitive_colon_structure(tok: &str) -> bool {
    // Check colon-delimited suffixes (e.g. `upstream:redis.default:6379`, `peer:2001:db8::1`,
    // `job:QmXrTaYp_ZkJdHiVB-wyT`).
    for (idx, ch) in tok.char_indices() {
        if ch == ':'
            && let Some(suffix) = tok.get(idx + 1..)
            && !suffix.is_empty()
            && is_sensitive_atom(suffix)
        {
            return true;
        }
    }
    let parts: Vec<&str> = tok.split(':').collect();
    if parts
        .iter()
        .any(|part| !part.is_empty() && is_sensitive_atom(part))
    {
        return true;
    }
    // Check adjacent colon pairs for embedded `host:port` or nested `key:value` secrets
    // (e.g. `upstream:redis.default:6379:timeout`, `db:password:samplevalue`).
    for pair in parts.windows(2) {
        let Some(&left) = pair.first() else {
            continue;
        };
        let Some(&right) = pair.get(1) else {
            continue;
        };
        if left.is_empty() || right.is_empty() {
            continue;
        }
        if is_sensitive_keyword_or_id(left) {
            return true;
        }
        if is_sensitive_atom(&format!("{left}:{right}")) {
            return true;
        }
    }
    // Check embedded IPv6 slices when `::` is surrounded by colon prefixes/suffixes
    // (e.g. `upstream:2001:db8::1:timeout`).
    if tok.contains("::") && parts.len() >= 3 && parts.len() <= 16 {
        for start in 0..parts.len() {
            for end in (start + 2)..parts.len() {
                if let Some(slice) = parts.get(start..=end) {
                    let joined = slice.join(":");
                    if joined.contains("::") && is_ip_or_hostport(&joined) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn is_sensitive_atom(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    if has_secret_prefix(&lower) || is_opaque_id_token(tok) || is_ip_or_hostport(tok) {
        return true;
    }
    if lower.split(['-', '_']).any(is_keyword_plus_digits) {
        return true;
    }
    if tok.contains('/') && !is_allowed_slash_token(tok) {
        return true;
    }
    if let Some((host, port)) = lower.rsplit_once(':')
        && !host.is_empty()
        && !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
        && (is_ip_or_hostport(host)
            || is_hostname_or_filename_token(host)
            || is_valid_hostname_with_port(host))
    {
        return true;
    }
    is_hostname_or_filename_token(&lower)
}

fn is_valid_hostname_with_port(lower_host: &str) -> bool {
    if !lower_host.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    let mut labels = 0_usize;
    for label in lower_host.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return false;
        }
        if !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            || !bytes.last().is_some_and(u8::is_ascii_alphanumeric)
            || !bytes
                .iter()
                .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return false;
        }
        labels = labels.saturating_add(1);
    }
    labels >= 1 && (labels >= 2 || lower_host.len() >= 2)
}

fn is_keyword_plus_digits(lower_part: &str) -> bool {
    for &kw in SENSITIVE_KEYWORDS {
        if let Some(rest) = lower_part.strip_prefix(kw)
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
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
            "B/s" | "KB/s" | "MB/s" | "GB/s" | "KiB/s" | "MiB/s" | "GiB/s" | "count/s"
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

fn is_canonical_dotted_identifier(lower: &str) -> bool {
    lower == REPORT_SCHEMA_ID
        || CANONICAL_UNAVAILABLE_SENSORS.contains(&lower)
        || CANONICAL_DELTAS.iter().any(|&(metric, _)| metric == lower)
}

fn is_hostname_or_filename_token(lower: &str) -> bool {
    if !lower.contains('.') {
        return false;
    }
    if lower
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'%' | b'+' | b'-'))
    {
        return false;
    }
    if is_canonical_dotted_identifier(lower) {
        return false;
    }
    if let Some((head, tail)) = lower.rsplit_once('.')
        && !head.is_empty()
        && SENSITIVE_DOT_SUFFIXES.contains(&tail)
    {
        return true;
    }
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
    if contains_embedded_uuid(tok) || has_long_hex_run(tok) || is_single_opaque_segment(tok) {
        return true;
    }
    if tok
        .split([':', '.'])
        .any(|part| !part.is_empty() && (has_long_hex_run(part) || is_single_opaque_segment(part)))
    {
        return true;
    }
    tok.split(['-', '_', ':', '.']).any(|seg| {
        let lower = seg.to_ascii_lowercase();
        has_secret_prefix(&lower) || has_long_hex_run(seg) || is_single_opaque_segment(seg)
    })
}

fn has_long_hex_run(tok: &str) -> bool {
    let mut run_len = 0_usize;
    for &b in tok.as_bytes() {
        if b.is_ascii_hexdigit() {
            run_len = run_len.saturating_add(1);
            if run_len >= 16 {
                return true;
            }
        } else {
            run_len = 0;
        }
    }
    false
}

fn is_single_opaque_segment(seg: &str) -> bool {
    if seg.len() >= 16 && seg.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if seg.len() >= 16 && seg.bytes().all(|b| b.is_ascii_alphanumeric()) {
        let digits = seg.bytes().filter(u8::is_ascii_digit).count();
        let letters = seg.bytes().filter(u8::is_ascii_alphabetic).count();
        if (digits >= 2 && letters >= 4) || (seg.len() >= 20 && digits >= 1 && letters >= 4) {
            return true;
        }
    }
    // Preserve whole-token URL-safe mixed-case opaque IDs (e.g. NanoIDs with >=1 upper and >=1 lower).
    seg.len() >= 20
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && seg.bytes().any(|b| b.is_ascii_uppercase())
        && seg.bytes().any(|b| b.is_ascii_lowercase())
}

fn contains_embedded_uuid(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    if bytes.len() < 36 {
        return false;
    }
    for window in bytes.windows(36) {
        let dashes = window.get(8) == Some(&b'-')
            && window.get(13) == Some(&b'-')
            && window.get(18) == Some(&b'-')
            && window.get(23) == Some(&b'-');
        if dashes
            && window
                .iter()
                .enumerate()
                .all(|(i, &b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
        {
            return true;
        }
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

fn is_ascii_digits(segment: &str) -> bool {
    !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_baro_version(version: &str) -> bool {
    if version.is_empty() || version.len() > 32 {
        return false;
    }
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let mut nums = core.split('.');
    let valid_core = nums.next().is_some_and(is_ascii_digits)
        && nums.next().is_some_and(is_ascii_digits)
        && nums.next().is_some_and(is_ascii_digits)
        && nums.next().is_none();
    if !valid_core {
        return false;
    }
    match pre {
        None => true,
        Some(pre) => {
            let mut parts = pre.split('.');
            let Some(channel) = parts.next() else {
                return false;
            };
            if !matches!(channel, "alpha" | "beta" | "rc" | "dev" | "pre") {
                return false;
            }
            match (parts.next(), parts.next()) {
                (None, None) => true,
                (Some(num), None) => is_ascii_digits(num),
                _ => false,
            }
        }
    }
}

fn validate_text_and_provenance(report: &IncidentReport) -> Result<(), ReportError> {
    let Some(header_version) = report.exported_by.strip_prefix("baro ") else {
        return Err(ReportError::InvalidData(String::from(
            "invalid exported_by header",
        )));
    };
    if report.exported_by.len() > 48 || !is_valid_baro_version(header_version) {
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
    if !is_valid_baro_version(&report.provenance.baro_version) {
        return Err(ReportError::InvalidData(String::from(
            "invalid provenance.baro_version",
        )));
    }
    validate_safe_text(
        &report.provenance.replay_hint,
        128,
        "provenance.replay_hint",
    )?;

    for sensor in &report.coverage.unavailable_sensors {
        if !CANONICAL_UNAVAILABLE_SENSORS.contains(&sensor.as_str()) {
            return Err(ReportError::InvalidData(String::from(
                "unavailable_sensors contains non-canonical entry",
            )));
        }
    }
    for item in &report.contradictory_evidence {
        if !CANONICAL_CONTRADICTION_CODES.contains(&item.code.as_str()) {
            return Err(ReportError::InvalidData(String::from(
                "contradictory_evidence.code is not a canonical Baro code",
            )));
        }
        validate_safe_text(&item.summary, 160, "contradictory_evidence.summary")?;
        validate_safe_text(
            &item.detail,
            MAX_TEXT_FIELD_CHARS,
            "contradictory_evidence.detail",
        )?;
    }
    for item in &report.uncertainties {
        if !CANONICAL_UNCERTAINTY_CODES.contains(&item.code.as_str()) {
            return Err(ReportError::InvalidData(String::from(
                "uncertainties.code is not a canonical Baro code",
            )));
        }
        validate_safe_text(&item.summary, 160, "uncertainties.summary")?;
        validate_safe_text(&item.detail, MAX_TEXT_FIELD_CHARS, "uncertainties.detail")?;
    }
    Ok(())
}

fn validate_measurements_and_deltas(report: &IncidentReport) -> Result<(), ReportError> {
    for delta in &report.deltas {
        let canonical = CANONICAL_DELTAS
            .iter()
            .any(|&(metric, unit)| metric == delta.metric && unit == delta.unit);
        if !canonical
            || !delta.target.is_finite()
            || delta.baseline.is_some_and(|v| !v.is_finite())
            || delta.delta.is_some_and(|v| !v.is_finite())
        {
            return Err(ReportError::InvalidData(String::from(
                "invalid metric delta field or unit",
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
    let required: [(&MeasuredValue, &str); 16] = [
        (&m.cpu_total, "%"),
        (&m.cpu_run_queue, "count"),
        (&m.memory_used, "%"),
        (&m.memory_available, "MiB"),
        (&m.memory_total, "MiB"),
        (&m.memory_active_anon, "MiB"),
        (&m.memory_cache, "MiB"),
        (&m.memory_swap_used, "MiB"),
        (&m.storage_read_rate, "MiB/s"),
        (&m.storage_write_rate, "MiB/s"),
        (&m.storage_busy, "%"),
        (&m.storage_await, "ms"),
        (&m.network_recv_rate, "MiB/s"),
        (&m.network_send_rate, "MiB/s"),
        (&m.network_drops_rate, "count/s"),
        (&m.network_errs_rate, "count/s"),
    ];
    for (mv, expected_unit) in required {
        validate_measured_unit(mv, expected_unit)?;
    }
    // Accept both canonical "pts" and legacy v1 "%" for offline reopen compatibility.
    if !m.memory_pressure.value.is_finite()
        || !matches!(m.memory_pressure.unit.as_str(), "pts" | "%")
    {
        return Err(ReportError::InvalidData(String::from(
            "invalid measurement value or mismatched unit",
        )));
    }

    let optional: [(Option<&MeasuredValue>, &str); 19] = [
        (m.cpu_psi_some10.as_ref(), "%"),
        (m.cpu_psi_full10.as_ref(), "%"),
        (m.cpu_irq_psi_some10.as_ref(), "%"),
        (m.cpu_irq_psi_full10.as_ref(), "%"),
        (m.cpu_temp.as_ref(), "degC"),
        (m.cpu_power.as_ref(), "W"),
        (m.memory_psi_some10.as_ref(), "%"),
        (m.memory_psi_full10.as_ref(), "%"),
        (m.gpu_max_busy.as_ref(), "%"),
        (m.gpu_total_vram_used.as_ref(), "MiB"),
        (m.gpu_total_vram_total.as_ref(), "MiB"),
        (m.gpu_max_temp.as_ref(), "degC"),
        (m.gpu_total_power.as_ref(), "W"),
        (m.storage_psi_some10.as_ref(), "%"),
        (m.storage_psi_full10.as_ref(), "%"),
        (m.frame_frametime.as_ref(), "ms"),
        (m.frame_gpu_busy.as_ref(), "ms"),
        (m.frame_one_pct_low.as_ref(), "fps"),
        (m.total_power.as_ref(), "W"),
    ];
    for (maybe_mv, expected_unit) in optional {
        if let Some(mv) = maybe_mv {
            validate_measured_unit(mv, expected_unit)?;
        }
    }
    Ok(())
}

fn validate_measured_unit(mv: &MeasuredValue, expected_unit: &str) -> Result<(), ReportError> {
    if !mv.value.is_finite() || mv.unit != expected_unit {
        return Err(ReportError::InvalidData(String::from(
            "invalid measurement value or mismatched unit",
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
            || wl.application.chars().count() > 64
            || wl.application.starts_with('.')
            || wl.application.contains(['/', '\\'])
            || wl.application.chars().any(char::is_whitespace)
            || script_runtime_label(&wl.application).is_some()
            || has_sensitive_dot_suffix(&wl.application)
            || contains_private_or_cmdline_token(&wl.application)
        {
            return Err(ReportError::InvalidData(String::from(
                "workload application contains forbidden path or private token",
            )));
        }
        validate_safe_text(&wl.note, MAX_TEXT_FIELD_CHARS, "workload.note")?;
        validate_measured_unit(&wl.cpu, "%")?;
        validate_measured_unit(&wl.rss, "MiB")?;
        validate_measured_unit(&wl.vram, "MiB")?;
        validate_measured_unit(&wl.io_rate, "MiB/s")?;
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
    if !report.task_markers.markers.is_empty() && !report.task_markers.present {
        return Err(ReportError::InvalidData(String::from(
            "task_markers.present must be true when markers are non-empty",
        )));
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
        if mk.producer_redacted && !is_prefixed_numeric_alias(&mk.producer, "producer-") {
            return Err(ReportError::InvalidData(String::from(
                "redacted producer must use producer-N alias",
            )));
        }
        if !is_safe_identifier_label(&mk.producer, MAX_PRODUCER_ALIAS_CHARS) {
            return Err(ReportError::InvalidData(String::from(
                "task marker producer failed strict redaction check",
            )));
        }
        if mk.scope_redacted && !is_prefixed_numeric_alias(&mk.scope, "scope-") {
            return Err(ReportError::InvalidData(String::from(
                "redacted scope must use scope-N alias",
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
        if mk.text_redacted && mk.approved_summary.is_some() {
            return Err(ReportError::InvalidData(String::from(
                "task marker cannot retain approved_summary when text_redacted is true",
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

fn validate_safe_text(val: &str, max_chars: usize, field: &'static str) -> Result<(), ReportError> {
    if val.chars().count() > max_chars || contains_private_or_cmdline_token(val) {
        return Err(ReportError::InvalidData(format!(
            "{field} violates strict redaction or length bounds"
        )));
    }
    Ok(())
}
