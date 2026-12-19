//! The only way page code reaches the network: which addresses a page may
//! connect to, and how `fetch` and `WebSocket` open their connections.
//!
//! [`NetPolicy::agent`] (HTTP) and [`NetPolicy::dial`] (WebSocket) are the two
//! places a connection is made, so a proxy belongs there. Note that a proxy
//! which resolves names remotely bypasses [`NetPolicy::resolve`]; the address
//! rules then have to be applied to IP-literal targets here and to names by
//! the proxy side.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Address rules for one page session. The default allows public addresses
/// that are not this machine's own. It is set from Rust alone: nothing exposed to page scripts can read
/// or change it, and release builds have no way to widen it.
#[derive(Clone, Default)]
pub(crate) struct NetPolicy {
    /// Loopback fixture sockets that tests may reach.
    #[cfg(test)]
    exempt: Vec<SocketAddr>,
}

impl NetPolicy {
    /// The default policy, plus these exact sockets.
    #[cfg(test)]
    pub(crate) fn exempting(sockets: &[SocketAddr]) -> Self {
        Self {
            exempt: sockets.to_vec(),
        }
    }

    fn permits(&self, addr: &SocketAddr) -> bool {
        #[cfg(test)]
        if self.exempt.contains(addr) {
            return true;
        }
        is_public(addr.ip()) && !is_this_machine(addr.ip())
    }

    /// Resolve `host:port` and keep only the permitted addresses. Callers
    /// must connect to exactly these and never resolve the name again, so a
    /// second DNS answer cannot swap in another target.
    fn resolve(&self, netloc: &str) -> io::Result<Vec<SocketAddr>> {
        pwb_core::net::egress::ensure_direct("page networking")?;
        let mut addrs: Vec<SocketAddr> = netloc.to_socket_addrs()?.collect();
        let resolved = addrs.clone();
        addrs.retain(|addr| self.permits(addr));
        if addrs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("pages may not connect to {netloc} ({resolved:?})"),
            ));
        }
        Ok(addrs)
    }

    /// HTTP client for `fetch`. ureq resolves through the policy for the
    /// first request and for every redirect hop.
    pub(crate) fn agent(&self) -> ureq::Agent {
        let policy = self.clone();
        ureq::AgentBuilder::new()
            // A proxy would resolve names itself and skip the check.
            .try_proxy_from_env(false)
            // `fetch` follows redirects itself, to preflight each target.
            .redirects(0)
            .resolver(move |netloc: &str| policy.resolve(netloc))
            .build()
    }

    /// TCP connection for `WebSocket`, to a permitted address only.
    pub(crate) fn dial(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        // `Url::host_str` keeps the brackets around IPv6 literals.
        let netloc = format!("{host}:{port}");
        let mut last = None;
        for addr in self.resolve(&netloc)? {
            match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                Ok(stream) => return Ok(stream),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| io::ErrorKind::AddrNotAvailable.into()))
    }
}

/// Whether a public-looking address is this machine's own, or for IPv6 in the
/// same /64 as the address this machine would reach it from (its own network).
/// Sends no packets. Other on-link prefixes are not detected: telling them
/// apart needs the interface netmasks, which the standard library lacks.
fn is_this_machine(ip: IpAddr) -> bool {
    // Only an assigned address can be bound, unless the system allows
    // non-local binds, which the documentation address reveals.
    let binds = |ip: IpAddr| UdpSocket::bind((ip, 0)).is_ok();
    let unassigned: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::new(192, 0, 2, 1).into(),
        IpAddr::V6(_) => Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).into(),
    };
    if binds(ip) && !binds(unassigned) {
        return true;
    }
    // Connecting a UDP socket only chooses the route and source address.
    let any: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let source = UdpSocket::bind((any, 0))
        .and_then(|socket| {
            socket.connect((ip, 9))?;
            socket.local_addr()
        })
        .map(|addr| addr.ip());
    match (source, ip) {
        (Ok(IpAddr::V6(source)), IpAddr::V6(ip)) => source.segments()[..4] == ip.segments()[..4],
        (Ok(source), ip) => source == ip,
        (Err(_), _) => false,
    }
}

/// Whether `ip` is an ordinary public unicast address.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0 // unspecified / "this network"
        || a == 10
        || a == 127
        || a >= 224 // multicast, reserved, broadcast
        || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
        || (a == 169 && b == 254) // link-local
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && (c == 0 || c == 2)) // protocol, documentation
        || (a == 192 && b == 88 && c == 99) // 6to4 relay
        || (a == 198 && (b == 18 || b == 19)) // benchmarking
        || (a == 198 && b == 51 && c == 100) // documentation
        || (a == 203 && b == 0 && c == 113)) // documentation
}

/// Only global unicast (`2000::/3`) is public. That already excludes
/// unspecified, loopback, IPv4-mapped/compatible, NAT64 (`64:ff9b::/16`),
/// unique-local, link-local, site-local and multicast. The blocks carved out
/// of it embed IPv4 addresses or are not routed.
fn is_public_v6(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    (a & 0xe000) == 0x2000
        && !(a == 0x2001 && b < 0x0200) // IETF protocols, including Teredo
        && !(a == 0x2001 && b == 0x0db8) // documentation
        && a != 0x2002 // 6to4
        && !(a == 0x3fff && b < 0x1000) // documentation
}

#[cfg(test)]
mod tests {
    use super::{is_public, NetPolicy};

    #[test]
    fn only_public_unicast_addresses_are_allowed() {
        for blocked in [
            "0.0.0.0",
            "0.1.2.3",
            "10.1.2.3",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.251",
            "239.255.255.250",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:8.8.8.8",
            "64:ff9b::7f00:1",
            "64:ff9b::808:808",
            "64:ff9b:1::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::fb",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::",
        ] {
            assert!(!is_public(blocked.parse().unwrap()), "{blocked}");
        }
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.215.14",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "192.169.0.1",
            "223.255.255.254",
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
            "2a00:1450:4001::200e",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn exemptions_are_exact_sockets() {
        let policy = NetPolicy::exempting(&["127.0.0.1:8000".parse().unwrap()]);
        assert!(policy.resolve("127.0.0.1:8000").is_ok());
        assert!(policy.resolve("127.0.0.1:8001").is_err());
        assert!(NetPolicy::default().resolve("127.0.0.1:8000").is_err());
        // IP literals need no DNS; bracketed IPv6 is accepted.
        let public = NetPolicy::default();
        assert!(public.resolve("1.1.1.1:443").is_ok());
        assert!(public.resolve("[2606:4700:4700::1111]:443").is_ok());
    }

    #[test]
    fn this_machines_own_addresses_are_refused() {
        // Connecting a UDP socket sends nothing; it only picks the source.
        for (bind, peer) in [
            ("0.0.0.0:0", "8.8.8.8:53"),
            ("[::]:0", "[2001:4860:4860::8888]:53"),
        ] {
            let Ok(socket) = std::net::UdpSocket::bind(bind) else {
                continue;
            };
            if socket.connect(peer).is_err() {
                continue;
            }
            let own = socket.local_addr().unwrap().ip();
            assert!(super::is_this_machine(own), "{own}");
            assert!(!NetPolicy::default().permits(&(own, 80).into()), "{own}");
        }
        assert!(!super::is_this_machine("8.8.8.8".parse().unwrap()));
        assert!(!super::is_this_machine(
            "2001:4860:4860::8888".parse().unwrap()
        ));
    }
}
