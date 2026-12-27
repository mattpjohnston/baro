use std::io::{self, Write};

use baro_core::lens::ExtraWorkloadColumn;
use baro_core::profiles::{Grouping, Metric, Profile, SortBy, Trigger};
use barod::client::{edit_lenses, load_lenses};
use barod::preferences::{LensEdit, prefer_lens_for_cli_host, prefer_lens_for_cli_local};
use clap::{Args, Subcommand};

#[derive(Debug, Subcommand)]
pub(crate) enum LensAction {
    /// List visible shortcuts, hidden lenses and host preferences.
    List {
        /// Print the complete saved settings including filters and triggers.
        #[arg(long)]
        json: bool,
    },
    /// Create a lens, optionally copying an existing lens.
    Create {
        name: String,
        #[arg(long, default_value = "Default")]
        from: String,
        #[command(flatten)]
        options: Options,
    },
    /// Change any subset of a lens's settings.
    Edit {
        name: String,
        #[command(flatten)]
        options: Options,
    },
    /// Rename a lens and update host preferences.
    Rename { name: String, new_name: String },
    /// Put a lens at a one-based position among presets and custom lenses, including hidden ones.
    Move { name: String, position: usize },
    /// Remove Auto or a lens from shortcuts and automatic selection.
    Hide { name: String },
    /// Make a hidden lens available again.
    Show { name: String },
    /// Delete a preset or custom lens and clear its host preferences.
    Delete { name: String },
    /// Add back a deleted factory preset without overwriting existing lenses.
    Restore { name: String },
    /// Choose a starting lens by host label, or pass `--local` for the physical local machine.
    /// Use Default to clear the preference.
    Prefer {
        /// Target the physical local machine even when `hosts.json` contains a saved host named `local`.
        #[arg(long)]
        local: bool,
        /// Host label (or lens name when `--local` is passed).
        #[arg(value_name = "HOST_OR_LENS")]
        first: String,
        /// Lens name to prefer, or Default to clear (omit when `--local` is passed).
        #[arg(value_name = "NAME")]
        second: Option<String>,
    },
}

#[derive(Debug, Args)]
pub(crate) struct Options {
    /// Comma-separated subsystem rows: cpu,memory,gpu,storage,network,frame.
    #[arg(long,value_delimiter=',',value_parser=parse_metric)]
    metrics: Option<Vec<Metric>>,
    /// Show the pressure ribbon where space allows.
    #[arg(long)]
    ribbon: Option<bool>,
    /// Trailing workload column: io or vram.
    #[arg(long, value_parser=parse_column)]
    column: Option<ExtraWorkloadColumn>,
    /// Order within each attention bucket: cpu, memory, vram, io or name.
    #[arg(long,value_parser=parse_sort)]
    sort: Option<SortBy>,
    /// Group by workload or process.
    #[arg(long,value_parser=parse_group)]
    group: Option<Grouping>,
    /// Match a substring of a workload, directory, session or process name. Empty clears it.
    #[arg(long)]
    filter: Option<String>,
    /// Allow Auto to select this lens on frames, compute, sessions, storage or never.
    #[arg(long,value_parser=parse_trigger)]
    when: Option<Trigger>,
    /// Memory pressure warning score (1–81).
    #[arg(long)]
    memory_warning: Option<u8>,
    /// CPU PSI some warning percentage (1–100).
    #[arg(long)]
    cpu_psi_warning: Option<u8>,
}

fn parse_metric(raw: &str) -> Result<Metric, serde_json::Error> {
    serde_json::from_value(raw.into())
}
fn parse_sort(raw: &str) -> Result<SortBy, serde_json::Error> {
    serde_json::from_value(raw.into())
}
fn parse_column(raw: &str) -> Result<ExtraWorkloadColumn, serde_json::Error> {
    serde_json::from_value(raw.into())
}
fn parse_group(raw: &str) -> Result<Grouping, serde_json::Error> {
    serde_json::from_value(raw.into())
}
fn parse_trigger(raw: &str) -> Result<Trigger, serde_json::Error> {
    serde_json::from_value(raw.into())
}

