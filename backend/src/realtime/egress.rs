//! Connect only through the selected node. The caller's single handshake
//! deadline covers DNS, proxy negotiation, TLS and the WebSocket upgrade.
use super::{ReadProgress, heartbeat::Tracked};
use crate::{Store, proxy::Candidate};
use http::Uri;
use hyper_util::{
    client::{
        legacy::connect::{
            HttpConnector,
            proxy::{SocksV5, Tunnel},
        },
        proxy::matcher::{Intercept, Matcher},
    },
    rt::TokioIo,
};
use std::{
    io,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::net::TcpStream;
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, crypto::ring, pki_types::ServerName},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::handshake::client::Request,
};
use tower::{Service, ServiceExt, service_fn};

/// Every transport starts from the inspected TCP socket, so the direct and
/// the proxied leg observe the same bytes.
type Transport = MaybeTlsStream<Tracked<TcpStream>>;
pub(super) enum Egress {
    Direct,
    Via(Box<ProxyPlan>),
}

pub(super) struct ProxyPlan {
    proxy: Intercept,
    target: Uri,
    connecting_since: Arc<Mutex<Option<Instant>>>,
    entry_id: i64,
    fail_threshold: i64,
    cooldown_seconds: i64,
}

impl Egress {
    pub(super) fn prepare(candidate: Option<Candidate>, url: &str) -> Result<Self, ()> {
        let Some(node) = candidate else {
            return Ok(Self::Direct);
        };
        let uri = url.parse::<Uri>().map_err(|_| ())?;
        let secure = uri.scheme_str() == Some("wss");
        let host = uri.host().ok_or(())?;
        // Both tunnel connectors default to 443, including for plain WS.
        let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
        let target = Uri::builder()
            .scheme(if secure { "https" } else { "http" })
            .authority(format!("{host}:{port}"))
            .path_and_query("/")
            .build()
            .map_err(|_| ())?;
        let proxy = Matcher::builder()
            .all(node.url)
            .build()
            .intercept(&target)
            .ok_or(())?;
        if !matches!(
            proxy.uri().scheme_str(),
            Some("http" | "https" | "socks5" | "socks5h")
        ) || proxy.uri().port_u16().is_none_or(|port| port == 0)
        {
            return Err(());
        }
        Ok(Self::Via(Box::new(ProxyPlan {
            proxy,
            target,
            connecting_since: Default::default(),
            entry_id: node.entry_id,
            fail_threshold: node.fail_threshold,
            cooldown_seconds: node.cooldown_seconds,
        })))
    }

    pub(super) async fn record_connect_timeout(&self, store: &Store) {
        if let Self::Via(plan) = self {
            let started = plan.connecting_since.lock().unwrap().take();
            if let Some(started) = started {
                plan.record_outcome(store, started, false).await;
            }
        }
    }

    pub(super) async fn connect_upstream(
        &self,
        store: &Store,
        request: Request,
        reads: ReadProgress,
    ) -> Result<WebSocketStream<MaybeTlsStream<Transport>>, ()> {
        let tls = if request.uri().scheme_str() == Some("wss")
            || matches!(self, Self::Via(plan) if plan.proxy.uri().scheme_str() == Some("https"))
        {
            Some(
                tokio::task::spawn_blocking(tls_config)
                    .await
                    .map_err(|_| ())??,
            )
        } else {
            None
        };
        let connector = tls.clone().map(Connector::Rustls);
        match self {
            Self::Direct => {
                let uri = request.uri();
                let host = uri.host().ok_or(())?.trim_matches(['[', ']']);
                let port = uri
                    .port_u16()
                    .unwrap_or(if uri.scheme_str() == Some("wss") {
                        443
                    } else {
                        80
                    });
                let socket = TcpStream::connect((host, port)).await.map_err(|_| ())?;
                let stream = MaybeTlsStream::Plain(reads.track(socket));
                client_async_tls_with_config(request, stream, None, connector)
                    .await
                    .map(|(ws, _)| ws)
                    .map_err(|_| ())
            }
            Self::Via(plan) => {
                let started = Instant::now();
                let tunnel = plan.tunnel(tls, reads).await;
                // Once CONNECT/SOCKS succeeds, a target TLS or upgrade failure
                // says nothing about the node. Cancellation never reaches here.
                if !matches!(tunnel, Err(TunnelFailure::Unattributed)) {
                    plan.record_outcome(store, started, tunnel.is_ok()).await;
                }
                client_async_tls_with_config(request, tunnel.map_err(|_| ())?, None, connector)
                    .await
                    .map(|(ws, _)| ws)
                    .map_err(|_| ())
            }
        }
    }
}

// The dependency graph includes two rustls providers. Select one explicitly
// and use the same native trust roots as the direct WebSocket client.
// ring is deprecated upstream but is the provider the direct WebSocket
// client already uses; switching would change trust and cipher selection.
#[allow(deprecated)]
fn tls_config() -> Result<Arc<ClientConfig>, ()> {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if roots.is_empty() {
        return Err(());
    }
    let config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| ())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

