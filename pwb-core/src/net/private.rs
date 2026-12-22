//! Private mode: configuration, command-line rules, profile location and the
//! client side of a gateway connection.
//!
//! A private engine reaches the network only through one to three gateways,
//! each dialled through a SOCKS5 proxy (normally Tor) and pinned by key.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::rngs::OsRng;
use rand::RngCore;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::crypto::{DhKeypair, DhPublicKey, Keypair, PublicKey};
use crate::dht::{Contact, RoutingTable};
use crate::discovery::unix_time;
use crate::telemetry::Metrics;

use super::engine::PeerInfo;
use super::envelope::{self, ReplayGuard};
use super::messages::NetworkMessage;
use super::socks5::{self, proxy_ip_allowed};
use super::stream::{
    read_frame, write_frame, write_loop, StreamFrame, StreamHub, PREAMBLE, QUEUE_PER_CONN,
};

/// Where Tor listens by default.
pub const DEFAULT_PROXY: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9050);
/// Most gateways one private engine uses.
pub const MAX_GATEWAYS: usize = 3;

/// How long the proxy may take to build the tunnel (onion services are slow).
const DIAL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the gateway may then take to answer the first Ping.
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a binary should wait for a first gateway before giving up.
pub const GATEWAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(95);
/// A Ping this often keeps an otherwise quiet connection open.
const KEEPALIVE: Duration = Duration::from_secs(45);
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const FRAME_TIMEOUT: Duration = Duration::from_secs(60);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// Why a private-mode configuration or command line was refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PrivateError {
    #[error("invalid gateway '{0}': expected host:port/<64 hex characters>")]
    BadGateway(String),
    #[error("private mode needs 1 to 3 different gateways (--gateway host:port/<key>)")]
    GatewayCount,
    #[error("invalid proxy '{0}': expected a loopback or private IP address with a port, such as 127.0.0.1:9050")]
    BadProxy(String),
    #[error("{0} requires a value")]
    MissingValue(String),
    #[error("{0} is not allowed with --private")]
    Refused(String),
    #[error("{0} only applies together with --private")]
    NeedsPrivate(String),
    #[error("PWB_PRIVATE must be 1 or 0, not '{0}'")]
    BadSwitch(String),
    #[error("{0} belongs to the public profile; private mode needs its own")]
    PublicPath(String),
    #[error("private mode needs a home directory ($HOME or %USERPROFILE%)")]
    NoHome,
    #[error("invalid private profile path '{0}': network, device and drive-relative paths are not allowed")]
    BadProfilePath(String),
}

/// A gateway to connect to: `host:port/<hex public key>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewaySpec {
    /// A host name (including `.onion`) or IP literal, without brackets.
    pub host: String,
    pub port: u16,
    pub public_key: PublicKey,
}

impl FromStr for GatewaySpec {
    type Err = PrivateError;

    fn from_str(spec: &str) -> Result<Self, PrivateError> {
        let bad = || PrivateError::BadGateway(spec.to_string());
        let (endpoint, key) = spec.trim().rsplit_once('/').ok_or_else(bad)?;
        let (host, port) = endpoint.rsplit_once(':').ok_or_else(bad)?;
        let host = match host.strip_prefix('[') {
            Some(v6) => {
                let v6 = v6.strip_suffix(']').ok_or_else(bad)?;
                v6.parse::<Ipv6Addr>().map_err(|_| bad())?;
                v6
            }
            None => {
                let ok = |c: char| c.is_ascii_alphanumeric() || "-._".contains(c);
                if host.is_empty() || host.len() > 255 || !host.chars().all(ok) {
                    return Err(bad());
                }
                host
            }
        };
        let port: u16 = port.parse().map_err(|_| bad())?;
        let bytes: [u8; 32] = hex::decode(key)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(bad)?;
        let public_key = PublicKey(bytes);
        if port == 0 || DhPublicKey::from_ed25519(&public_key).is_none() {
            return Err(bad());
        }
        Ok(Self {
            host: host.to_string(),
            port,
            public_key,
        })
    }
}

impl std::fmt::Display for GatewaySpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let key = self.public_key.to_hex();
        if self.host.contains(':') {
            write!(f, "[{}]:{}/{key}", self.host, self.port)
        } else {
            write!(f, "{}:{}/{key}", self.host, self.port)
        }
    }
}

/// Everything a private engine needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateConfig {
    /// SOCKS5 proxy; a loopback or private-range address.
    pub proxy: SocketAddr,
    /// One to [`MAX_GATEWAYS`] gateways, the first preferred.
    pub gateways: Vec<GatewaySpec>,
}

