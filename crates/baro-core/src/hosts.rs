use std::collections::BTreeSet;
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
        let stripped = stripped.strip_suffix('.').unwrap_or(&stripped);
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

    /// Returns the short, safe transport name without hostnames, socket paths, usernames, or query parameters.
    #[must_use]
    pub const fn transport_name(&self) -> &'static str {
        match self {
            Self::Unix(_) => "unix",
            Self::Tcp { .. } => "tcp",
            Self::Pair { .. } => "pair",
            Self::Ssh { .. } => "ssh",
        }
    }

    /// Returns the transport name of the primary (first) configured endpoint, if any.
    #[must_use]
    pub fn primary_transport(endpoints: &[Self]) -> Option<&'static str> {
        endpoints.first().map(Self::transport_name)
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
    if host.is_empty() {
        return Err(EndpointParseError::InvalidTarget(String::from(
            "invalid tcp host",
        )));
    }
    if host.starts_with('[') || host.ends_with(']') {
        let inside = host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .ok_or_else(|| EndpointParseError::InvalidTarget(String::from("invalid tcp host")))?;
        if inside.parse::<Ipv6Addr>().is_err() {
            return Err(EndpointParseError::InvalidTarget(String::from(
                "invalid tcp host",
            )));
        }
        return Ok(());
    }
    if host.parse::<IpAddr>().is_ok() {
        if host.contains(':') {
            return Err(EndpointParseError::InvalidTarget(String::from(
                "invalid tcp host",
            )));
        }
        return Ok(());
    }
    // One trailing dot is the DNS root of a fully qualified name (`lab.example.com.`).
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.starts_with('-')
        || name.ends_with('-')
        || name.split('.').any(str::is_empty)
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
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
                        EndpointParseError::InvalidTarget(String::from(
                            "invalid direct socket address on pair:// endpoint (expected ip:port)",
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
            EndpointParseError::InvalidTarget(String::from(
                "invalid direct socket address on pair:// endpoint (expected ip:port)",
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
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(EndpointParseError::InvalidPort(raw.to_string()));
    }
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

/// Stable origin distinguishing slot 0 (`local`), saved `hosts.json` entries, explicit
/// CLI aliases (`--peer name=uri`), and ad-hoc derived CLI URIs (`--peer uri` / `-S uri`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PeerOrigin {
    /// Local host (always slot 0).
    Local,
    /// Saved host entry in `hosts.json`, keyed by its registry label.
    Registry { key: HostId },
    /// Explicit CLI alias (`--peer alias=uri1,uri2`).
    CliAlias { label: HostId },
    /// Ad-hoc CLI URI (`--peer uri` or `-S uri`) whose display label is derived from its endpoints.
    CliAdHoc { endpoints: Vec<Endpoint> },
}

/// Returns whether `raw` uses the `local` sentinel (any case) or a namespaced [`PeerOrigin`]
/// preference prefix (`registry:`, `alias:`, `adhoc:`) and must therefore never be consulted or
/// deleted as a legacy bare display-label fallback.
#[must_use]
pub fn is_reserved_preference_key(raw: &str) -> bool {
    raw.eq_ignore_ascii_case("local")
        || raw.starts_with("registry:")
        || raw.starts_with("alias:")
        || raw.starts_with("adhoc:")
}

/// Returns whether `key` is a canonical [`PeerOrigin::preference_key`] accepted in
/// `LensConfig::peer_hosts`: `"local"`, `"registry:<host>"`, `"alias:<label>"`, or
/// `"adhoc:<32-lowercase-hex>"`.
#[must_use]
pub fn is_valid_peer_host_key(key: &str) -> bool {
    if key == "local" {
        return true;
    }
    if let Some(rest) = key
        .strip_prefix("registry:")
        .or_else(|| key.strip_prefix("alias:"))
    {
        return rest.trim() == rest && HostId::new(rest).is_ok();
    }
    if let Some(hex) = key.strip_prefix("adhoc:") {
        return hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    }
    false
}

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut schedule = [0u32; 64];
        for (slot, word) in schedule.iter_mut().take(16).zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word);
        }
        for idx in 16..64 {
            let w15 = schedule.get(idx - 15).copied().unwrap_or(0);
            let w2 = schedule.get(idx - 2).copied().unwrap_or(0);
            let w16 = schedule.get(idx - 16).copied().unwrap_or(0);
            let w7 = schedule.get(idx - 7).copied().unwrap_or(0);
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            if let Some(dst) = schedule.get_mut(idx) {
                *dst = w16.wrapping_add(s0).wrapping_add(w7).wrapping_add(s1);
            }
        }
        let [
            mut w0,
            mut w1,
            mut w2,
            mut w3,
            mut w4,
            mut w5,
            mut w6,
            mut w7,
        ] = state;
        for (word, k) in schedule.into_iter().zip(SHA256_K) {
            let s1 = w4.rotate_right(6) ^ w4.rotate_right(11) ^ w4.rotate_right(25);
            let ch = (w4 & w5) ^ ((!w4) & w6);
            let temp1 = w7
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = w0.rotate_right(2) ^ w0.rotate_right(13) ^ w0.rotate_right(22);
            let maj = (w0 & w1) ^ (w0 & w2) ^ (w1 & w2);
            let temp2 = s0.wrapping_add(maj);
            w7 = w6;
            w6 = w5;
            w5 = w4;
            w4 = w3.wrapping_add(temp1);
            w3 = w2;
            w2 = w1;
            w1 = w0;
            w0 = temp1.wrapping_add(temp2);
        }
        for (dst, delta) in state.iter_mut().zip([w0, w1, w2, w3, w4, w5, w6, w7]) {
            *dst = dst.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 32];
    for (dst, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *dst = word.to_be_bytes();
    }
    out
}

