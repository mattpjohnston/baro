//! Scriptable CLI (`baro backup export|validate|preview|restore`) for portable settings backups.

use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};

use baro_core::backup::{
    ALWAYS_EXCLUDED, BackupError, BackupSection, ConflictPolicy, EntryStatus, ExportReport,
    ExportSelection, HostDetail, PortableBackupDiff, RestoreSelection, SETTINGS_BACKUP_SCHEMA,
    SectionSet, SettingsBackup,
};
use barod::backup::{
    BackupFileError, ExportError, RestoreError, RestorePreview, SettingsPaths, export_to_file,
    preview_backup, read_backup_file, restore,
};

/// Command succeeded (preview: the restore would be accepted).
pub const EXIT_OK: u8 = 0;
/// Local settings or the backup file could not be read or written.
pub const EXIT_RUNTIME: u8 = 1;
/// Invalid arguments, or a malformed, incompatible or invalid backup.
pub const EXIT_INVALID: u8 = 2;
/// Conflicts (under `--on-conflict fail`) or missing lens references block the restore.
pub const EXIT_BLOCKED: u8 = 3;

/// Help text listing sections, policies and exit codes for `baro backup`.
pub const BACKUP_AFTER_HELP: &str = "Sections (--include, comma-separated; default all):\n  preferences       Appearance, themes, motion, density and terminal colors\n  lenses            Lens definitions, visibility and order\n  host_preferences  Which lens each host opens with\n  hosts             Saved hosts with tcp:// and ssh:// routes (--hosts picks labels)\n\nNever included: daemon settings, pairing keys and pair:// trust, access grants,\ndevice policy, tokens, unix:// sockets, telemetry. Restoring never connects to a host.\n\nConflict policies (--on-conflict; default fail):\n  fail       Refuse the restore while any customized local value differs\n  skip       Keep local values for conflicts and restore the rest\n  overwrite  Replace conflicting local values with the backup's\n\nExit codes:\n  0  Command succeeded (preview: restore would be accepted)\n  1  Settings or backup file could not be read or written; nothing changed\n  2  Invalid arguments, or a malformed, incompatible or invalid backup\n  3  Conflicts or missing lens references block the restore; nothing changed";

/// Exit-code-carrying error for `baro backup` commands.
#[derive(Debug)]
pub struct BackupCliError {
    pub exit_code: u8,
    pub code: &'static str,
    pub message: String,
}

impl BackupCliError {
    fn new(exit_code: u8, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            code,
            message: message.into(),
        }
    }

    fn runtime(message: impl fmt::Display) -> Self {
        Self::new(EXIT_RUNTIME, "io", message.to_string())
    }

    fn usage(message: impl Into<String>) -> Self {
        Self::new(EXIT_INVALID, "usage", message)
    }
}

impl From<BackupError> for BackupCliError {
    fn from(err: BackupError) -> Self {
        Self::new(EXIT_INVALID, err.code(), err.to_string())
    }
}

impl From<BackupFileError> for BackupCliError {
    fn from(err: BackupFileError) -> Self {
        match err {
            BackupFileError::Io(err) => Self::runtime(err),
            BackupFileError::Invalid(err) => err.into(),
        }
    }
}

impl fmt::Display for BackupCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BackupCliError {}

/// Conflict policy flag values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum CliConflictPolicy {
    #[default]
    Fail,
    Skip,
    Overwrite,
}

impl From<CliConflictPolicy> for ConflictPolicy {
    fn from(val: CliConflictPolicy) -> Self {
        match val {
            CliConflictPolicy::Fail => Self::Fail,
            CliConflictPolicy::Skip => Self::Skip,
            CliConflictPolicy::Overwrite => Self::Overwrite,
        }
    }
}