enum TunnelFailure {
    Node,
    Unattributed,
}

// Only the inner connector is unambiguously talking to the proxy. Clear the
// marker before CONNECT/SOCKS negotiation or any health write can block.
async fn track_proxy_connect<F: Future>(
    since: Arc<Mutex<Option<Instant>>>,
    connect: F,
) -> F::Output {
    *since.lock().unwrap() = Some(Instant::now());
    let result = connect.await;
    *since.lock().unwrap() = None;
    result
}

impl ProxyPlan {
    async fn record_outcome(&self, store: &Store, started: Instant, success: bool) {
        let _ = store
            .record_proxy_outcome(
                self.entry_id,
                success,
                started.elapsed().as_millis() as i64,
                "realtime proxy connection failed",
                self.fail_threshold,
                self.cooldown_seconds,
            )
            .await;
    }

    async fn tunnel(
        &self,
        tls: Option<Arc<ClientConfig>>,
        reads: ReadProgress,
    ) -> Result<Transport, TunnelFailure> {
        let uri = self.proxy.uri().clone();
        if matches!(uri.scheme_str(), Some("socks5" | "socks5h")) {
            return self.socks(uri, reads).await;
        }
        let connector = service_fn(move |uri: Uri| {
            let tls = tls.clone();
            let reads = reads.clone();
            async move {
                let host = uri
                    .host()
                    .ok_or(io::ErrorKind::InvalidInput)?
                    .trim_matches(['[', ']']);
                let stream =
                    TcpStream::connect((host, uri.port_u16().ok_or(io::ErrorKind::InvalidInput)?))
                        .await?;
                let stream = reads.track(stream);
                let stream = if uri.scheme_str() == Some("https") {
                    let name = ServerName::try_from(host.to_owned()).map_err(io::Error::other)?;
                    let tls = TlsConnector::from(tls.ok_or(io::ErrorKind::InvalidInput)?);
                    MaybeTlsStream::Rustls(tls.connect(name, stream).await?)
                } else {
                    MaybeTlsStream::Plain(stream)
                };
                Ok::<_, io::Error>(TokioIo::new(stream))
            }
        })
        .map_future(|connect| track_proxy_connect(self.connecting_since.clone(), connect));
        let mut tunnel = Tunnel::new(uri, connector);
        if let Some(auth) = self.proxy.basic_auth() {
            tunnel = tunnel.with_auth(auth.clone());
        }
        type TunnelError = <Tunnel<HttpConnector> as Service<Uri>>::Error;
        tunnel
            .oneshot(self.target.clone())
            .await
            .map(TokioIo::into_inner)
            .map_err(|err| match err {
                TunnelError::ConnectFailed(_) | TunnelError::ProxyAuthRequired => {
                    TunnelFailure::Node
                }
                _ => TunnelFailure::Unattributed,
            })
    }

    async fn socks(&self, uri: Uri, reads: ReadProgress) -> Result<Transport, TunnelFailure> {
        let target = if uri.scheme_str() == Some("socks5") {
            // Resolve asynchronously, unlike the connector's blocking local DNS mode.
            let authority = self.target.authority().ok_or(TunnelFailure::Unattributed)?;
            let addr = tokio::net::lookup_host(authority.as_str())
                .await
                .map_err(|_| TunnelFailure::Unattributed)?
                .next()
                .ok_or(TunnelFailure::Unattributed)?;
            Uri::from_maybe_shared(addr.to_string()).map_err(|_| TunnelFailure::Unattributed)?
        } else {
            self.target.clone()
        };
        let mut connector = HttpConnector::new();
        connector.enforce_http(false);
        let connector = connector
            .map_future(|connect| track_proxy_connect(self.connecting_since.clone(), connect));
        let mut socks = SocksV5::new(uri, connector).local_dns(false);
        if let Some((user, pass)) = self.proxy.raw_auth() {
            socks = socks.with_auth(user.into(), pass.into());
        }
        type SocksError = <SocksV5<HttpConnector> as Service<Uri>>::Error;
        socks
            .oneshot(target)
            .await
            .map(|stream| MaybeTlsStream::Plain(reads.track(stream.into_inner())))
            .map_err(|err| match err {
                SocksError::Inner(_) => TunnelFailure::Node,
                // hyper-util keeps the nested SOCKS auth enum private. Only
                // known auth rejections qualify, never destination errors.
                SocksError::V5(reason)
                    if matches!(
                        reason.to_string().as_str(),
                        "credentials not accepted"
                            | "server does not support user/pass authentication"
                    ) =>
                {
                    TunnelFailure::Node
                }
                _ => TunnelFailure::Unattributed,
            })
    }
}