fn hash_adhoc_endpoints_hex(endpoints: &[Endpoint]) -> String {
    use std::fmt::Write as _;

    let mut payload = Vec::from(&b"baro.adhoc.v1\0"[..]);
    for ep in endpoints {
        let canonical = ep.to_string();
        payload.extend_from_slice(&(canonical.len() as u64).to_be_bytes());
        payload.extend_from_slice(canonical.as_bytes());
    }
    let digest = sha256_bytes(&payload);
    let mut hex = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

impl PeerOrigin {
    /// Stable, unconditionally namespaced, case-preserving storage key for per-host lens
    /// preferences in `LensConfig::peer_hosts`.
    ///
    /// Every origin maps injectively into its own namespace so no two distinct origins can ever
    /// collide across origins, cases, or legacy `LensConfig::hosts` entries:
    /// - [`PeerOrigin::Local`] -> `"local"`
    /// - [`PeerOrigin::Registry`] -> `format!("registry:{key}")` (verbatim)
    /// - [`PeerOrigin::CliAlias`] -> `format!("alias:{label}")` (verbatim)
    /// - [`PeerOrigin::CliAdHoc`] -> `"adhoc:<32-hex>"` via deterministic SHA-256 with zero
    ///   plaintext IP, hostname, or socket path leakage.
    #[must_use]
    pub fn preference_key(&self) -> String {
        match self {
            Self::Local => String::from("local"),
            Self::Registry { key } => format!("registry:{}", key.as_str()),
            Self::CliAlias { label } => format!("alias:{}", label.as_str()),
            Self::CliAdHoc { endpoints } => {
                format!("adhoc:{}", hash_adhoc_endpoints_hex(endpoints))
            }
        }
    }
}

/// Ordered collection of configured peer hosts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawHostRegistry")]
pub struct HostRegistry {
    pub hosts: Vec<HostEntry>,
    /// Saved host labels imported from a backup that stay offline until explicitly enabled.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub inactive_hosts: BTreeSet<String>,
}

struct RawHostRegistry {
    hosts: Vec<HostEntry>,
    inactive_hosts: BTreeSet<String>,
}

struct RawHostRegistryVisitor;

impl<'de> serde::de::Visitor<'de> for RawHostRegistryVisitor {
    type Value = RawHostRegistry;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a host registry JSON object with a `hosts` array")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut hosts: Option<Vec<HostEntry>> = None;
        let mut inactive_hosts: Option<BTreeSet<String>> = None;
        while let Some(key) = map.next_key::<String>()? {
            if key == "hosts" {
                if hosts.is_some() {
                    return Err(serde::de::Error::duplicate_field("hosts"));
                }
                hosts = Some(map.next_value()?);
            } else if key == "inactive_hosts" {
                if inactive_hosts.is_some() {
                    return Err(serde::de::Error::duplicate_field("inactive_hosts"));
                }
                inactive_hosts = Some(map.next_value()?);
            } else {
                return Err(serde::de::Error::custom(
                    "unknown field in host registry object; expected only `hosts`",
                ));
            }
        }
        let hosts = hosts.ok_or_else(|| serde::de::Error::missing_field("hosts"))?;
        Ok(RawHostRegistry {
            hosts,
            inactive_hosts: inactive_hosts.unwrap_or_default(),
        })
    }
}

