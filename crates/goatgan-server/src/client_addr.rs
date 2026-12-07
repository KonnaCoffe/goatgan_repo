//! Who is on the other end of a request, for failed-login throttling, audit
//! records and logs.
//!
//! Behind a reverse proxy every connection comes from the proxy. The proxy
//! appends the address it saw to `X-Forwarded-For`, but a client can put
//! anything in the part it sends itself, so the header is read only when the
//! connection comes from a trusted proxy (`server.trustedProxies`), and only
//! from the right: the
//! first entry that is not itself a trusted proxy is the client.
//! `Forwarded` (RFC 7239) is not read. The address clients see in responses
//! (`X-Forwarded-Host`, `X-Forwarded-Proto`) is believed on the same terms:
//! requests from a trusted proxy carry [`ViaTrustedProxy`].

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};
use serde::{Deserialize, Deserializer};

use crate::config::ServerConfig;

/// An address or a CIDR block (`10.0.0.0/8`, `fd00::/8`, `192.0.2.7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

impl FromStr for IpNet {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let bad = || format!("{s:?} is not an IP address or CIDR block");
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let addr = IpAddr::from_str(addr).map_err(|_| bad())?.to_canonical();
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p.parse::<u8>().ok().filter(|&p| p <= max).ok_or_else(bad)?,
            None => max,
        };
        Ok(Self { addr, prefix })
    }
}

impl fmt::Display for IpNet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

impl<'de> Deserialize<'de> for IpNet {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Marks a request whose connection comes from a trusted proxy.
#[derive(Debug, Clone, Copy)]
pub struct ViaTrustedProxy;

/// Finds the client address of a request (see the module documentation).
#[derive(Debug, Clone, Default)]
pub struct ClientAddr {
    proxies: Vec<IpNet>,
}

impl ClientAddr {
    pub fn new(cfg: &ServerConfig) -> Self {
        Self {
            proxies: cfg.trusted_proxies.clone(),
        }
    }

    fn trusted(&self, ip: IpAddr) -> bool {
        self.proxies.iter().any(|n| n.contains(ip))
    }

    /// Whether `peer` is a reverse proxy in `server.trustedProxies`: its
    /// connections carry other clients' requests.
    pub fn is_proxy(&self, peer: IpAddr) -> bool {
        self.trusted(peer.to_canonical())
    }

    /// Whether the connection of a request comes from a trusted proxy.
    pub fn via_trusted_proxy(&self, ext: &Extensions) -> bool {
        ext.get::<ConnectInfo<SocketAddr>>()
            .is_some_and(|c| self.is_proxy(c.0.ip()))
    }

    /// The client address as text; empty when the connection address is
    /// unknown (requests made without a listener, as in tests).
    pub fn of(&self, ext: &Extensions, headers: &HeaderMap) -> String {
        let peer = ext.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
        self.resolve(peer, headers)
            .map(|ip| ip.to_string())
            .unwrap_or_default()
    }

