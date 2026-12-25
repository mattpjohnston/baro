use std::fmt;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};

use crate::pairing::{EndpointIdHex, validate_relay_url_syntax};
use crate::types::{HealthState, HostId, Percent, Watts};

/// Maximum number of direct socket address hints persisted on a `pair://` endpoint.
pub const MAX_PAIR_DIRECT_ADDRS: usize = 8;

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
            Self::MissingScheme => f.write_str(
                "endpoint must specify a scheme (`unix://`, `tcp://`, `pair://`, or `ssh://`)",
            ),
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
    /// Authenticated post-quantum `baro-net-pair` endpoint (`pair://<endpoint_id>[?relay=...&host_id=...&addr=...]`).
    Pair {
        endpoint_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        direct_addrs: Vec<String>,
    },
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
    Pair {
        endpoint_id: String,
        #[serde(default)]
        relay_url: Option<String>,
        #[serde(default)]
        host_id: Option<String>,
        #[serde(default)]
        direct_addrs: Vec<String>,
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
            RawEndpoint::Pair {
                endpoint_id,
                relay_url,
                host_id,
                direct_addrs,
            } => Self::Pair {
                endpoint_id: endpoint_id.trim().to_ascii_lowercase(),
                relay_url,
                host_id,
                direct_addrs,
            },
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
            Self::Pair {
                endpoint_id,
                relay_url,
                host_id,
                direct_addrs,
            } => validate_pair_components(
                endpoint_id,
                relay_url.as_deref(),
                host_id.as_deref(),
                direct_addrs,
            ),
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
            "pair" => parse_pair(rest)?,
            "ssh" => parse_ssh(rest)?,
            other => return Err(EndpointParseError::UnsupportedScheme(other.to_string())),
        };
        ep.validate()?;
        Ok(ep)
    }

    /// Returns true if `host` refers to a loopback, private LAN, or Tailscale tailnet address.
    #[must_use]
    pub fn is_tailnet_or_lan_host(host: &str) -> bool {
        let stripped = host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        if stripped == "localhost"
            || stripped.ends_with(".ts.net")
            || stripped
                .rsplit_once('.')
                .is_some_and(|(_, tld)| matches!(tld, "local" | "lan"))
        {
            return true;
        }
        match stripped.parse::<IpAddr>() {
            Ok(IpAddr::V4(v4)) => {
                let [a, b, ..] = v4.octets();
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || (a == 100 && (64..=127).contains(&b))
            }
            Ok(IpAddr::V6(v6)) => {
                let segs = v6.segments();
                let first = segs.first().copied().unwrap_or(0);
                v6.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
            }
            Err(_) => false,
        }
    }

    /// Canonical transport preference rank (`unix://` -> `tailnet/LAN` -> `pair://` -> `tcp://` -> `ssh://`).
    #[must_use]
    pub fn route_priority(&self) -> u8 {
        match self {
            Self::Unix(_) => 0,
            Self::Tcp { host, .. } if Self::is_tailnet_or_lan_host(host) => 1,
            Self::Pair { .. } => 2,
            Self::Tcp { .. } => 3,
            Self::Ssh { .. } => 4,
        }
    }

    /// Sorts and deduplicates endpoints in canonical preference order (`unix://` -> `tailnet/LAN` -> `pair://` -> `ssh://`).
    pub fn sort_by_route_priority(endpoints: &mut Vec<Self>) {
        endpoints.sort_by_key(Self::route_priority);
        let mut unique: Vec<Self> = Vec::with_capacity(endpoints.len());
        for ep in endpoints.drain(..) {
            if let Self::Pair {
                endpoint_id,
                relay_url,
                host_id,
                direct_addrs,
            } = ep
            {
                if let Some(Self::Pair {
                    relay_url: existing_relay,
                    host_id: existing_host,
                    direct_addrs: existing_addrs,
                    ..
                }) = unique.iter_mut().find(
                    |item| matches!(item, Self::Pair { endpoint_id: id, .. } if id == &endpoint_id),
                ) {
                    if existing_relay.is_none() {
                        *existing_relay = relay_url;
                    }
                    if existing_host.is_none() {
                        *existing_host = host_id;
                    }
                    for addr in direct_addrs {
                        if !existing_addrs.contains(&addr) {
                            existing_addrs.push(addr);
                        }
                    }
                } else {
                    unique.push(Self::Pair {
                        endpoint_id,
                        relay_url,
                        host_id,
                        direct_addrs,
                    });
                }
            } else if !unique.contains(&ep) {
                unique.push(ep);
            }
        }
        *endpoints = unique;
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
            Self::Tcp { host, port } => write!(f, "tcp://{host}:{port}"),
            Self::Pair {
                endpoint_id,
                relay_url,
                host_id,
                direct_addrs,
            } => {
                write!(f, "pair://{endpoint_id}")?;
                let mut sep = '?';
                if let Some(relay) = relay_url {
                    write!(f, "{sep}relay={relay}")?;
                    sep = '&';
                }
                if let Some(hid) = host_id {
                    write!(f, "{sep}host_id={hid}")?;
                    sep = '&';
                }
                for addr in direct_addrs {
                    write!(f, "{sep}addr={addr}")?;
                    sep = '&';
                }
                Ok(())
            }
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

fn parse_pair(rest: &str) -> Result<Endpoint, EndpointParseError> {
    let (eid_part, query_part) = match rest.split_once('?') {
        Some((e, q)) => (e, Some(q)),
        None => (rest, None),
    };
    let eid = EndpointIdHex::new(eid_part)
        .map_err(|err| EndpointParseError::InvalidTarget(err.to_string()))?;
    let mut relay_url: Option<String> = None;
    let mut host_id: Option<String> = None;
    let mut direct_addrs: Vec<String> = Vec::new();

    if let Some(query) = query_part {
        if query.is_empty() {
            return Err(EndpointParseError::InvalidTarget(String::from(
                "pair:// query string cannot be empty",
            )));
        }
        for param in query.split('&') {
            let Some((key, val)) = param.split_once('=') else {
                return Err(EndpointParseError::InvalidTarget(String::from(
                    "pair:// query parameters must use key=value syntax",
                )));
            };
            match key {
                "relay" => {
                    if relay_url.is_some() {
                        return Err(EndpointParseError::InvalidTarget(String::from(
                            "duplicate `relay` query parameter on pair:// endpoint",
                        )));
                    }
                    validate_relay_url_syntax(val).map_err(EndpointParseError::InvalidTarget)?;
                    relay_url = Some(val.to_owned());
                }
                "host_id" => {
                    if host_id.is_some() {
                        return Err(EndpointParseError::InvalidTarget(String::from(
                            "duplicate `host_id` query parameter on pair:// endpoint",
                        )));
                    }
                    let valid_id = HostId::new(val)
                        .map_err(|err| EndpointParseError::InvalidTarget(err.to_string()))?;
                    host_id = Some(valid_id.as_str().to_owned());
                }
                "addr" => {
                    let parsed: SocketAddr = val.parse().map_err(|_| {
                        EndpointParseError::InvalidTarget(format!(
                            "invalid direct socket address `{val}` on pair:// endpoint"
                        ))
                    })?;
                    if parsed.port() == 0 {
                        return Err(EndpointParseError::InvalidPort(String::from("0")));
                    }
                    let canonical = parsed.to_string();
                    if !direct_addrs.contains(&canonical) {
                        direct_addrs.push(canonical);
                    }
                }
                other => {
                    return Err(EndpointParseError::InvalidTarget(format!(
                        "unsupported query parameter `{other}` on pair:// endpoint"
                    )));
                }
            }
        }
    }

    Ok(Endpoint::Pair {
        endpoint_id: eid.as_str().to_owned(),
        relay_url,
        host_id,
        direct_addrs,
    })
}

fn validate_pair_components(
    endpoint_id: &str,
    relay_url: Option<&str>,
    host_id: Option<&str>,
    direct_addrs: &[String],
) -> Result<(), EndpointParseError> {
    let valid = EndpointIdHex::new(endpoint_id)
        .map_err(|err| EndpointParseError::InvalidTarget(err.to_string()))?;
    if valid.as_str() != endpoint_id {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "pair endpoint_id must be canonical 64-character lowercase hex",
        )));
    }
    if let Some(relay) = relay_url {
        validate_relay_url_syntax(relay).map_err(EndpointParseError::InvalidTarget)?;
    }
    if let Some(hid) = host_id {
        let _ =
            HostId::new(hid).map_err(|err| EndpointParseError::InvalidTarget(err.to_string()))?;
    }
    for addr in direct_addrs {
        let parsed: SocketAddr = addr.parse().map_err(|_| {
            EndpointParseError::InvalidTarget(format!(
                "invalid direct socket address `{addr}` on pair:// endpoint"
            ))
        })?;
        if parsed.port() == 0 {
            return Err(EndpointParseError::InvalidPort(String::from("0")));
        }
    }
    Ok(())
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

