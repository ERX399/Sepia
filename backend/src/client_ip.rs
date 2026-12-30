//! Resolve forwarding headers exactly once, before any route or limiter.
use axum::{
    extract::{ConnectInfo, Request, State},
    http::HeaderMap,
    middleware::Next,
    response::Response,
};
use ipnet::IpNet;
use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::Arc,
};

const CONFIG: &str = "trusted-proxies.json";
const XFF: &str = "x-forwarded-for";
const REAL_IP: &str = "x-real-ip";

/// Only list proxies that append the observed client to X-Forwarded-For.
/// Enable X-Real-IP only when the proxy overwrites that header.
#[derive(Clone, Default)]
pub struct TrustedProxies {
    networks: Arc<[IpNet]>,
    allow_x_real_ip: bool,
}

impl TrustedProxies {
    pub fn new(networks: &[&str], allow_x_real_ip: bool) -> Result<Self, String> {
        let mut parsed = Vec::with_capacity(networks.len());
        for entry in networks {
            let network = entry
                .parse::<IpNet>()
                .or_else(|_| entry.parse::<IpAddr>().map(IpNet::from))
                .map_err(|_| "invalid network in trusted-proxies.json")?;
            let network = match network {
                IpNet::V6(net) if net.addr().to_ipv4_mapped().is_some() => {
                    let prefix = net
                        .prefix_len()
                        .checked_sub(96)
                        .ok_or("invalid mapped network in trusted-proxies.json")?;
                    IpNet::new(network.addr().to_canonical(), prefix)
                        .map_err(|_| "invalid network in trusted-proxies.json")?
                }
                _ => network,
            };
            parsed.push(network);
        }
        Ok(Self {
            networks: parsed.into(),
            allow_x_real_ip,
        })
    }

    pub fn load(directory: &Path, enabled: bool) -> Result<Self, String> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Config {
            networks: Vec<String>,
            #[serde(default)]
            allow_x_real_ip: bool,
        }

        if !enabled {
            return Ok(Self::default());
        }
        let path = directory.join(CONFIG);
        let policy = match std::fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Ok(_) if path.is_file() => {
                let bytes = std::fs::read(path).map_err(|_| "cannot read trusted-proxies.json")?;
                let config: Config =
                    serde_json::from_slice(&bytes).map_err(|_| "invalid trusted-proxies.json")?;
                let networks = config
                    .networks
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                Self::new(&networks, config.allow_x_real_ip)?
            }
            _ => return Err("cannot read trusted-proxies.json".into()),
        };
        if policy.networks.is_empty() {
            eprintln!(
                "Forwarded addresses ignored: configure networks in trusted-proxies.json in the data directory"
            );
        }
        Ok(policy)
    }

    fn contains(&self, ip: IpAddr) -> bool {
        self.networks
            .iter()
            .any(|net| net.contains(&ip.to_canonical()))
    }
}

#[derive(Clone, Copy)]
pub struct TransportPeer(pub SocketAddr);

pub(crate) async fn ingress(
    State(policy): State<TrustedProxies>,
    mut request: Request,
    next: Next,
) -> Response {
    apply_client_ip(&mut request, &policy);
    next.run(request).await
}

fn apply_client_ip(request: &mut Request, policy: &TrustedProxies) {
    if request.extensions().get::<TransportPeer>().is_none()
        && let Some(ConnectInfo(peer)) = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .copied()
    {
        let ip = resolve_client_ip(request.headers(), peer.ip(), policy);
        request.extensions_mut().insert(TransportPeer(peer));
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(ip, peer.port())));
    }
    request.headers_mut().remove(XFF);
    request.headers_mut().remove(REAL_IP);
}

/// Existing handlers see the effective ConnectInfo. Standalone routers always
/// use the socket address, even when the deployment switch is on.
pub(crate) fn client_ip(_headers: &HeaderMap, peer: IpAddr, _trusted_proxy: bool) -> IpAddr {
    peer
}

fn resolve_client_ip(headers: &HeaderMap, peer: IpAddr, policy: &TrustedProxies) -> IpAddr {
    if !policy.contains(peer) {
        return peer;
    }
    let name = if headers.contains_key(XFF) {
        XFF
    } else if policy.allow_x_real_ip {
        REAL_IP
    } else {
        return peer;
    };
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next().and_then(|value| value.to_str().ok()) else {
        return peer;
    };
    if values.next().is_some() {
        return peer;
    }
    if name == REAL_IP {
        return parse_address(value).unwrap_or(peer);
    }
    let mut client = None;
    // Validate even the untrusted prefix. Never use a partially valid chain.
    for (index, hop) in value.rsplit(',').enumerate() {
        if index >= 32 {
            return peer;
        }
        let Some(ip) = parse_address(hop) else {
            return peer;
        };
        if client.is_none() && !policy.contains(ip) {
            client = Some(ip);
        }
    }
    client.unwrap_or(peer)
}