    pub fn resolve(&self, peer: Option<IpAddr>, headers: &HeaderMap) -> Option<IpAddr> {
        let peer = peer.map(|p| p.to_canonical());
        let Some(p) = peer.filter(|&p| self.trusted(p)) else {
            return peer;
        };
        // Several header lines read as one list, in order.
        let hops: Vec<&str> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .collect();
        let mut nearest = p;
        for hop in hops.iter().rev() {
            // Something a trusted proxy would not write: whatever is left of
            // it came from the client, so the last trusted hop is the answer.
            let Some(ip) = parse_hop(hop) else {
                break;
            };
            nearest = ip;
            if !self.trusted(ip) {
                break;
            }
        }
        Some(nearest)
    }
}

tokio::task_local! {
    static CLIENT: String;
}

/// Runs `f` (a request's handling) with `client` as its [`current`] address.
pub async fn scope<F: std::future::Future>(client: String, f: F) -> F::Output {
    CLIENT.scope(client, f).await
}

/// The client address of the request being handled; empty outside one.
pub fn current() -> String {
    CLIENT.try_with(Clone::clone).unwrap_or_default()
}

/// `192.0.2.1`, `192.0.2.1:5000`, `2001:db8::1` or `[2001:db8::1]:5000`.
fn parse_hop(s: &str) -> Option<IpAddr> {
    if let Ok(ip) = IpAddr::from_str(s) {
        return Some(ip.to_canonical());
    }
    if let Ok(sa) = SocketAddr::from_str(s) {
        return Some(sa.ip().to_canonical());
    }
    let inner = s.strip_prefix('[')?.strip_suffix(']')?;
    IpAddr::from_str(inner).ok().map(|ip| ip.to_canonical())
}

/// What one client is counted under in rate limits. An IPv6 host picks from
/// a whole /64, so that is one client.
pub fn network(client: &str) -> String {
    match client.parse::<IpAddr>() {
        Ok(IpAddr::V6(a)) => {
            let [a, b, c, d, ..] = a.segments();
            format!("{a:x}:{b:x}:{c:x}:{d:x}::/64")
        }
        _ => client.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn addr(proxies: &[&str]) -> ClientAddr {
        ClientAddr {
            proxies: proxies.iter().map(|p| p.parse().unwrap()).collect(),
        }
    }

    fn xff(values: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append("x-forwarded-for", HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn nets() {
        let n: IpNet = "10.1.0.0/16".parse().unwrap();
        assert!(n.contains(ip("10.1.200.3")));
        assert!(!n.contains(ip("10.2.0.1")));
        assert!(n.contains(ip("::ffff:10.1.0.9")), "IPv4-mapped peers");
        let one: IpNet = "192.0.2.7".parse().unwrap();
        assert!(one.contains(ip("192.0.2.7")) && !one.contains(ip("192.0.2.8")));
        let all: IpNet = "0.0.0.0/0".parse().unwrap();
        assert!(all.contains(ip("203.0.113.1")) && !all.contains(ip("::1")));
        let v6: IpNet = "fd00::/8".parse().unwrap();
        assert!(v6.contains(ip("fd12::1")) && !v6.contains(ip("fe80::1")));
        for bad in ["", "10.0.0.0/33", "fd00::/129", "proxy.local", "10.0.0.0/x"] {
            assert!(bad.parse::<IpNet>().is_err(), "{bad}");
        }
        assert_eq!(
            "10.1.2.3/8".parse::<IpNet>().unwrap().to_string(),
            "10.1.2.3/8"
        );
    }

    #[test]
    fn nobody_trusted_by_default() {
        let a = ClientAddr::default();
        let h = xff(&["198.51.100.7"]);
        assert_eq!(
            a.resolve(Some(ip("192.0.2.10")), &h),
            Some(ip("192.0.2.10"))
        );
        assert_eq!(a.resolve(None, &h), None);
    }

    #[test]
    fn untrusted_peer_cannot_forge() {
        let a = addr(&["10.0.0.0/8"]);
        let h = xff(&["198.51.100.7, 10.0.0.2"]);
        assert_eq!(
            a.resolve(Some(ip("192.0.2.10")), &h),
            Some(ip("192.0.2.10"))
        );
    }

    #[test]
    fn rightmost_untrusted_hop_is_the_client() {
        let a = addr(&["10.0.0.0/8"]);
        let peer = Some(ip("10.0.0.1"));
        // The client put 1.1.1.1 in front; the proxy appended what it saw.
        let h = xff(&["1.1.1.1, 198.51.100.7"]);
        assert_eq!(a.resolve(peer, &h), Some(ip("198.51.100.7")));
        // A chain of proxies is skipped, across header lines too.
        let h = xff(&["1.1.1.1, 198.51.100.7", "10.0.0.3:4431, 10.0.0.2"]);
        assert_eq!(a.resolve(peer, &h), Some(ip("198.51.100.7")));
        // Without the header, the proxy itself.
        assert_eq!(a.resolve(peer, &HeaderMap::new()), peer);
        // Only proxies listed: the farthest one.
        let h = xff(&["10.0.0.3, 10.0.0.2"]);
        assert_eq!(a.resolve(peer, &h), Some(ip("10.0.0.3")));
        // Garbage stops the walk at the last trusted hop.
        let h = xff(&["198.51.100.7, unknown, 10.0.0.2"]);
        assert_eq!(a.resolve(peer, &h), Some(ip("10.0.0.2")));
        // IPv6 forms and IPv4-mapped peers.
        let h = xff(&["[2001:db8::5]:1234"]);
        assert_eq!(
            a.resolve(Some(ip("::ffff:10.0.0.1")), &h),
            Some(ip("2001:db8::5"))
        );
    }
}