impl Options {
    fn apply(self, p: &mut Profile) {
        if let Some(metrics) = self.metrics {
            p.metrics = metrics;
        }
        if let Some(filter) = self.filter {
            p.filter = filter;
        }
        p.ribbon = self.ribbon.unwrap_or(p.ribbon);
        p.column = self.column.unwrap_or(p.column);
        p.grouping = self.group.unwrap_or(p.grouping);
        p.sort = self.sort.unwrap_or(p.sort);
        p.when = self.when.unwrap_or(p.when);
        p.memory_warning = self.memory_warning.unwrap_or(p.memory_warning);
        p.cpu_psi_warning = self.cpu_psi_warning.unwrap_or(p.cpu_psi_warning);
    }
}

fn list(json: bool) -> io::Result<()> {
    let book = load_lenses()?;
    let mut out = io::stdout().lock();
    if json {
        return writeln!(out, "{}", serde_json::to_string_pretty(&book)?);
    }
    for (index, name) in book.visible().enumerate() {
        if index < 9 {
            writeln!(out, "{}  {name}", index + 1)?;
        } else {
            writeln!(out, "   {name}")?;
        }
    }
    if book.config().hide_auto {
        writeln!(out, "-  Auto (hidden)")?;
    }
    for p in book.config().profiles.iter().filter(|p| p.hidden) {
        writeln!(out, "-  {} (hidden)", p.name)?;
    }
    for (key, name) in &book.config().peer_hosts {
        writeln!(
            out,
            "{} → {name}",
            baro_core::profiles::format_peer_host_display(key)
        )?;
    }
    for (host, name) in &book.config().hosts {
        writeln!(out, "{host} → {name}")?;
    }
    Ok(())
}

pub(crate) fn run(action: LensAction) -> io::Result<()> {
    if let LensAction::List { json } = action {
        return list(json);
    }
    if let LensAction::Prefer {
        local,
        first,
        second,
    } = action
    {
        return match (local, second) {
            (true, None) => prefer_lens_for_cli_local(&first).map(|_| ()),
            (true, Some(_)) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Pass either `baro lenses prefer --local <NAME>` or `baro lenses prefer <HOST> <NAME>`, not both",
            )),
            (false, Some(name)) => prefer_lens_for_cli_host(&first, &name).map(|_| ()),
            (false, None) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Missing lens name; pass `baro lenses prefer <HOST> <NAME>` or `baro lenses prefer --local <NAME>`",
            )),
        };
    }
    edit_lenses(move |config| {
        let edit = match action {
            LensAction::List { .. } | LensAction::Prefer { .. } => {
                return Err("Handled before edit_lenses".into());
            }
            LensAction::Create {
                name,
                from,
                options,
            } => {
                LensEdit::Create {
                    name: name.clone(),
                    from,
                }
                .apply(config)?;
                options.apply(config.profile_mut(&name)?);
                return Ok(());
            }
            LensAction::Edit { name, options } => {
                let mut profile = config.profile_mut(&name)?.clone();
                options.apply(&mut profile);
                LensEdit::Replace {
                    original: name,
                    profile,
                }
            }
            LensAction::Rename { name, new_name } => {
                let mut profile = config.profile_mut(&name)?.clone();
                profile.name = new_name;
                LensEdit::Replace {
                    original: name,
                    profile,
                }
            }
            LensAction::Move { name, position } => LensEdit::Move { name, position },
            LensAction::Hide { name } => LensEdit::SetHidden { name, hidden: true },
            LensAction::Show { name } => LensEdit::SetHidden {
                name,
                hidden: false,
            },
            LensAction::Delete { name } => LensEdit::Delete(name),
            LensAction::Restore { name } => LensEdit::Restore(name),
        };
        edit.apply(config)
    })
}