impl PrivateConfig {
    /// Check the proxy address and the gateway list.
    pub fn validate(&self) -> Result<(), PrivateError> {
        if !proxy_ip_allowed(self.proxy.ip()) || self.proxy.port() == 0 {
            return Err(PrivateError::BadProxy(self.proxy.to_string()));
        }
        let distinct = self.gateways.iter().enumerate().all(|(i, gateway)| {
            !self.gateways[..i]
                .iter()
                .any(|other| other.public_key == gateway.public_key)
        });
        if self.gateways.is_empty() || self.gateways.len() > MAX_GATEWAYS || !distinct {
            return Err(PrivateError::GatewayCount);
        }
        Ok(())
    }
}

/// Parse `--proxy`: an IP literal with a port, loopback or private range.
pub fn parse_proxy(value: &str) -> Result<SocketAddr, PrivateError> {
    value
        .parse::<SocketAddr>()
        .ok()
        .filter(|addr| proxy_ip_allowed(addr.ip()) && addr.port() != 0)
        .ok_or_else(|| PrivateError::BadProxy(value.to_string()))
}

/// One command-line option a binary still accepts in private mode.
#[derive(Debug, Clone, Copy)]
pub struct Flag {
    pub name: &'static str,
    pub takes_value: bool,
}

const fn flag(name: &'static str) -> Flag {
    Flag {
        name,
        takes_value: false,
    }
}

const fn value(name: &'static str) -> Flag {
    Flag {
        name,
        takes_value: true,
    }
}

/// What a binary allows next to `--private`, `--gateway` and `--proxy`.
/// Everything else is refused, so a new option is off until it is listed.
#[derive(Debug, Clone, Copy)]
pub struct CliPolicy {
    pub allowed: &'static [Flag],
    /// Whether a bare argument (the browser's target) is accepted.
    pub positional: bool,
}

/// `pwb-node` in private mode.
pub const NODE_CLI: CliPolicy = CliPolicy {
    allowed: &[
        value("--search"),
        value("--chat"),
        value("--chat-via"),
        value("--room"),
        value("--identity"),
        value("--data"),
        flag("--status"),
        flag("--no-stun"),
        flag("--no-join"),
        flag("--no-health"),
    ],
    positional: false,
};

/// `pwb-browser` in private mode.
pub const BROWSER_CLI: CliPolicy = CliPolicy {
    allowed: &[
        value("-f"),
        value("--file"),
        value("--identity"),
        flag("--debug"),
        flag("--no-stun"),
        flag("--no-join"),
    ],
    positional: true,
};

/// A validated private-mode start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateStartup {
    pub config: PrivateConfig,
    /// Lines to show the user, about settings that were ignored.
    pub notices: Vec<String>,
}

/// Decide from the arguments (without the program name) and environment
/// whether to run privately. `Ok(None)` means a public start; an error means
/// the binary must exit rather than fall back to one.
pub fn parse_private_cli(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    policy: &CliPolicy,
) -> Result<Option<PrivateStartup>, PrivateError> {
    let set = |name: &str| env(name).filter(|value| !value.trim().is_empty());
    let mut private = match set("PWB_PRIVATE").as_deref().map(str::trim) {
        None | Some("0") | Some("false") => false,
        Some("1") | Some("true") => true,
        Some(other) => return Err(PrivateError::BadSwitch(other.to_string())),
    };
    let mut gateways = Vec::new();
    let mut proxy = None;
    let mut refused: Option<String> = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut take = || {
            rest.next()
                .cloned()
                .ok_or_else(|| PrivateError::MissingValue(arg.clone()))
        };
        match arg.as_str() {
            "--private" => private = true,
            "--gateway" => gateways.push(take()?),
            "--proxy" => proxy = Some(take()?),
            other => {
                let connects = other.contains("connect=");
                let shown = if connects { "a connect= link" } else { other };
                match policy.allowed.iter().find(|flag| flag.name == other) {
                    Some(flag) if flag.takes_value => {
                        if take()?.contains("connect=") {
                            refused.get_or_insert_with(|| "a connect= link".to_string());
                        }
                    }
                    Some(_) => {}
                    None if policy.positional && !other.starts_with('-') && !connects => {}
                    None => {
                        refused.get_or_insert_with(|| shown.to_string());
                    }
                }
            }
        }
    }
    let from_env = set("PWB_GATEWAY");
    if !private {
        let stray = if !gateways.is_empty() {
            Some("--gateway")
        } else if proxy.is_some() {
            Some("--proxy")
        } else {
            from_env.map(|_| "PWB_GATEWAY")
        };
        return match stray {
            Some(name) => Err(PrivateError::NeedsPrivate(name.to_string())),
            None => Ok(None),
        };
    }
    if let Some(refused) = refused {
        return Err(PrivateError::Refused(refused));
    }
    if gateways.is_empty() {
        gateways = from_env
            .iter()
            .flat_map(|list| list.split([',', ' ']))
            .filter(|spec| !spec.trim().is_empty())
            .map(str::to_string)
            .collect();
    }
    let config = PrivateConfig {
        proxy: proxy.as_deref().map_or(Ok(DEFAULT_PROXY), parse_proxy)?,
        gateways: gateways
            .iter()
            .map(|spec| spec.parse())
            .collect::<Result<_, _>>()?,
    };
    config.validate()?;
    let notices = [
        "PWB_BOOTSTRAP",
        "PWB_JOIN",
        "PWB_IDENTITY",
        "PWB_DATA",
        "PWB_DOMAIN_FILE",
    ]
    .iter()
    .filter(|name| set(name).is_some())
    .map(|name| format!("{name} is ignored in private mode"))
    .collect();
    Ok(Some(PrivateStartup { config, notices }))
}