/// Subcommands under `baro backup`.
#[derive(Debug, Subcommand)]
pub enum BackupAction {
    /// Export allowlisted settings to a private backup file (`0600` on Unix).
    Export {
        /// Backup file to write.
        #[arg(long)]
        file: PathBuf,
        /// Sections to include (comma-separated; default all).
        #[arg(long, value_name = "SECTIONS")]
        include: Option<String>,
        /// Saved host labels to include (comma-separated; default all).
        #[arg(long, value_name = "LABELS")]
        hosts: Option<String>,
        /// Replace an existing file at `--file`.
        #[arg(long)]
        force: bool,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Check that a backup file is valid and list what it contains.
    Validate {
        /// Backup file to read.
        #[arg(long)]
        file: PathBuf,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Compare a backup with local settings without changing anything.
    Preview {
        #[command(flatten)]
        args: RestoreArgs,
    },
    /// Apply a backup to local settings atomically (requires `--yes`).
    Restore {
        #[command(flatten)]
        args: RestoreArgs,
        /// Confirm the restore noninteractively. Without it nothing is written.
        #[arg(long)]
        yes: bool,
    },
}

/// Shared flags for `preview` and `restore`.
#[derive(Debug, clap::Args)]
pub struct RestoreArgs {
    /// Backup file to read.
    #[arg(long)]
    pub file: PathBuf,
    /// Sections to restore (comma-separated; default everything in the backup).
    #[arg(long, value_name = "SECTIONS")]
    pub include: Option<String>,
    /// Host labels from the backup to restore (comma-separated; default all).
    #[arg(long, value_name = "LABELS")]
    pub hosts: Option<String>,
    /// What to do when a customized local value differs.
    #[arg(long, value_enum, default_value_t = CliConflictPolicy::Fail)]
    pub on_conflict: CliConflictPolicy,
    /// Print structured JSON output to stdout.
    #[arg(long)]
    pub json: bool,
}

fn parse_hosts(raw: Option<&str>) -> Result<Option<BTreeSet<String>>, BackupCliError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let set: BTreeSet<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
        .collect();
    if set.is_empty() {
        return Err(BackupCliError::usage(
            "--hosts needs at least one host label",
        ));
    }
    Ok(Some(set))
}

fn require_hosts_section(
    sections: SectionSet,
    hosts: Option<&BTreeSet<String>>,
) -> Result<(), BackupCliError> {
    if hosts.is_some() && !sections.contains(BackupSection::Hosts) {
        return Err(BackupCliError::usage(
            "--hosts needs the hosts section in --include",
        ));
    }
    Ok(())
}

const fn action_name(action: &BackupAction) -> &'static str {
    match action {
        BackupAction::Export { .. } => "export",
        BackupAction::Validate { .. } => "validate",
        BackupAction::Preview { .. } => "preview",
        BackupAction::Restore { .. } => "restore",
    }
}

const fn wants_json(action: &BackupAction) -> bool {
    match action {
        BackupAction::Export { json, .. } | BackupAction::Validate { json, .. } => *json,
        BackupAction::Preview { args } | BackupAction::Restore { args, .. } => args.json,
    }
}

/// Executes `baro backup …` against the default settings paths, writing text or JSON to `out`.
///
/// # Errors
/// Returns [`BackupCliError`] carrying the documented exit code. With `--json`, a structured
/// error object is also written to `out`.
pub fn run_backup_action(
    action: &BackupAction,
    out: &mut impl Write,
) -> Result<(), BackupCliError> {
    let result = dispatch(action, &SettingsPaths::from_env(), out);
    if let Err(err) = &result
        && wants_json(action)
        && err.code != "blocked"
    {
        let payload = json!({
            "ok": false,
            "command": action_name(action),
            "exit_code": err.exit_code,
            "error": { "code": err.code, "message": err.message },
        });
        emit_json(out, &payload)?;
    }
    result
}