impl<'de> Deserialize<'de> for RawHostRegistry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(RawHostRegistryVisitor)
    }
}

impl TryFrom<RawHostRegistry> for HostRegistry {
    type Error = String;

    fn try_from(raw: RawHostRegistry) -> Result<Self, String> {
        let registry = Self {
            hosts: raw.hosts,
            inactive_hosts: raw.inactive_hosts,
        };
        registry.validate()?;
        Ok(registry)
    }
}

impl HostRegistry {
    /// Validates that every host entry has a unique label, at least one valid endpoint, and a safe icon.
    ///
    /// # Errors
    /// Returns an actionable error string when duplicate labels, empty endpoints, or unsafe icons exist.
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::with_capacity(self.hosts.len());
        for entry in &self.hosts {
            if !seen.insert(entry.label.as_str()) {
                return Err(format!(
                    "duplicate host label `{}` in host registry",
                    entry.label.as_str()
                ));
            }
            if entry.endpoints.is_empty() {
                return Err(format!(
                    "host `{}` must specify at least one endpoint",
                    entry.label.as_str()
                ));
            }
            for ep in &entry.endpoints {
                ep.validate()
                    .map_err(|err| format!("host `{}`: {err}", entry.label.as_str()))?;
            }
            if let Some(icon) = &entry.icon
                && icon.chars().any(char::is_control)
            {
                return Err(format!(
                    "host `{}` icon cannot contain control characters",
                    entry.label.as_str()
                ));
            }
        }
        for label in &self.inactive_hosts {
            if !seen.contains(label.as_str()) {
                return Err(String::from("unknown host in inactive_hosts"));
            }
        }
        Ok(())
    }

    /// Returns whether `label` was imported inactive and must not auto-connect until enabled.
    #[must_use]
    pub fn is_inactive(&self, label: &str) -> bool {
        self.inactive_hosts.contains(label)
    }

    /// Marks an existing saved host as inactive so live clients do not auto-connect to it.
    pub fn mark_inactive(&mut self, label: &str) {
        if self.get(label).is_some() {
            self.inactive_hosts.insert(label.to_owned());
        }
    }

    /// Clears the inactive flag for `label`, returning `true` when it was inactive.
    pub fn activate(&mut self, label: &str) -> bool {
        self.inactive_hosts.remove(label)
    }

    /// Returns a registry containing only active hosts (excluding imported-inactive entries).
    #[must_use]
    pub fn active_registry(&self) -> Self {
        self.active_registry_with(&[])
    }

    /// Returns a registry containing active hosts plus any labels explicitly requested by the user.
    #[must_use]
    pub fn active_registry_with(&self, explicit_labels: &[&str]) -> Self {
        Self {
            hosts: self
                .hosts
                .iter()
                .filter(|entry| {
                    let label = entry.label.as_str();
                    !self.inactive_hosts.contains(label) || explicit_labels.contains(&label)
                })
                .cloned()
                .collect(),
            inactive_hosts: BTreeSet::new(),
        }
    }

    /// Returns the registry a live client may build workers from at launch: active hosts plus
    /// inactive ones named by `-S`/`--host` or `--peer`.
    ///
    /// `-S local` always means built-in localhost and a `-S` URI is always ad hoc, so neither
    /// admits an inactive saved host that happens to carry the same label. Likewise a `--peer`
    /// `name=uri` or bare URI is ad hoc, never a saved label.
    #[must_use]
    pub fn launch_registry(&self, host: Option<&str>, peers: &[String]) -> Self {
        let explicit: Vec<&str> = host
            .filter(|target| *target != "local" && !target.contains("://"))
            .into_iter()
            .chain(
                peers
                    .iter()
                    .map(String::as_str)
                    .filter(|peer| !peer.contains('=') && !peer.contains("://")),
            )
            .collect();
        self.active_registry_with(&explicit)
    }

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
    ///
    /// Pairing enables an inactive entry only when every route left on it is `pair://`. Imported
    /// `tcp://` or `ssh://` routes keep it inactive until the user enables it.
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

        let saved_label = label.as_str().to_owned();
        let mut stays_inactive = false;
        if let Some(existing) = existing_idx.and_then(|idx| self.hosts.get_mut(idx)) {
            let was_inactive = self.inactive_hosts.remove(existing.label.as_str());
            existing.label = label;
            merge_paired_endpoint(existing, endpoint);
            stays_inactive = was_inactive && has_unpaired_route(&existing.endpoints);
        } else {
            self.hosts.push(HostEntry {
                label,
                endpoints: vec![endpoint],
                icon: None,
            });
        }
        if stays_inactive {
            self.inactive_hosts.insert(saved_label);
        }
        self.inactive_hosts
            .retain(|name| self.hosts.iter().any(|entry| entry.label.as_str() == name));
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
            if !has_unpaired_route(&existing.endpoints) {
                self.inactive_hosts.remove(existing.label.as_str());
            }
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
        self.inactive_hosts
            .retain(|label| self.hosts.iter().any(|entry| entry.label.as_str() == label));
    }

    /// Removes a host entry by label, returning `true` when present.
    pub fn remove(&mut self, label: &str) -> bool {
        let before = self.hosts.len();
        self.hosts.retain(|entry| entry.label.as_str() != label);
        self.inactive_hosts.remove(label);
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

/// Whether any route was saved or imported rather than established by pairing.
fn has_unpaired_route(endpoints: &[Endpoint]) -> bool {
    endpoints
        .iter()
        .any(|ep| !matches!(ep, Endpoint::Pair { .. }))
}

fn merge_paired_endpoint(existing: &mut HostEntry, endpoint: Endpoint) {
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
        }) = existing
            .endpoints
            .iter_mut()
            .find(|ep| matches!(ep, Endpoint::Pair { endpoint_id, .. } if endpoint_id == &new_eid))
        {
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

/// Refreshes an active endpoint-change reconnecting notice when the tracked peer's rendered label
/// changes after live peer reconciliation, or clears it when that peer was removed.
pub fn sync_reconnecting_notice(
    host_notice: &mut Option<String>,
    reconnecting_origin: &mut Option<PeerOrigin>,
    current_label: Option<&str>,
) {
    if reconnecting_origin.is_none() {
        return;
    }
    let is_reconnecting = host_notice
        .as_deref()
        .is_some_and(|n| n.ends_with("endpoints changed; reconnecting"));
    if let Some(label) = current_label {
        if is_reconnecting {
            *host_notice = Some(format!("Host '{label}' endpoints changed; reconnecting"));
        }
    } else {
        if is_reconnecting {
            *host_notice = None;
        }
        *reconnecting_origin = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_name_hides_paths_hosts_and_query_details() {
        let eps = [
            (
                Endpoint::parse("unix:///private/secret/barod.sock").expect("unix"),
                "unix",
            ),
            (Endpoint::parse("tcp://10.0.0.5:47621").expect("tcp"), "tcp"),
            (
                Endpoint::parse(&format!(
                    "pair://{}?relay=https://relay.example.com/&addr=192.168.1.9:51234",
                    "a".repeat(64)
                ))
                .expect("pair"),
                "pair",
            ),
            (
                Endpoint::parse("ssh://admin@secret-host:2222?bin=/opt/internal/barod")
                    .expect("ssh"),
                "ssh",
            ),
        ];
        for (ep, expected) in &eps {
            assert_eq!(ep.transport_name(), *expected);
            assert_eq!(
                Endpoint::primary_transport(std::slice::from_ref(ep)),
                Some(*expected)
            );
        }
        assert_eq!(Endpoint::primary_transport(&[]), None);
    }

    #[test]
    fn launch_registry_ignores_ad_hoc_peers_when_admitting_inactive_hosts() {
        let endpoint = Endpoint::parse("tcp://127.0.0.1:47621").expect("tcp");
        let labels = [
            "lab",
            "gpu=tcp://10.0.0.5:47621",
            "a=b",
            "tcp://10.0.0.5:47621",
        ];
        let mut registry = HostRegistry::default();
        for label in labels {
            registry.upsert(HostEntry {
                label: HostId::new(label).expect("label"),
                endpoints: vec![endpoint.clone()],
                icon: None,
            });
            registry.mark_inactive(label);
        }
        let launch = registry.launch_registry(None, &labels.map(String::from));
        let admitted: Vec<&str> = launch.list().iter().map(|e| e.label.as_str()).collect();
        assert_eq!(admitted, ["lab"], "only a plain label names a saved host");
    }

    #[test]
    fn host_registry_deserialization_rejects_duplicates_empty_endpoints_and_control_icons() {
        let dup_json = r#"{"hosts":[
            {"label":"lab","endpoints":[{"Tcp":{"host":"127.0.0.1","port":47621}}],"icon":null},
            {"label":"lab","endpoints":[{"Tcp":{"host":"127.0.0.1","port":47622}}],"icon":null}
        ]}"#;
        assert!(serde_json::from_str::<HostRegistry>(dup_json).is_err());

        let empty_eps_json = r#"{"hosts":[{"label":"lab","endpoints":[],"icon":null}]}"#;
        assert!(serde_json::from_str::<HostRegistry>(empty_eps_json).is_err());

        let bad_icon_json = r#"{"hosts":[
            {"label":"lab","endpoints":[{"Tcp":{"host":"127.0.0.1","port":47621}}],"icon":"bad\nicon"}
        ]}"#;
        assert!(serde_json::from_str::<HostRegistry>(bad_icon_json).is_err());

        // Missing, misspelled, duplicate, or sequence-shaped registries must fail.
        assert!(serde_json::from_str::<HostRegistry>("{}").is_err());
        assert!(serde_json::from_str::<HostRegistry>(r#"{"host":[]}"#).is_err());
        assert!(serde_json::from_str::<HostRegistry>("[[]]").is_err());
        assert!(serde_json::from_str::<HostRegistry>("[]").is_err());
        assert!(serde_json::from_str::<HostRegistry>(r#"{"hosts":[],"hosts":[]}"#).is_err());
        assert!(serde_json::from_str::<HostRegistry>(r#"{"hosts":[],"unexpected":true}"#).is_err());
        // Valid empty registry still succeeds.
        assert!(serde_json::from_str::<HostRegistry>(r#"{"hosts":[]}"#).is_ok());

        // Invalid pair direct address errors must not leak private addresses or secrets.
        let bad_pair_uri = format!("pair://{}?addr=10.99.88.77:badport", "a".repeat(64));
        let parse_err = Endpoint::parse(&bad_pair_uri)
            .expect_err("bad direct addr")
            .to_string();
        assert!(
            !parse_err.contains("10.99.88.77"),
            "leaked addr: {parse_err}"
        );
        assert!(
            !parse_err.contains("badport"),
            "leaked raw val: {parse_err}"
        );

        let bad_pair_json = format!(
            r#"{{"hosts":[{{"label":"p","endpoints":[{{"Pair":{{"endpoint_id":"{}","direct_addrs":["10.99.88.77:secret"]}}}}],"icon":null}}]}}"#,
            "a".repeat(64)
        );
        let de_err = serde_json::from_str::<HostRegistry>(&bad_pair_json)
            .expect_err("bad direct addr json")
            .to_string();
        assert!(!de_err.contains("10.99.88.77"), "leaked addr: {de_err}");
        assert!(!de_err.contains("secret"), "leaked raw val: {de_err}");
    }

    #[test]
    fn peer_origin_preference_key_is_injective_case_preserving_and_privacy_safe()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::HashSet;

        // All variants and tricky names must produce strictly pairwise-distinct keys.
        let mut seen = HashSet::new();
        let local_key = PeerOrigin::Local.preference_key();
        assert_eq!(local_key, "local");
        assert!(is_valid_peer_host_key(&local_key));
        assert!(seen.insert(local_key));
        for raw in [
            "local",
            "LOCAL",
            "Local",
            "registry:local",
            "registry:LOCAL",
            "registry:registry:local",
            "alias:local",
            "adhoc:0123456789abcdef0123456789abcdef",
            "lab",
            "alpha",
            "ALPHA",
        ] {
            let key = HostId::new(raw)?;
            let reg_key = PeerOrigin::Registry { key: key.clone() }.preference_key();
            let alias_key = PeerOrigin::CliAlias { label: key }.preference_key();
            assert!(is_valid_peer_host_key(&reg_key), "invalid key {reg_key:?}");
            assert!(
                is_valid_peer_host_key(&alias_key),
                "invalid key {alias_key:?}"
            );
            assert!(
                seen.insert(reg_key.clone()),
                "collision for registry key {raw:?} -> {reg_key:?}"
            );
            assert!(
                seen.insert(alias_key.clone()),
                "collision for alias key {raw:?} -> {alias_key:?}"
            );
        }
        for (origin, expected) in [
            (
                PeerOrigin::Registry {
                    key: HostId::new("local")?,
                },
                "registry:local",
            ),
            (
                PeerOrigin::Registry {
                    key: HostId::new("LOCAL")?,
                },
                "registry:LOCAL",
            ),
            (
                PeerOrigin::Registry {
                    key: HostId::new("registry:local")?,
                },
                "registry:registry:local",
            ),
            (
                PeerOrigin::Registry {
                    key: HostId::new("lab")?,
                },
                "registry:lab",
            ),
            (
                PeerOrigin::CliAlias {
                    label: HostId::new("lab")?,
                },
                "alias:lab",
            ),
            (
                PeerOrigin::CliAlias {
                    label: HostId::new("registry:local")?,
                },
                "alias:registry:local",
            ),
        ] {
            assert_eq!(origin.preference_key(), expected);
        }
        let ep_a = Endpoint::parse("tcp://10.99.88.77:47621")?;
        let ep_b = Endpoint::parse("tcp://10.99.88.78:47621")?;
        let key_a = PeerOrigin::CliAdHoc {
            endpoints: vec![ep_a],
        }
        .preference_key();
        let key_b = PeerOrigin::CliAdHoc {
            endpoints: vec![ep_b],
        }
        .preference_key();
        assert!(is_valid_peer_host_key(&key_a));
        assert!(seen.insert(key_a));
        assert!(seen.insert(key_b));
        Ok(())
    }

    #[test]
    fn reserved_and_valid_peer_host_keys_follow_namespace_contract() {
        for reserved in [
            "local",
            "LOCAL",
            "registry:local",
            "alias:lab",
            "adhoc:deadbeef",
        ] {
            assert!(is_reserved_preference_key(reserved));
        }
        assert!(!is_reserved_preference_key("lab"));
        for bad in ["lab", "LOCAL", "registry:", "alias: ", "adhoc:not-32-hex"] {
            assert!(!is_valid_peer_host_key(bad));
        }
    }

    #[test]
    fn adhoc_peer_origin_key_uses_sha256_and_leaks_no_endpoint_details()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fmt::Write as _;

        // Verify pure-Rust SHA-256 against the FIPS 180-4 "abc" vector.
        let abc_digest = sha256_bytes(b"abc");
        let mut abc_hex = String::with_capacity(64);
        for b in abc_digest {
            let _ = write!(&mut abc_hex, "{b:02x}");
        }
        assert_eq!(
            abc_hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let origin_a = PeerOrigin::CliAdHoc {
            endpoints: vec![Endpoint::parse("tcp://10.99.88.77:47621")?],
        };
        let origin_b = PeerOrigin::CliAdHoc {
            endpoints: vec![Endpoint::parse("tcp://10.99.88.78:47621")?],
        };
        let key_a = origin_a.preference_key();
        let key_b = origin_b.preference_key();
        assert_ne!(key_a, key_b);
        assert!(key_a.starts_with("adhoc:"));
        assert_eq!(key_a.len(), "adhoc:".len() + 32);
        assert!(is_valid_peer_host_key(&key_a));
        assert!(!key_a.contains("10.99.88.77"));
        assert!(!key_a.contains("47621"));
        Ok(())
    }
}