fn parse_address(value: &str) -> Option<IpAddr> {
    let value = value.trim();
    if value.contains('%') {
        return None;
    }
    value
        .parse::<IpAddr>()
        .or_else(|_| value.parse::<SocketAddr>().map(|addr| addr.ip()))
        .ok()
        .map(|ip| ip.to_canonical())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(values: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in values {
            headers.append(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        headers
    }

    fn peer() -> IpAddr {
        "172.17.0.1".parse().unwrap()
    }

    #[test]
    fn trust_stops_at_the_first_unknown_hop() {
        let policy =
            TrustedProxies::new(&["172.17.0.1", "10.0.0.0/24", "2001:db8::/48"], true).unwrap();
        let forwarded = headers(&[(
            XFF,
            "203.0.113.1, 198.51.100.4:80, [2001:db8::2]:443, ::ffff:10.0.0.1",
        )]);
        let unknown = "192.0.2.1".parse().unwrap();
        assert_eq!(resolve_client_ip(&forwarded, unknown, &policy), unknown);
        assert_eq!(
            resolve_client_ip(&forwarded, peer(), &TrustedProxies::default()),
            peer()
        );
        assert_eq!(client_ip(&forwarded, peer(), true), peer());
        assert_eq!(client_ip(&forwarded, peer(), false), peer());
        let mapped = "::ffff:172.17.0.1".parse().unwrap();
        assert_eq!(
            resolve_client_ip(&forwarded, mapped, &policy),
            "198.51.100.4".parse::<IpAddr>().unwrap()
        );
        let ipv6 = "2001:db9::1";
        assert_eq!(
            resolve_client_ip(&headers(&[(XFF, ipv6)]), peer(), &policy),
            ipv6.parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn invalid_or_ambiguous_chains_never_fall_through_to_real_ip() {
        let policy = TrustedProxies::new(&["172.17.0.1"], true).unwrap();
        let too_long = ["192.0.2.1"; 33].join(",");
        for value in [
            "",
            ",192.0.2.1",
            "bad, 192.0.2.1",
            "192.0.2.1,",
            "192.0.2.1:65536",
            "192.0.2.1:-1",
            "[::1]",
            "[::1]:abc",
            "[::1]:80extra",
            "[::1%2]:80",
            "[192.0.2.1]:80",
            "172.17.0.1",
            &too_long,
        ] {
            let forwarded = headers(&[(XFF, value), (REAL_IP, "198.51.100.9")]);
            assert_eq!(resolve_client_ip(&forwarded, peer(), &policy), peer());
        }
        for name in [XFF, REAL_IP] {
            let repeated = headers(&[(name, "198.51.100.9"), (name, "192.0.2.1")]);
            assert_eq!(resolve_client_ip(&repeated, peer(), &policy), peer());
        }
        let single = headers(&[(REAL_IP, "198.51.100.9")]);
        let disabled = TrustedProxies::new(&["172.17.0.1"], false).unwrap();
        assert_eq!(resolve_client_ip(&single, peer(), &disabled), peer());
        assert_eq!(
            resolve_client_ip(&single, peer(), &policy),
            "198.51.100.9".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn configuration_is_opt_in_and_all_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG);
        assert!(
            !TrustedProxies::load(dir.path(), true)
                .unwrap()
                .contains(peer())
        );
        for data in [
            "invalid",
            "{}",
            r#"{"networks":["172.17.0.1","bad"]}"#,
            r#"{"networks":["172.17.0.1","::ffff:192.0.2.1/95"]}"#,
            r#"{"networks":[],"typo":true}"#,
        ] {
            std::fs::write(&path, data).unwrap();
            assert!(TrustedProxies::load(dir.path(), true).is_err());
            assert!(
                !TrustedProxies::load(dir.path(), false)
                    .unwrap()
                    .contains(peer())
            );
        }
        std::fs::write(&path, r#"{"networks":["::ffff:172.17.0.0/112"]}"#).unwrap();
        let policy = TrustedProxies::load(dir.path(), true).unwrap();
        assert!(policy.contains(peer()));
        assert!(!policy.allow_x_real_ip);
    }

    #[test]
    fn mapped_prefixes_span_all_ipv4_or_a_single_host_at_the_boundaries() {
        let all = TrustedProxies::new(&["::ffff:0.0.0.0/96"], false).unwrap();
        assert!(all.contains("0.0.0.0".parse().unwrap()));
        assert!(all.contains("255.255.255.255".parse().unwrap()));
        assert!(!all.contains("2001:db8::1".parse().unwrap()));

        let host = TrustedProxies::new(&["::ffff:172.17.0.1/128"], false).unwrap();
        assert!(host.contains(peer()));
        assert!(host.contains("::ffff:172.17.0.1".parse().unwrap()));
        assert!(!host.contains("172.17.0.0".parse().unwrap()));
    }

    #[test]
    fn ingress_preserves_transport_and_strips_headers() {
        let policy = TrustedProxies::new(&["172.17.0.1"], true).unwrap();
        let mut request = Request::new(axum::body::Body::empty());
        *request.headers_mut() = headers(&[(XFF, "192.0.2.1"), (REAL_IP, "192.0.2.2")]);
        apply_client_ip(&mut request, &policy);
        assert!(request.headers().is_empty());
        assert!(
            request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .is_none()
        );
        let peer = SocketAddr::new(peer(), 8888);
        request.extensions_mut().insert(ConnectInfo(peer));
        for ip in ["192.0.2.1", "192.0.2.2"] {
            *request.headers_mut() = headers(&[(XFF, ip)]);
            apply_client_ip(&mut request, &policy);
            assert!(request.headers().is_empty());
            assert_eq!(request.extensions().get::<TransportPeer>().unwrap().0, peer);
            assert_eq!(
                request
                    .extensions()
                    .get::<ConnectInfo<SocketAddr>>()
                    .unwrap()
                    .0,
                "192.0.2.1:8888".parse().unwrap()
            );
        }
    }
}
