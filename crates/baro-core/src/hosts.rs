use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::types::{HealthState, HostId, Percent, Watts};

/// Failure validating a peer endpoint URI at the configuration or CLI boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointParseError {
    Empty,
    MissingScheme,
    UnsupportedScheme(String),
    InvalidTarget(String),
    InvalidPort(String),
}

impl fmt::Display for EndpointParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("endpoint cannot be empty"),
            Self::MissingScheme => {
                f.write_str("endpoint must specify a scheme (`unix://`, `tcp://`, or `ssh://`)")
            }
            Self::UnsupportedScheme(s) => write!(f, "unsupported endpoint scheme `{s}`"),
            Self::InvalidTarget(msg) => write!(f, "invalid endpoint target: {msg}"),
            Self::InvalidPort(raw) => write!(f, "invalid port `{raw}`"),
        }
    }
}

impl std::error::Error for EndpointParseError {}

/// Ordered connection endpoint for a local or remote `barod` peer.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Endpoint {
    /// Local Unix domain socket (or ssh-forwarded socket).
    Unix(PathBuf),
    /// Direct TCP endpoint (`host:port`).
    Tcp { host: String, port: u16 },
    /// SSH stdio tunnel (`ssh://[user@]host[:port][?bin=/path/to/barod]`).
    Ssh {
        target: String,
        port: Option<u16>,
        remote_bin: Option<String>,
    },
}

impl Endpoint {
    /// Parses and validates an endpoint URI at the user/config boundary.
    ///
    /// # Errors
    /// Returns [`EndpointParseError`] if the URI lacks a supported scheme or contains unsafe characters.
    pub fn parse(raw: &str) -> Result<Self, EndpointParseError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(EndpointParseError::Empty);
        }
        if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(EndpointParseError::InvalidTarget(String::from(
                "whitespace and control characters are forbidden",
            )));
        }
        let Some((scheme, rest)) = trimmed.split_once("://") else {
            return Err(EndpointParseError::MissingScheme);
        };
        match scheme {
            "unix" => parse_unix(rest),
            "tcp" => parse_tcp(rest),
            "ssh" => parse_ssh(rest),
            other => Err(EndpointParseError::UnsupportedScheme(other.to_string())),
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
            Self::Tcp { host, port } => write!(f, "tcp://{host}:{port}"),
            Self::Ssh {
                target,
                port,
                remote_bin,
            } => {
                write!(f, "ssh://{target}")?;
                if let Some(p) = port {
                    write!(f, ":{p}")?;
                }
                if let Some(bin) = remote_bin {
                    write!(f, "?bin={bin}")?;
                }
                Ok(())
            }
        }
    }
}

fn parse_unix(rest: &str) -> Result<Endpoint, EndpointParseError> {
    if rest.is_empty() {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "unix socket path cannot be empty",
        )));
    }
    Ok(Endpoint::Unix(PathBuf::from(rest)))
}

fn parse_tcp(rest: &str) -> Result<Endpoint, EndpointParseError> {
    let Some((host_raw, port_raw)) = rest.rsplit_once(':') else {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "tcp endpoint requires host:port",
        )));
    };
    if host_raw.is_empty() || host_raw.contains(['/', '@']) {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "invalid tcp host",
        )));
    }
    let port = parse_nonzero_port(port_raw)?;
    Ok(Endpoint::Tcp {
        host: host_raw.to_string(),
        port,
    })
}

fn parse_ssh(rest: &str) -> Result<Endpoint, EndpointParseError> {
    let (addr_part, query_part) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let remote_bin = match query_part {
        Some(q) => {
            let Some(bin) = q.strip_prefix("bin=") else {
                return Err(EndpointParseError::InvalidTarget(String::from(
                    "only `?bin=<path>` query is supported on ssh:// endpoints",
                )));
            };
            if bin.is_empty()
                || !bin
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
            {
                return Err(EndpointParseError::InvalidTarget(String::from(
                    "invalid remote barod binary path",
                )));
            }
            Some(bin.to_string())
        }
        None => None,
    };

    let (target, port) = if let Some((head, port_raw)) = addr_part.rsplit_once(':')
        && (!head.contains(':') || head.ends_with(']'))
    {
        (head, Some(parse_nonzero_port(port_raw)?))
    } else {
        (addr_part, None)
    };

    validate_ssh_target(target)?;
    Ok(Endpoint::Ssh {
        target: target.to_string(),
        port,
        remote_bin,
    })
}

fn parse_nonzero_port(raw: &str) -> Result<u16, EndpointParseError> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| EndpointParseError::InvalidPort(raw.to_string()))?;
    if port == 0 {
        return Err(EndpointParseError::InvalidPort(raw.to_string()));
    }
    Ok(port)
}

fn validate_ssh_target(target: &str) -> Result<(), EndpointParseError> {
    const FORBIDDEN: [char; 16] = [
        ';', '&', '|', '$', '`', '(', ')', '{', '}', '<', '>', '\\', '\'', '"', '*', '!',
    ];
    if target.is_empty() {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "ssh target cannot be empty",
        )));
    }
    if target.starts_with('-') {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "ssh target cannot start with '-'",
        )));
    }
    if target.chars().any(|c| FORBIDDEN.contains(&c)) {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "ssh target contains forbidden characters",
        )));
    }
    if let Some((user, host)) = target.split_once('@')
        && (user.is_empty() || host.is_empty() || host.starts_with('-') || host.contains('@'))
    {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "malformed user@host ssh target",
        )));
    }
    Ok(())
}

/// Configured remote peer entry stored in the persisted host registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostEntry {
    pub label: HostId,
    pub endpoints: Vec<Endpoint>,
    pub icon: Option<String>,
}

/// Ordered collection of configured peer hosts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRegistry {
    pub hosts: Vec<HostEntry>,
}

impl HostRegistry {
    /// Inserts or replaces an entry matching `entry.label`.
    pub fn upsert(&mut self, entry: HostEntry) {
        if let Some(existing) = self.hosts.iter_mut().find(|item| item.label == entry.label) {
            *existing = entry;
        } else {
            self.hosts.push(entry);
        }
    }

    /// Removes a host entry by label, returning `true` when present.
    pub fn remove(&mut self, label: &str) -> bool {
        let before = self.hosts.len();
        self.hosts.retain(|entry| entry.label.as_str() != label);
        self.hosts.len() != before
    }

    /// Looks up a configured host by label.
    #[must_use]
    pub fn get(&self, label: &str) -> Option<&HostEntry> {
        self.hosts
            .iter()
            .find(|entry| entry.label.as_str() == label)
    }

    /// All configured peer entries in registry order.
    #[must_use]
    pub fn list(&self) -> &[HostEntry] {
        &self.hosts
    }
}

/// Live transport connection state for a host shown in the switcher / rail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerStatus {
    Local,
    Connecting,
    Connected {
        rtt_ms: Option<u32>,
        transport: String,
    },
    Reconnecting {
        last_error: Option<String>,
    },
}

/// Lightweight summary of a host's live health, transport state, and ring depth.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerSummary {
    pub label: HostId,
    pub status: PeerStatus,
    pub health: HealthState,
    pub total_power_w: Option<Watts>,
    pub cpu_pct: Option<Percent>,
    pub frame_count: usize,
    pub last_timestamp_ms: Option<u64>,
}