fn dispatch(
    action: &BackupAction,
    paths: &SettingsPaths,
    out: &mut impl Write,
) -> Result<(), BackupCliError> {
    match action {
        BackupAction::Export {
            file,
            include,
            hosts,
            force,
            json,
        } => {
            let sections = include
                .as_deref()
                .map_or(Ok(SectionSet::all()), SectionSet::parse_list)?;
            let hosts = parse_hosts(hosts.as_deref())?;
            require_hosts_section(sections, hosts.as_ref())?;
            let report = export_to_file(paths, &ExportSelection { sections, hosts }, file, *force)
                .map_err(|err| match err {
                    ExportError::Exists(_) => {
                        BackupCliError::usage(format!("{err}. Pass --force to replace it"))
                    }
                    ExportError::Io(err) => BackupCliError::runtime(err),
                    ExportError::Write(err) => BackupCliError::runtime(err),
                    ExportError::Invalid(err) => err.into(),
                })?;
            if *json {
                return emit_json(
                    out,
                    &json!({ "ok": true, "command": "export", "file": file.display().to_string(), "schema": SETTINGS_BACKUP_SCHEMA, "report": report }),
                );
            }
            write_export_text(out, file, &report).map_err(BackupCliError::runtime)
        }
        BackupAction::Validate { file, json } => {
            let backup = read_backup_file(file)?;
            if *json {
                return emit_json(
                    out,
                    &json!({ "ok": true, "command": "validate", "file": file.display().to_string(), "summary": backup.summary() }),
                );
            }
            write_validate_text(out, file, &backup).map_err(BackupCliError::runtime)
        }
        BackupAction::Preview { args } => run_restore(args, false, paths, out),
        BackupAction::Restore { yes: false, .. } => Err(BackupCliError::usage(
            "restore changes local settings. Review with `baro backup preview`, then pass --yes to apply",
        )),
        BackupAction::Restore { args, yes: true } => run_restore(args, true, paths, out),
    }
}

fn run_restore(
    args: &RestoreArgs,
    confirmed: bool,
    paths: &SettingsPaths,
    out: &mut impl Write,
) -> Result<(), BackupCliError> {
    let command = if confirmed { "restore" } else { "preview" };
    let backup = read_backup_file(&args.file)?;
    let sections = args
        .include
        .as_deref()
        .map_or_else(|| Ok(backup.sections()), SectionSet::parse_list)?;
    let hosts = parse_hosts(args.hosts.as_deref())?;
    require_hosts_section(sections, hosts.as_ref())?;
    let policy = ConflictPolicy::from(args.on_conflict);
    let RestorePreview { current, plan } = preview_backup(
        paths,
        &backup,
        &RestoreSelection { sections, hosts },
        policy,
    )?;
    let blocked = plan.diff.blocked_reason();
    let file = args.file.display().to_string();

    if let Some(reason) = blocked {
        if args.json {
            emit_json(
                out,
                &json!({ "ok": false, "command": command, "file": file, "exit_code": EXIT_BLOCKED, "blocked_reason": reason, "written": [], "diff": plan.diff }),
            )?;
        } else {
            write_diff_text(out, &args.file, &backup, &plan.diff)
                .and_then(|()| writeln!(out, "Blocked: {reason}"))
                .map_err(BackupCliError::runtime)?;
        }
        return Err(BackupCliError::new(
            EXIT_BLOCKED,
            "blocked",
            format!("restore blocked: {reason}"),
        ));
    }
    if !confirmed {
        if args.json {
            return emit_json(
                out,
                &json!({ "ok": true, "command": command, "file": file, "exit_code": EXIT_OK, "blocked_reason": Value::Null, "will_write": plan.has_writes(), "diff": plan.diff }),
            );
        }
        let verdict = if plan.has_writes() {
            "Ready to restore. Run `baro backup restore` with the same flags and --yes to apply."
        } else {
            "Nothing to restore; local settings already match."
        };
        return write_diff_text(out, &args.file, &backup, &plan.diff)
            .and_then(|()| writeln!(out, "{verdict}"))
            .map_err(BackupCliError::runtime);
    }
    if !args.json {
        write_diff_text(out, &args.file, &backup, &plan.diff).map_err(BackupCliError::runtime)?;
    }
    let report = restore(paths, &current, &plan).map_err(|err| match err {
        RestoreError::Blocked(reason) => BackupCliError::new(EXIT_BLOCKED, "blocked", reason),
        RestoreError::Stale => BackupCliError::new(EXIT_RUNTIME, "stale", err.to_string()),
        RestoreError::Failed { .. } => {
            BackupCliError::new(EXIT_RUNTIME, "restore_failed", err.to_string())
        }
    })?;
    if args.json {
        return emit_json(
            out,
            &json!({ "ok": true, "command": command, "file": file, "exit_code": EXIT_OK, "written": report.written, "diff": report.diff }),
        );
    }
    let written: Vec<&str> = report.written.iter().map(|f| f.file_name()).collect();
    if written.is_empty() {
        writeln!(out, "Nothing to restore; local settings already match.")
    } else {
        writeln!(out, "Restored {}.", written.join(", "))
    }
    .map_err(BackupCliError::runtime)
}