impl HostEntry {
    /// Returns the verified stable `host_id` carried by a `pair://` endpoint when present,
    /// falling back to `self.label`.
    #[must_use]
    pub fn stable_host_id(&self) -> &str {
        self.endpoints
            .iter()
            .find_map(|ep| match ep {
                Endpoint::Pair {
                    host_id: Some(hid), ..
                } => Some(hid.as_str()),
                _ => None,
            })
            .unwrap_or_else(|| self.label.as_str())
    }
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

    /// Inserts or updates a paired host entry under a user-chosen `label` without stamping
    /// `label` into `Endpoint::Pair.host_id`.
    ///
    /// Matches an existing entry first by `label`, then by `Endpoint::Pair.endpoint_id` (updating
    /// its `label` so the chosen alias resolves without creating duplicate entries). When merging
    /// a matching `endpoint_id`, incoming `direct_addrs` are placed first (deduplicated, capped at
    /// [`MAX_PAIR_DIRECT_ADDRS`]), incoming `relay_url` overrides when `Some`, and a previously
    /// pinned `host_id` is preserved when incoming `host_id` is `None`. When re-pairing an
    /// existing `label` with a different `endpoint_id`, stale `Endpoint::Pair` routes on that
    /// label are replaced so the newly accepted peer is always primary.
    pub fn upsert_paired_label(&mut self, label: HostId, mut endpoint: Endpoint) {
        let pair_eid = match &endpoint {
            Endpoint::Pair { endpoint_id, .. } => Some(endpoint_id.clone()),
            _ => None,
        };
        let label_matched = self.hosts.iter().any(|entry| entry.label == label);
        if label_matched
            && let Some(target_eid) = pair_eid.as_deref()
            && let Endpoint::Pair { host_id, .. } = &mut endpoint
        {
            for entry in &mut self.hosts {
                if entry.label == label {
                    continue;
                }
                entry.endpoints.retain(|ep| match ep {
                    Endpoint::Pair {
                        endpoint_id,
                        host_id: old_hid,
                        ..
                    } if endpoint_id == target_eid => {
                        if host_id.is_none() && old_hid.is_some() {
                            host_id.clone_from(old_hid);
                        }
                        false
                    }
                    _ => true,
                });
            }
            self.hosts
                .retain(|entry| entry.label == label || !entry.endpoints.is_empty());
        }

        let existing_idx = self
            .hosts
            .iter()
            .position(|entry| entry.label == label)
            .or_else(|| {
                let target_eid = pair_eid.as_deref()?;
                self.hosts.iter().position(|entry| {
                    entry.endpoints.iter().any(|ep| {
                        matches!(ep, Endpoint::Pair { endpoint_id, .. } if endpoint_id == target_eid)
                    })
                })
            });

        if let Some(existing) = existing_idx.and_then(|idx| self.hosts.get_mut(idx)) {
            existing.label = label;
            if let Endpoint::Pair {
                endpoint_id: new_eid,
                relay_url: new_relay,
                host_id: new_host_id,
                direct_addrs: new_addrs,
            } = endpoint
            {
                if let Some(Endpoint::Pair {
                    relay_url: cur_relay,
                    host_id: cur_host_id,
                    direct_addrs: cur_addrs,
                    ..
                }) = existing.endpoints.iter_mut().find(|ep| {
                    matches!(ep, Endpoint::Pair { endpoint_id, .. } if endpoint_id == &new_eid)
                }) {
                    if new_relay.is_some() {
                        *cur_relay = new_relay;
                    }
                    if new_host_id.is_some() {
                        *cur_host_id = new_host_id;
                    }
                    let mut merged: Vec<String> = Vec::with_capacity(MAX_PAIR_DIRECT_ADDRS);
                    for addr in new_addrs.into_iter().chain(cur_addrs.drain(..)) {
                        if merged.len() >= MAX_PAIR_DIRECT_ADDRS {
                            break;
                        }
                        if !merged.contains(&addr) {
                            merged.push(addr);
                        }
                    }
                    *cur_addrs = merged;
                } else {
                    existing
                        .endpoints
                        .retain(|ep| !matches!(ep, Endpoint::Pair { .. }));
                    existing.endpoints.push(Endpoint::Pair {
                        endpoint_id: new_eid,
                        relay_url: new_relay,
                        host_id: new_host_id,
                        direct_addrs: new_addrs,
                    });
                }
            } else {
                existing.endpoints.push(endpoint);
            }
            Endpoint::sort_by_route_priority(&mut existing.endpoints);
        } else {
            self.hosts.push(HostEntry {
                label,
                endpoints: vec![endpoint],
                icon: None,
            });
        }
    }

