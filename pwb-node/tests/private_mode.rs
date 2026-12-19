//! Private mode of the real `pwb-node` binary: what it refuses, that it fails
//! closed, and a gateway plus a content node serving private clients through a
//! loopback SOCKS5 stub.

#[path = "../../pwb-core/tests/support/socks_stub.rs"]
mod socks_stub;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use pwb_core::crypto::Keypair;
use socks_stub::SocksStub;

const WAIT: Duration = Duration::from_secs(60);
/// A name only the stub knows: resolving it locally would fail the test.
const ONION: &str = "gatewaytest.onion";

/// A fresh home directory, removed on drop.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "pwb-private-{name}-{}-{}",
            std::process::id(),
            Keypair::generate().public.to_hex()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `pwb-node` with its own home and none of the caller's settings.
fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pwb-node"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("PWB_") {
            command.env_remove(name);
        }
    }
    command.env("HOME", home).env("USERPROFILE", home);
    command.current_dir(home).stdin(Stdio::null());
    command
}

fn run(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    command(home)
        .args(args)
        .envs(env.iter().copied())
        .output()
        .expect("run pwb-node")
}

fn gateway_spec() -> String {
    format!("{ONION}:7930/{}", Keypair::generate().public.to_hex())
}

fn assert_refused(args: &[&str], env: &[(&str, &str)], message: &str) {
    let home = Home::new("refused");
    let output = run(&home.0, args, env);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{args:?} {env:?} was accepted");
    assert!(stderr.contains(message), "{args:?}: {stderr}");
    assert!(
        !home.0.join(".pwb").exists(),
        "{args:?} created a profile before refusing"
    );
}

#[test]
fn options_that_need_a_direct_path_are_refused() {
    let gateway = gateway_spec();
    let base = ["--private", "--gateway", &gateway];
    let refused: [&[&str]; 21] = [
        &["--connect", "plain://nodes.plain?connect=127.0.0.1:1/00"],
        &["-c", "127.0.0.1:1/00"],
        &["--bootstrap", "127.0.0.1:1/00"],
        &["--join", "https://example.com/join.json"],
        &["--join-required"],
        &["--write-join", "join.json"],
        &["--verify-join", "join.json"],
        &["--stun-server", "127.0.0.1:3478"],
        &["--listen", "0.0.0.0:7921"],
        &["--health-addr", "127.0.0.1:7711"],
        &["--host", "."],
        &["--claim", "a.pwb"],
        &["--blind-claim", "a.pwb"],
        &["--withdraw", "5"],
        &["--demo"],
        &["--private-search", "x"],
        &["--cover-traffic"],
        &["--gateway-listen", "127.0.0.1:0"],
        &["--gateway-max-per-ip", "9"],
        &["--no-such-option"],
        &["plain://nodes.plain?connect=127.0.0.1:1/00"],
    ];
    for extra in refused {
        let args: Vec<&str> = base.iter().chain(extra).copied().collect();
        assert_refused(&args, &[], "is not allowed with --private");
    }
}

#[test]
fn a_half_configured_private_start_never_becomes_a_public_one() {
    let gateway = gateway_spec();
    assert_refused(
        &["--gateway", &gateway],
        &[],
        "only applies together with --private",
    );
    assert_refused(
        &["--proxy", "127.0.0.1:9050"],
        &[],
        "only applies together with --private",
    );
    assert_refused(
        &[],
        &[("PWB_GATEWAY", &gateway)],
        "only applies together with --private",
    );
    assert_refused(&[], &[("PWB_PRIVATE", "yes")], "PWB_PRIVATE must be 1 or 0");
    assert_refused(&["--private"], &[], "needs 1 to 3 different gateways");
    assert_refused(&[], &[("PWB_PRIVATE", "1")], "needs 1 to 3");
    for proxy in ["tor:9050", "8.8.8.8:9050"] {
        assert_refused(
            &["--private", "--gateway", &gateway, "--proxy", proxy],
            &[],
            "invalid proxy",
        );
    }
    assert_refused(
        &["--private", "--gateway", &gateway, "--chat-via", "onion"],
        &[],
        "only --chat-via direct",
    );
}

#[test]
fn gateway_limits_are_validated() {
    assert_refused(&["--gateway-max-per-ip", "5"], &[], "need --gateway-listen");
    assert_refused(
        &["--gateway-listen", "nowhere"],
        &[],
        "requires an <ip:port>",
    );
    assert_refused(
        &[
            "--gateway-listen",
            "127.0.0.1:0",
            "--gateway-max-clients",
            "0",
        ],
        &[],
        "requires a positive number",
    );
}

