//! Minimal SOCKS5 CONNECT client (RFC 1928, RFC 1929) for private mode.
//!
//! Three properties matter more than features:
//!
//! * the only socket ever opened goes to the proxy, which must be a loopback
//!   or private-range IP literal ([`proxy_ip_allowed`]);
//! * a host name is handed to the proxy unresolved (address type `0x03`), so
//!   nothing about the destination reaches the local DNS resolver;
//! * there is no fallback: any failure is an error.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use rand::rngs::OsRng;
use rand::RngCore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const VERSION: u8 = 5;
const NO_AUTH: u8 = 0;
const USER_PASS: u8 = 2;
const CONNECT: u8 = 1;
const ATYP_V4: u8 = 1;
const ATYP_DOMAIN: u8 = 3;
const ATYP_V6: u8 = 4;

/// Whether a SOCKS5 proxy may live at `ip`: loopback or private range (IPv4
/// RFC 1918, IPv6 unique local), so a Tor container next to the node works.
pub fn proxy_ip_allowed(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        IpAddr::V6(ip) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// A fresh random token, used as a SOCKS user name so that Tor puts each
/// gateway on its own circuit (`IsolateSOCKSAuth`).
pub(crate) fn isolation_token() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn refused(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

/// The CONNECT request for `host:port`. An IP literal is sent as an address,
/// anything else as a domain name for the proxy to resolve.
fn connect_request(host: &str, port: u16) -> io::Result<Vec<u8>> {
    let mut request = vec![VERSION, CONNECT, 0];
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            request.push(ATYP_V4);
            request.extend_from_slice(&ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            request.push(ATYP_V6);
            request.extend_from_slice(&ip.octets());
        }
        Err(_) => {
            let len = u8::try_from(host.len()).map_err(|_| refused("host name too long"))?;
            if len == 0 {
                return Err(refused("empty host name"));
            }
            request.push(ATYP_DOMAIN);
            request.push(len);
            request.extend_from_slice(host.as_bytes());
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    Ok(request)
}

/// Open a tunnel to `host:port` through the SOCKS5 proxy at `proxy`.
pub async fn connect(
    proxy: SocketAddr,
    host: &str,
    port: u16,
    user: &str,
    timeout: Duration,
) -> io::Result<TcpStream> {
    if !proxy_ip_allowed(proxy.ip()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the SOCKS5 proxy must be a loopback or private address",
        ));
    }
    let request = connect_request(host, port)?;
    if user.is_empty() || user.len() > 255 {
        return Err(refused("SOCKS user name must be 1 to 255 bytes"));
    }
    tokio::time::timeout(timeout, handshake(proxy, &request, user))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "SOCKS5 connect timed out"))?
}

async fn handshake(proxy: SocketAddr, request: &[u8], user: &str) -> io::Result<TcpStream> {
    let mut stream = TcpStream::connect(proxy).await?;
    stream.write_all(&[VERSION, 2, NO_AUTH, USER_PASS]).await?;
    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice).await?;
    match choice {
        [VERSION, NO_AUTH] => {}
        [VERSION, USER_PASS] => {
            // RFC 1929: version 1, user, password. Tor reads both only as an
            // isolation label, so the password repeats the user name.
            let mut auth = vec![1, user.len() as u8];
            auth.extend_from_slice(user.as_bytes());
            auth.push(user.len() as u8);
            auth.extend_from_slice(user.as_bytes());
            stream.write_all(&auth).await?;
            let mut status = [0u8; 2];
            stream.read_exact(&mut status).await?;
            if status[1] != 0 {
                return Err(refused("SOCKS5 proxy rejected the authentication"));
            }
        }
        _ => return Err(refused("SOCKS5 proxy offered no usable method")),
    }
    stream.write_all(request).await?;
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[0] != VERSION {
        return Err(refused("not a SOCKS5 reply"));
    }
    if head[1] != 0 {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("SOCKS5 proxy could not connect (code {})", head[1]),
        ));
    }
    // Consume the bound address so the tunnel starts at the first payload byte.
    let bound = match head[3] {
        ATYP_V4 => 4,
        ATYP_V6 => 16,
        ATYP_DOMAIN => usize::from(stream.read_u8().await?),
        other => return Err(refused(format!("unknown SOCKS5 address type {other}"))),
    };
    let mut rest = vec![0u8; bound + 2];
    stream.read_exact(&mut rest).await?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn only_loopback_and_private_literals_may_be_proxies() {
        for ok in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.2",
            "172.31.255.1",
            "192.168.1.4",
            "::1",
            "fd00::5",
            "::ffff:127.0.0.1",
        ] {
            assert!(proxy_ip_allowed(ok.parse().unwrap()), "{ok}");
        }
        for bad in [
            "8.8.8.8",
            "172.32.0.1",
            "100.64.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "::",
            "2001:db8::1",
            "fe80::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!proxy_ip_allowed(bad.parse().unwrap()), "{bad}");
        }
    }

    #[test]
    fn names_are_sent_unresolved_and_literals_as_addresses() {
        assert_eq!(
            connect_request("ab.onion", 80).unwrap(),
            [&[5, 1, 0, 3, 8][..], b"ab.onion", &[0, 80]].concat()
        );
        assert_eq!(connect_request("localhost", 1).unwrap()[3], ATYP_DOMAIN);
        assert_eq!(
            connect_request("127.0.0.1", 0x1234).unwrap(),
            [5, 1, 0, 1, 127, 0, 0, 1, 0x12, 0x34]
        );
        assert_eq!(connect_request("::1", 1).unwrap()[3], ATYP_V6);
        assert!(connect_request("", 1).is_err());
        assert!(connect_request(&"a".repeat(256), 1).is_err());
    }

    /// A proxy that answers the greeting with `choice` and the request with
    /// `reply`.
    async fn fake_proxy(choice: [u8; 2], reply: &'static [u8]) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut greeting = [0u8; 4];
            stream.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 2, 0, 2]);
            stream.write_all(&choice).await.unwrap();
            if choice[1] == 0xff {
                return;
            }
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            let _ = stream.write_all(reply).await;
            let _ = stream.read(&mut buf).await;
        });
        addr
    }

    async fn try_connect(proxy: SocketAddr) -> io::Result<TcpStream> {
        connect(proxy, "x.onion", 1, "u", Duration::from_secs(2)).await
    }

    #[tokio::test]
    async fn proxy_failures_are_errors() {
        let none = fake_proxy([5, 0xff], b"").await;
        assert!(try_connect(none).await.is_err());
        let refused = fake_proxy([5, 0], &[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        assert_eq!(
            try_connect(refused).await.unwrap_err().kind(),
            io::ErrorKind::ConnectionRefused
        );
        let junk = fake_proxy([5, 0], b"HTTP/1.1 400").await;
        assert!(try_connect(junk).await.is_err());
        let truncated = fake_proxy([5, 0], &[5, 0]).await;
        let outcome = connect(truncated, "x", 1, "u", Duration::from_millis(300)).await;
        assert!(outcome.is_err());
        let ok = fake_proxy([5, 0], &[5, 0, 0, 3, 1, b'a', 0, 0]).await;
        assert!(try_connect(ok).await.is_ok());
    }

    #[tokio::test]
    async fn a_public_proxy_address_is_never_dialled() {
        let error = try_connect("8.8.8.8:9050".parse().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