    /// Merges endpoints for a verified `stable_host_id` into one deduplicated entry, ordering routes
    /// canonically (`unix://` -> `tailnet/LAN` -> `pair://` -> `ssh://`).
    pub fn upsert_by_host_id(
        &mut self,
        stable_host_id: &HostId,
        label: HostId,
        mut endpoints: Vec<Endpoint>,
        icon: Option<String>,
    ) {
        let target_id = stable_host_id.as_str();
        for ep in &mut endpoints {
            if let Endpoint::Pair { host_id, .. } = ep
                && host_id.is_none()
            {
                *host_id = Some(target_id.to_owned());
            }
        }
        if let Some(existing) = self
            .hosts
            .iter_mut()
            .find(|entry| entry.stable_host_id() == target_id || entry.label == label)
        {
            existing.endpoints.extend(endpoints);
            Endpoint::sort_by_route_priority(&mut existing.endpoints);
            if existing.icon.is_none() {
                existing.icon = icon;
            }
        } else {
            Endpoint::sort_by_route_priority(&mut endpoints);
            self.hosts.push(HostEntry {
                label,
                endpoints,
                icon,
            });
        }
        self.deduplicate_by_host_id();
    }

    /// Collapses entries sharing the same verified `stable_host_id`, merging and sorting routes
    /// (`unix://` -> `tailnet/LAN` -> `pair://` -> `ssh://`).
    pub fn deduplicate_by_host_id(&mut self) {
        let mut merged: Vec<HostEntry> = Vec::with_capacity(self.hosts.len());
        for entry in self.hosts.drain(..) {
            let key = entry.stable_host_id().to_owned();
            if let Some(existing) = merged.iter_mut().find(|item| item.stable_host_id() == key) {
                existing.endpoints.extend(entry.endpoints);
                Endpoint::sort_by_route_priority(&mut existing.endpoints);
                if existing.icon.is_none() {
                    existing.icon = entry.icon;
                }
            } else {
                merged.push(entry);
            }
        }
        self.hosts = merged;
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