/// Where a private node keeps its identity and data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateProfile {
    /// `~/.pwb/private`; everything private belongs under it.
    pub root: PathBuf,
    pub identity: PathBuf,
    pub data: PathBuf,
}

/// Whether a path chosen for the private profile stays on an ordinary local
/// drive. UNC, device and verbatim paths and drive-relative paths (`C:x`) are
/// refused: on Windows the OS would contact a network host or device before
/// the proxy is up.
fn is_safe_profile_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    if text.is_empty() || text.contains('\0') {
        return false;
    }
    let is_separator = |c: char| c == '/' || c == '\\';
    let mut chars = text.chars();
    let (first, second) = (chars.next(), chars.next());
    if first.is_some_and(is_separator) && second.is_some_and(is_separator) {
        return false;
    }
    if text.split(is_separator).any(|part| part == "??") {
        return false;
    }
    let bytes = text.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let rest = if has_drive {
        if !text[2..].starts_with(is_separator) {
            return false;
        }
        &text[2..]
    } else {
        text.as_ref()
    };
    !(cfg!(windows) && rest.contains(':'))
}

/// Absolute form of `path` with `.` and `..` folded, without touching disk.
fn normalise(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    // Windows file names are case-insensitive.
    if cfg!(windows) {
        out = PathBuf::from(out.to_string_lossy().to_lowercase());
    }
    out
}

impl PrivateProfile {
    /// The profile under `home`, with optional explicit paths. An explicit
    /// path may not be one the public profile uses: inside `~/.pwb` or
    /// `PWB_DATA` (other than under the private root), or `PWB_IDENTITY`.
    pub fn resolve(
        home: Option<&Path>,
        identity: Option<PathBuf>,
        data: Option<PathBuf>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, PrivateError> {
        let home = home.ok_or(PrivateError::NoHome)?;
        let root = home.join(".pwb").join("private");
        if !is_safe_profile_path(&root) {
            return Err(PrivateError::BadProfilePath(root.display().to_string()));
        }
        let private = normalise(&root);
        let mut public_dirs = vec![normalise(&home.join(".pwb"))];
        public_dirs.extend(env("PWB_DATA").map(|dir| normalise(Path::new(&dir))));
        let public_identity = env("PWB_IDENTITY").map(|file| normalise(Path::new(&file)));
        for path in identity.iter().chain(data.iter()) {
            if !is_safe_profile_path(path) {
                return Err(PrivateError::BadProfilePath(path.display().to_string()));
            }
            let seen = normalise(path);
            if !seen.starts_with(&private)
                && (public_identity.as_ref() == Some(&seen)
                    || public_dirs.iter().any(|dir| seen.starts_with(dir)))
            {
                return Err(PrivateError::PublicPath(path.display().to_string()));
            }
        }
        Ok(Self {
            identity: identity.unwrap_or_else(|| root.join("identity.json")),
            data: data.unwrap_or_else(|| root.join("data")),
            root,
        })
    }
}

/// One configured gateway.
pub(super) struct Link {
    pub(super) spec: GatewaySpec,
    /// The synthetic address the engine knows this gateway by, stable across
    /// reconnects.
    pub(super) addr: SocketAddr,
    /// SOCKS user name, different per gateway for stream isolation.
    pub(super) user: String,
}

/// What a gateway connection shares with the engine.
pub(super) struct LinkContext {
    pub(super) proxy: SocketAddr,
    pub(super) keypair: Keypair,
    pub(super) dh: DhKeypair,
    pub(super) peer_table: Arc<Mutex<HashMap<PublicKey, PeerInfo>>>,
    pub(super) routing: Arc<Mutex<RoutingTable>>,
    pub(super) replay: Arc<Mutex<ReplayGuard>>,
    pub(super) seq: Arc<AtomicU64>,
    pub(super) hub: Arc<StreamHub>,
    pub(super) inbound: mpsc::Sender<StreamFrame>,
    pub(super) metrics: Arc<Metrics>,
}

impl LinkContext {
    fn ping(&self, key: &PublicKey, nonce: u64) -> io::Result<Vec<u8>> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        let recipient = DhPublicKey::from_ed25519(key).ok_or_else(invalid)?;
        let bytes = serde_json::to_vec(&NetworkMessage::Ping { nonce })?;
        envelope::encode_for(
            &self.keypair,
            &recipient,
            self.seq.fetch_add(1, Ordering::Relaxed),
            unix_time(),
            &bytes,
        )
        .ok()
        .and_then(|datagrams| datagrams.into_iter().next())
        .ok_or_else(invalid)
    }
}

