use std::fmt;
use std::net::Ipv6Addr;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};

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
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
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

#[derive(Deserialize)]
enum RawEndpoint {
    Unix(PathBuf),
    Tcp {
        host: String,
        port: u16,
    },
    Ssh {
        target: String,
        port: Option<u16>,
        remote_bin: Option<String>,
    },
}

impl<'de> Deserialize<'de> for Endpoint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawEndpoint::deserialize(deserializer)?;
        let endpoint = match raw {
            RawEndpoint::Unix(path) => Self::Unix(path),
            RawEndpoint::Tcp { host, port } => Self::Tcp { host, port },
            RawEndpoint::Ssh {
                target,
                port,
                remote_bin,
            } => Self::Ssh {
                target,
                port,
                remote_bin,
            },
        };
        endpoint.validate().map_err(serde::de::Error::custom)?;
        Ok(endpoint)
    }
}

impl Endpoint {
    /// Validates all internal fields of an [`Endpoint`] after parsing or deserialization.
    ///
    /// # Errors
    /// Returns [`EndpointParseError`] if any field is empty, has port `0`, or contains unsafe tokens.
    pub fn validate(&self) -> Result<(), EndpointParseError> {
        match self {
            Self::Unix(path) => {
                let raw = path.as_os_str().to_string_lossy();
                if raw.trim().is_empty() || raw.chars().any(char::is_control) {
                    return Err(EndpointParseError::InvalidTarget(String::from(
                        "unix socket path cannot be empty or contain control characters",
                    )));
                }
                Ok(())
            }
            Self::Tcp { host, port } => {
                validate_tcp_host(host)?;
                if *port == 0 {
                    return Err(EndpointParseError::InvalidPort(String::from("0")));
                }
                Ok(())
            }
            Self::Ssh {
                target,
                port,
                remote_bin,
            } => {
                if *port == Some(0) {
                    return Err(EndpointParseError::InvalidPort(String::from("0")));
                }
                validate_ssh_components(target, remote_bin.as_deref())
            }
        }
    }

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
        let ep = match scheme {
            "unix" => parse_unix(rest)?,
            "tcp" => parse_tcp(rest)?,
            "ssh" => parse_ssh(rest)?,
            other => return Err(EndpointParseError::UnsupportedScheme(other.to_string())),
        };
        ep.validate()?;
        Ok(ep)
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
                f.write_str("ssh://")?;
                match target.split_once('@') {
                    Some((user, host)) if host.contains(':') => {
                        write!(f, "{user}@[{host}]")?;
                    }
                    None if target.contains(':') => {
                        write!(f, "[{target}]")?;
                    }
                    _ => f.write_str(target)?,
                }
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

/// Validates SSH destination and optional remote binary path before spawning `ssh`.
///
/// # Errors
/// Returns [`EndpointParseError`] if `target` or `remote_bin` violates injection or syntax guards.
pub fn validate_ssh_components(
    target: &str,
    remote_bin: Option<&str>,
) -> Result<(), EndpointParseError> {
    validate_ssh_target(target)?;
    if let Some(bin) = remote_bin {
        validate_remote_bin(bin)?;
    }
    Ok(())
}

fn validate_tcp_host(host: &str) -> Result<(), EndpointParseError> {
    if host.is_empty()
        || host.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '/' | '@' | ';' | '&' | '|' | '$')
        })
    {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "invalid tcp host",
        )));
    }
    Ok(())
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
    validate_tcp_host(host_raw)?;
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
            validate_remote_bin(bin)?;
            Some(bin.to_string())
        }
        None => None,
    };

    let (user_opt, host_and_port) = if let Some((u, rest_host)) = addr_part.split_once('@') {
        if rest_host.contains('@') || u.is_empty() {
            return Err(EndpointParseError::InvalidTarget(String::from(
                "malformed user@host ssh target",
            )));
        }
        (Some(u), rest_host)
    } else {
        (None, addr_part)
    };

    let (host, port) = parse_ssh_host_port(host_and_port)?;
    let target = match user_opt {
        Some(u) => format!("{u}@{host}"),
        None => host.to_string(),
    };
    validate_ssh_target(&target)?;
    Ok(Endpoint::Ssh {
        target,
        port,
        remote_bin,
    })
}

fn parse_ssh_host_port(host_and_port: &str) -> Result<(&str, Option<u16>), EndpointParseError> {
    if let Some(after_open) = host_and_port.strip_prefix('[') {
        let Some((inside, after_close)) = after_open.split_once(']') else {
            return Err(EndpointParseError::InvalidTarget(String::from(
                "unclosed IPv6 bracket in ssh target",
            )));
        };
        if inside.parse::<Ipv6Addr>().is_err() {
            return Err(EndpointParseError::InvalidTarget(String::from(
                "invalid IPv6 address inside brackets",
            )));
        }
        if after_close.is_empty() {
            return Ok((inside, None));
        }
        let Some(port_raw) = after_close.strip_prefix(':') else {
            return Err(EndpointParseError::InvalidTarget(String::from(
                "unexpected characters after bracketed IPv6 ssh host",
            )));
        };
        return Ok((inside, Some(parse_nonzero_port(port_raw)?)));
    }

    if host_and_port.parse::<Ipv6Addr>().is_ok() {
        return Ok((host_and_port, None));
    }
    if let Some((head, port_raw)) = host_and_port.rsplit_once(':') {
        return Ok((head, Some(parse_nonzero_port(port_raw)?)));
    }
    Ok((host_and_port, None))
}

fn validate_remote_bin(bin: &str) -> Result<(), EndpointParseError> {
    if bin.is_empty()
        || bin.starts_with('-')
        || !bin
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
    {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "invalid remote barod binary path",
        )));
    }
    Ok(())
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
    if target.is_empty() || target.starts_with('-') {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "ssh target cannot be empty or start with '-'",
        )));
    }
    if target
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '[' | ']'))
    {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "ssh target contains forbidden characters",
        )));
    }

    let (user_opt, host) = match target.split_once('@') {
        Some((u, h)) => {
            if h.contains('@')
                || u.is_empty()
                || u.starts_with('-')
                || !u
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                return Err(EndpointParseError::InvalidTarget(String::from(
                    "malformed user@host ssh target",
                )));
            }
            (Some(u), h)
        }
        None => (None, target),
    };
    let _ = user_opt;

    if host.is_empty() || host.starts_with('-') {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "malformed ssh host",
        )));
    }
    if host.contains(':') {
        if host.parse::<Ipv6Addr>().is_err() {
            return Err(EndpointParseError::InvalidTarget(String::from(
                "invalid IPv6 ssh host",
            )));
        }
    } else if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "ssh host contains forbidden characters",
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
    /// The client is sampling locally after the daemon could not start.
    LocalFallback {
        reason: String,
    },
}

impl PeerStatus {
    #[must_use]
    pub const fn is_waiting(&self) -> bool {
        matches!(self, Self::Connecting | Self::Reconnecting { .. })
    }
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