/// With the proxy down the node must give up with a failure, and the address it
/// was told about must never see a packet. Takes the full connect timeout.
#[test]
fn without_a_gateway_the_node_exits_and_sends_nothing() {
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.set_nonblocking(true).unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    tcp.set_nonblocking(true).unwrap();
    // A port nothing listens on.
    let proxy = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let canary = format!(
        "127.0.0.1:{}/{}",
        tcp.local_addr().unwrap().port(),
        Keypair::generate().public.to_hex()
    );
    let bootstrap = format!(
        "{}/{}",
        udp.local_addr().unwrap(),
        Keypair::generate().public.to_hex()
    );
    let home = Home::new("closed");
    let public = home.0.join("public");
    let output = run(
        &home.0,
        &["--private", "--proxy", &proxy, "--gateway", &canary],
        &[
            ("PWB_BOOTSTRAP", bootstrap.as_str()),
            ("PWB_DATA", public.to_str().unwrap()),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("no gateway answered"), "{stderr}");
    assert!(
        stderr.contains("PWB_BOOTSTRAP is ignored in private mode"),
        "{stderr}"
    );
    assert!(udp.recv(&mut [0u8; 16]).is_err(), "a datagram was sent");
    assert!(tcp.accept().is_err(), "the gateway was dialled directly");
    assert!(!public.exists(), "the public data directory was used");
    assert!(home.0.join(".pwb/private/identity.json").is_file());
}

struct Node {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    seen: Vec<String>,
    _home: Option<Home>,
}

impl Node {
    fn spawn(home: &Path, args: &[String]) -> Self {
        let mut child = command(home)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn pwb-node");
        let (tx, lines) = mpsc::channel();
        let streams: [Box<dyn Read + Send>; 2] = [
            Box::new(child.stdout.take().unwrap()),
            Box::new(child.stderr.take().unwrap()),
        ];
        for stream in streams {
            let tx = tx.clone();
            thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
        }
        Self {
            stdin: child.stdin.take(),
            child,
            lines,
            seen: Vec::new(),
            _home: None,
        }
    }

    /// A public loopback node with a home of its own.
    fn public(name: &str, extra: &[String]) -> Self {
        let home = Home::new(name);
        let mut args: Vec<String> = [
            "--listen",
            "127.0.0.1:0",
            "--no-stun",
            "--no-join",
            "--no-health",
        ]
        .map(String::from)
        .to_vec();
        args.extend_from_slice(extra);
        let mut node = Self::spawn(&home.0, &args);
        node._home = Some(home);
        node
    }

    fn line(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.seen.push(line.clone());
                    if line.contains(needle) {
                        return line;
                    }
                }
                Err(_) => panic!("no '{needle}' in:\n{}", self.seen.join("\n")),
            }
        }
    }

    /// The last word of the first line containing `needle`.
    fn value(&mut self, needle: &str) -> String {
        let line = self.line(needle);
        line.split_whitespace().last().unwrap().to_string()
    }

    fn say(&mut self, text: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{text}").unwrap();
        stdin.flush().unwrap();
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A loopback gateway that `stub` reaches as [`ONION`], with its identity key
/// and UDP address.
fn gateway(stub: &SocksStub, extra: &[String]) -> (Node, String, String) {
    let mut args = [
        "--gateway-listen",
        "127.0.0.1:0",
        "--gateway-max-per-ip",
        "256",
    ]
    .map(String::from)
    .to_vec();
    args.extend_from_slice(extra);
    let mut node = Node::public("gateway", &args);
    let key = node.value("Node Identity Public Key");
    let udp = node.value("Network Listen Address");
    let line = node.line("Serving private clients on");
    let listen: SocketAddr = line
        .split_once(" on ")
        .and_then(|(_, rest)| rest.split_once(';'))
        .map(|(addr, _)| addr.parse().unwrap())
        .unwrap();
    stub.route(ONION, 7930, listen);
    (node, key, udp)
}

/// A gateway and a content node behind a stub that routes [`ONION`] to it.
struct Swarm {
    stub: SocksStub,
    _gateway: Node,
    content: Node,
    /// `ip:port/key` of the gateway's public UDP side.
    bootstrap: String,
    spec: String,
}

impl Swarm {
    async fn start(content_extra: &[String]) -> Self {
        let stub = SocksStub::start().await;
        let (gateway, gateway_key, udp) = gateway(&stub, &[]);

        let bootstrap = format!("{udp}/{gateway_key}");
        let mut extra = vec!["--bootstrap".to_string(), bootstrap.clone()];
        extra.extend_from_slice(content_extra);
        let mut content = Node::public("content", &extra);
        content.line("Joined via 1 bootstrap peer");

        Self {
            stub,
            _gateway: gateway,
            content,
            bootstrap,
            spec: format!("{ONION}:7930/{gateway_key}"),
        }
    }

    fn client_args(&self, extra: &[&str]) -> Vec<String> {
        let proxy = self.stub.addr.to_string();
        ["--private", "--proxy", &proxy, "--gateway", &self.spec]
            .iter()
            .chain(extra)
            .map(|arg| arg.to_string())
            .collect()
    }

    /// Run a one-shot private client to completion.
    fn client(&self, home: &Path, extra: &[&str]) -> String {
        let output = command(home)
            .args(self.client_args(extra))
            .output()
            .expect("run private client");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{extra:?} failed:\n{text}");
        text
    }
}

fn site(home: &Home) -> String {
    let dir = home.0.join("site");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("index.pml"),
        "<plain><head><title>Aviary</title></head>\
         <view><text>zebrafinch zebrafinch song</text></view></plain>",
    )
    .unwrap();
    dir.display().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_client_searches_and_fetches_through_the_gateway() {
    let source = Home::new("site");
    let mut swarm = Swarm::start(&["--host".to_string(), site(&source)]).await;
    swarm.content.line("[Host] Published");
    let home = Home::new("client");

    let status = swarm.client(&home.0, &["--status"]);
    assert!(status.contains("Mode              : private"), "{status}");
    assert!(status.contains("1 of 1 connected"), "{status}");

    let found = swarm.client(&home.0, &["--search", "zebrafinch"]);
    assert!(found.contains("Aviary"), "{found}");
    assert!(found.contains("[Fetch] Received"), "{found}");
    assert!(!found.contains("[Partial]"), "{found}");

    let requests = swarm.stub.requests();
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|r| r.atyp == 3 && r.host == ONION));
    assert!(!home.0.join(".pwb/identity.json").exists());
    assert!(!home.0.join(".pwb/private/data/peers.json").exists());
}