/// Keep one gateway connected for as long as the task lives.
pub(super) async fn link_loop(context: Arc<LinkContext>, link: Arc<Link>) {
    let mut pause = RETRY_MIN;
    loop {
        let started = Instant::now();
        if let Err(error) = run_link(&context, &link).await {
            crate::telemetry::log_event(
                "warn",
                "gateway_link",
                serde_json::json!({
                    "gateway": link.spec.to_string(),
                    "error": error.to_string(),
                }),
            );
        }
        if started.elapsed() > RETRY_MAX {
            pause = RETRY_MIN;
        }
        let jitter = Duration::from_millis(OsRng.next_u64() % 500);
        tokio::time::sleep(pause + jitter).await;
        pause = (pause * 2).min(RETRY_MAX);
    }
}

fn wrong(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, what.to_string())
}

/// Connect, prove the gateway holds the pinned key, then pump frames.
async fn run_link(context: &LinkContext, link: &Link) -> io::Result<()> {
    let key = link.spec.public_key;
    let mut stream = socks5::connect(
        context.proxy,
        &link.spec.host,
        link.spec.port,
        &link.user,
        DIAL_TIMEOUT,
    )
    .await?;
    let _ = stream.set_nodelay(true);

    tokio::time::timeout(HELLO_TIMEOUT, async {
        stream.write_all(&PREAMBLE).await?;
        let mut preamble = [0u8; PREAMBLE.len()];
        stream.read_exact(&mut preamble).await?;
        if preamble != PREAMBLE {
            return Err(wrong("not a gateway"));
        }
        let nonce = OsRng.next_u64();
        write_frame(&mut stream, &context.ping(&key, nonce)?, HELLO_TIMEOUT).await?;
        let frame = read_frame(&mut stream, HELLO_TIMEOUT, HELLO_TIMEOUT).await?;
        let answer = envelope::decode_for(&frame, &context.dh, unix_time())
            .map_err(|_| wrong("invalid answer"))?;
        let pong = serde_json::from_slice::<NetworkMessage>(&answer.payload).ok();
        if answer.sender != key
            || answer.fragment.is_some()
            || !matches!(pong, Some(NetworkMessage::Pong { nonce: echoed }) if echoed == nonce)
            || !context
                .replay
                .lock()
                .unwrap()
                .accept(&key, answer.seq, Instant::now())
        {
            return Err(wrong("the gateway did not prove its key"));
        }
        Ok(())
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;

    // Only now does the engine learn of the gateway.
    let now = Instant::now();
    context.peer_table.lock().unwrap().insert(
        key,
        PeerInfo {
            public_key: key,
            last_seen: now,
            address: link.addr,
            reputation: 0,
        },
    );
    context
        .routing
        .lock()
        .unwrap()
        .update(Contact::new(key, link.addr), now);
    let queue = context.hub.open(link.addr, key, QUEUE_PER_CONN);
    let id = queue.id;
    context.metrics.record_gateway_link();

    let (mut reader, mut writer) = stream.split();
    let read = async {
        loop {
            let datagram = read_frame(&mut reader, IDLE_TIMEOUT, FRAME_TIMEOUT).await?;
            if envelope::peek(&datagram).map(|(sender, _)| sender) != Some(key) {
                return Err::<(), _>(wrong("a frame not signed by the gateway"));
            }
            let frame = StreamFrame {
                from: link.addr,
                key,
                datagram,
            };
            if context.inbound.send(frame).await.is_err() {
                return Ok(());
            }
        }
    };
    let keepalive = async {
        loop {
            tokio::time::sleep(KEEPALIVE).await;
            match context.ping(&key, OsRng.next_u64()) {
                Ok(ping) => context.hub.send(&link.addr, ping),
                Err(error) => break Err::<(), _>(error),
            };
        }
    };
    let outcome = tokio::select! {
        outcome = read => outcome,
        outcome = write_loop(&mut writer, &context.hub, queue, FRAME_TIMEOUT) => outcome,
        outcome = keepalive => outcome,
    };
    context.hub.close(&link.addr, id);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(host: &str) -> String {
        format!("{host}:7930/{}", Keypair::generate().public.to_hex())
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn gateway_specs_parse_and_print() {
        for host in ["example.onion", "127.0.0.1", "[::1]", "seed.example.com"] {
            let text = spec(host);
            let parsed: GatewaySpec = text.parse().unwrap();
            assert_eq!(parsed.to_string(), text);
            assert!(!parsed.host.contains('['));
        }
        let key = Keypair::generate().public.to_hex();
        for bad in [
            "host:1".to_string(),
            format!("host/{key}"),
            format!("host:0/{key}"),
            format!(":1/{key}"),
            format!("::1:1/{key}"),
            format!("a b:1/{key}"),
            format!("host:1/{}", &key[2..]),
        ] {
            assert!(bad.parse::<GatewaySpec>().is_err(), "{bad}");
        }
    }

    #[test]
    fn the_proxy_must_be_a_local_literal() {
        assert!(parse_proxy("127.0.0.1:9150").is_ok());
        assert!(parse_proxy("172.28.0.10:9050").is_ok());
        for bad in ["localhost:9050", "tor:9050", "8.8.8.8:9050", "127.0.0.1"] {
            assert!(parse_proxy(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_private_start_is_parsed_with_defaults_and_notices() {
        let gateway = spec("a.onion");
        let env = |name: &str| (name == "PWB_DATA").then(|| "/x".to_string());
        let started = parse_private_cli(
            &args(&["--private", "--gateway", &gateway, "--room", "lobby"]),
            &env,
            &NODE_CLI,
        )
        .unwrap()
        .unwrap();
        assert_eq!(started.config.proxy, DEFAULT_PROXY);
        assert_eq!(started.config.gateways.len(), 1);
        assert_eq!(started.notices, ["PWB_DATA is ignored in private mode"]);

        let two = format!("{gateway},{}", spec("b.onion"));
        let env = |name: &str| match name {
            "PWB_PRIVATE" => Some("1".to_string()),
            "PWB_GATEWAY" => Some(two.clone()),
            _ => None,
        };
        let started = parse_private_cli(&[], &env, &NODE_CLI).unwrap().unwrap();
        assert_eq!(started.config.gateways.len(), 2);
        assert_eq!(parse_private_cli(&[], &no_env, &NODE_CLI), Ok(None));
    }

    #[test]
    fn conflicting_options_are_refused_never_ignored() {
        let gateway = spec("a.onion");
        let base = ["--private", "--gateway", gateway.as_str()];
        for extra in [
            &["--connect", "x"][..],
            &["--bootstrap", "x"],
            &["--join", "x"],
            &["--join-required"],
            &["--write-join", "x"],
            &["--stun-server", "x"],
            &["--listen", "0.0.0.0:1"],
            &["--direct"],
            &["--cover-traffic"],
            &["--host", "x"],
            &["--claim", "x"],
            &["--blind-claim", "x"],
            &["--withdraw", "1"],
            &["--demo"],
            &["--private-search", "x"],
            &["--health-addr", "x"],
            &["--gateway-listen", "x"],
            &["--no-such-option"],
            &["plain://nodes.plain?connect=1.2.3.4:1/ab"],
            &["stray"],
        ] {
            let mut all = args(&base);
            all.extend(args(extra));
            assert!(
                matches!(
                    parse_private_cli(&all, &no_env, &NODE_CLI),
                    Err(PrivateError::Refused(_))
                ),
                "{extra:?}"
            );
        }
        let mut link = args(&base);
        link.push("plain://nodes.plain?connect=1.2.3.4:1/ab".to_string());
        assert!(parse_private_cli(&link, &no_env, &BROWSER_CLI).is_err());
        let mut page = args(&base);
        page.push("plain://search.plain".to_string());
        assert!(parse_private_cli(&page, &no_env, &BROWSER_CLI).is_ok());
    }

    #[test]
    fn private_options_without_private_mode_are_errors() {
        let gateway = spec("a.onion");
        for list in [
            args(&["--gateway", &gateway]),
            args(&["--proxy", "127.0.0.1:9050"]),
        ] {
            assert!(matches!(
                parse_private_cli(&list, &no_env, &NODE_CLI),
                Err(PrivateError::NeedsPrivate(_))
            ));
        }
        let env = |name: &str| (name == "PWB_GATEWAY").then(|| gateway.clone());
        assert!(parse_private_cli(&[], &env, &NODE_CLI).is_err());
        let env = |name: &str| (name == "PWB_PRIVATE").then(|| "yes".to_string());
        assert!(parse_private_cli(&[], &env, &NODE_CLI).is_err());
        assert_eq!(
            parse_private_cli(&args(&["--private"]), &no_env, &NODE_CLI),
            Err(PrivateError::GatewayCount)
        );
        assert!(matches!(
            parse_private_cli(&args(&["--private", "--gateway"]), &no_env, &NODE_CLI),
            Err(PrivateError::MissingValue(_))
        ));
        let same = args(&["--private", "--gateway", &gateway, "--gateway", &gateway]);
        assert_eq!(
            parse_private_cli(&same, &no_env, &NODE_CLI),
            Err(PrivateError::GatewayCount)
        );
    }

    #[test]
    fn the_private_profile_refuses_public_paths() {
        let home = std::env::temp_dir().join("pwb-home");
        let env = |name: &str| match name {
            "PWB_DATA" => Some(home.join("vol").display().to_string()),
            "PWB_IDENTITY" => Some(home.join("id.json").display().to_string()),
            _ => None,
        };
        let resolve = |identity: Option<PathBuf>, data: Option<PathBuf>| {
            PrivateProfile::resolve(Some(&home), identity, data, &env)
        };
        let profile = resolve(None, None).unwrap();
        assert_eq!(profile.root, home.join(".pwb").join("private"));
        assert_eq!(profile.identity, profile.root.join("identity.json"));
        assert_eq!(profile.data, profile.root.join("data"));
        assert!(resolve(Some(profile.root.join("other.json")), None).is_ok());
        assert!(resolve(Some(home.join("elsewhere.json")), None).is_ok());
        for public in [
            home.join(".pwb").join("identity.json"),
            home.join(".pwb").join("private").join("..").join("data"),
            home.join("vol").join("x"),
            home.join("id.json"),
        ] {
            assert!(resolve(Some(public.clone()), None).is_err(), "{public:?}");
            assert!(resolve(None, Some(public)).is_err());
        }
        assert_eq!(
            PrivateProfile::resolve(None, None, None, &env),
            Err(PrivateError::NoHome)
        );
    }

    #[test]
    fn the_private_profile_refuses_network_and_device_paths() {
        let home = std::env::temp_dir().join("pwb-home-safe");
        let env = |_: &str| None;
        for bad in [
            r"\\host\share\id.json",
            "//host/share/id.json",
            r"\\?\C:\id.json",
            r"\\.\pipe\pwb",
            r"\??\UNC\host\share",
            "C:id.json",
        ] {
            let path = PathBuf::from(bad);
            assert!(
                matches!(
                    PrivateProfile::resolve(Some(&home), Some(path.clone()), None, &env),
                    Err(PrivateError::BadProfilePath(_))
                ),
                "{bad}"
            );
            assert!(
                matches!(
                    PrivateProfile::resolve(Some(&home), None, Some(path), &env),
                    Err(PrivateError::BadProfilePath(_))
                ),
                "{bad}"
            );
        }
        for good in [r"C:\dir\id.json", "/tmp/pwb/id.json", "relative/id.json"] {
            let path = PathBuf::from(good);
            assert!(
                PrivateProfile::resolve(Some(&home), Some(path), None, &env).is_ok(),
                "{good}"
            );
        }
        assert!(
            PrivateProfile::resolve(Some(Path::new(r"\\host\share")), None, None, &env).is_err()
        );
    }
}