fn emit_json(out: &mut impl Write, payload: &Value) -> Result<(), BackupCliError> {
    serde_json::to_writer_pretty(&mut *out, payload)
        .map_err(BackupCliError::runtime)
        .and_then(|()| writeln!(out).map_err(BackupCliError::runtime))
}

fn write_hosts(out: &mut impl Write, hosts: &[HostDetail]) -> io::Result<()> {
    if hosts.is_empty() {
        return Ok(());
    }
    writeln!(out, "Host details included:")?;
    for host in hosts {
        writeln!(out, "  {}", host.one_line())?;
        for note in &host.notes {
            writeln!(out, "    {note}")?;
        }
    }
    Ok(())
}

fn write_export_text(out: &mut impl Write, file: &Path, report: &ExportReport) -> io::Result<()> {
    let sections: Vec<&str> = report.sections.iter().map(BackupSection::label).collect();
    writeln!(
        out,
        "Exported {} to {}",
        sections.join(", "),
        file.display()
    )?;
    write_hosts(out, &report.hosts)?;
    for omitted in &report.omitted_endpoints {
        writeln!(
            out,
            "Left out {}:// route on {}: {}",
            omitted.scheme, omitted.host, omitted.reason
        )?;
    }
    for host in &report.omitted_hosts {
        writeln!(out, "Left out host {host}: no portable routes")?;
    }
    writeln!(out, "Never included: {}", ALWAYS_EXCLUDED.join("; "))
}

fn write_validate_text(
    out: &mut impl Write,
    file: &Path,
    backup: &SettingsBackup,
) -> io::Result<()> {
    let summary = backup.summary();
    writeln!(
        out,
        "Valid {SETTINGS_BACKUP_SCHEMA} backup: {} (Baro {} on {})",
        file.display(),
        summary.meta.app_version,
        summary.meta.source_os
    )?;
    for section in summary.sections.iter() {
        let count = match section {
            BackupSection::Preferences => String::from("shared presentation preferences"),
            BackupSection::Lenses => format!("{} lens(es)", summary.lenses),
            BackupSection::HostPreferences => format!("{} choice(s)", summary.host_preferences),
            BackupSection::Hosts => format!("{} host(s)", summary.hosts.len()),
        };
        writeln!(out, "  {:<22} {count}", section.label())?;
    }
    write_hosts(out, &summary.hosts)
}

fn write_diff_text(
    out: &mut impl Write,
    file: &Path,
    backup: &SettingsBackup,
    diff: &PortableBackupDiff,
) -> io::Result<()> {
    let meta = backup.meta();
    writeln!(
        out,
        "Backup: {} (Baro {} on {})",
        file.display(),
        meta.app_version,
        meta.source_os
    )?;
    writeln!(
        out,
        "On conflict: {} ({})",
        diff.policy.as_str(),
        diff.policy.label().to_lowercase()
    )?;
    for section in diff.sections.iter() {
        writeln!(
            out,
            "{:<22} {}",
            section.label(),
            diff.counts_for(section).summary()
        )?;
        for entry in diff
            .entries
            .iter()
            .filter(|e| e.section == section && e.status != EntryStatus::Unchanged)
        {
            let change = entry.local.as_deref().map_or_else(
                || entry.incoming.clone(),
                |local| format!("{local} → {}", entry.incoming),
            );
            writeln!(
                out,
                "  {:<9} {}: {change} ({})",
                entry.status.label(),
                entry.key,
                entry.action.label()
            )?;
        }
    }
    for missing in &diff.missing_lens_references {
        writeln!(out, "Missing lens: {} → {}", missing.key, missing.lens)?;
    }
    write_hosts(out, &diff.included_hosts)?;
    if !diff.included_hosts.is_empty() {
        writeln!(
            out,
            "Import writes local files only; it never runs remote operations or imports device trust."
        )?;
    }
    Ok(())
}