/// The gateway joins after the site was published, so it holds neither the
/// postings nor the bundle and has to look both up for the client.
#[tokio::test(flavor = "multi_thread")]
async fn a_gateway_fetches_what_it_does_not_hold() {
    let source = Home::new("site");
    let mut content = Node::public("content", &["--host".to_string(), site(&source)]);
    let content_key = content.value("Node Identity Public Key");
    let content_udp = content.value("Network Listen Address");
    content.line("Node daemon active");
    let stub = SocksStub::start().await;
    let (_gateway, key, _) = gateway(
        &stub,
        &[
            "--bootstrap".to_string(),
            format!("{content_udp}/{content_key}"),
        ],
    );
    let home = Home::new("client");
    let proxy = stub.addr.to_string();
    let spec = format!("{ONION}:7930/{key}");
    let output = run(
        &home.0,
        &[
            "--private",
            "--proxy",
            &proxy,
            "--gateway",
            &spec,
            "--search",
            "zebrafinch",
        ],
        &[],
    );
    let found = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{found}");
    assert!(found.contains("Aviary"), "{found}");
    assert!(found.contains("[Fetch] Received"), "{found}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_client_chats_in_both_directions() {
    let home = Home::new("client");
    // The content node needs the client's key to answer it.
    let swarm = Swarm::start(&[]).await;
    let status = swarm.client(&home.0, &["--status"]);
    let client_key = status
        .lines()
        .find(|line| line.contains("Node Identity Public Key"))
        .and_then(|line| line.split_whitespace().last())
        .unwrap()
        .to_string();
    let mut peer = Node::public(
        "chat",
        &[
            "--bootstrap".to_string(),
            swarm.bootstrap.clone(),
            "--chat".to_string(),
            client_key,
        ],
    );
    let peer_key = peer.value("Node Identity Public Key");
    peer.line("Node daemon active");

    let mut client = Node::spawn(&home.0, &swarm.client_args(&["--chat", &peer_key]));
    client.line("Node daemon active");
    client.say("hello from hiding");
    peer.line("says: hello from hiding");
    peer.say("hello back");
    client.line("says: hello back");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_client_posts_and_reads_in_a_room() {
    let room = ["--room".to_string(), "aviary".to_string()];
    let mut swarm = Swarm::start(&room).await;
    swarm.content.line("Node daemon active");
    let home = Home::new("client");
    let mut client = Node::spawn(&home.0, &swarm.client_args(&["--room", "aviary"]));
    client.line("Node daemon active");
    // Let the gateway register the client's membership.
    tokio::time::sleep(Duration::from_secs(1)).await;
    client.say("from the private side");
    swarm.content.line("says: from the private side");
    swarm.content.say("from the open side");
    client.line("says: from the open side");
}
