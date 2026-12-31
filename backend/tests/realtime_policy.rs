use futures_util::{SinkExt, StreamExt};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    policy::ClientPolicy,
    rewrite::{HeaderRule, ParamReplaceRule, RewriteConfig},
    server::{AppState, app},
    snapshot::Snapshots,
};
use serde_json::json;
use sqlx::SqlitePool;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, accept_hdr_async, connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest, handshake::server::Request},
};

const PATHS: [&str; 2] = ["/v1/realtime", "/v1/live"];
const LIMIT: Duration = Duration::from_secs(10);

struct Gateway {
    _dir: tempfile::TempDir,
    store: Store,
    snapshots: Arc<Snapshots>,
    db: SqlitePool,
    pool: i64,
    addr: SocketAddr,
    client: String,
}

impl Gateway {
    async fn new(target: impl std::fmt::Display, enabled: bool, bound: bool) -> Self {
        Self::with_rules(
            target,
            enabled,
            bound,
            Default::default(),
            Default::default(),
        )
        .await
    }

    async fn with_rules(
        target: impl std::fmt::Display,
        enabled: bool,
        bound: bool,
        provider_rules: RewriteConfig,
        route_rules: RewriteConfig,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("realtime.db");
        let store = Store::connect(&path).await.unwrap();
        let db = SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("edge", 1, 60).await.unwrap().id;
        store
            .set_setting("proxy_pool_enabled", &json!(enabled))
            .await
            .unwrap();
        let provider = store
            .create_provider(
                NewProvider {
                    name: "upstream".into(),
                    protocol: ProviderProtocol::OpenAI,
                    endpoint: format!("http://{target}/v1"),
                    models: vec!["candidate".into()],
                    plugin_id: None,
                    mode: "single".into(),
                    rewrite: provider_rules,
                },
                &uuid::Uuid::new_v4().to_string(),
                &[],
                &KeyStore::testing(),
            )
            .await
            .unwrap();
        if bound {
            sqlx::query("UPDATE providers SET proxy_pool_id = ? WHERE id = ?")
                .bind(pool)
                .bind(provider.id)
                .execute(&db)
                .await
                .unwrap();
        }
        store
            .create_route(NewRoute {
                slug: "audio".into(),
                name: "audio".into(),
                description: String::new(),
                patterns: vec!["audio".into()],
                provider_id: provider.id,
                model: "candidate".into(),
                candidates: vec![(provider.id, "candidate".into())],
                is_default: false,
                list_members: true,
                rewrite: route_rules,
            })
            .await
            .unwrap();
        let client = store
            .create_client_key(UpsertClientKey {
                name: "listener".into(),
                models: vec!["audio".into()],
                token_limit: 0,
                max_amount_micros: 0,
                rpm: 0,
                tpm: 0,
                expires_at: None,
                secret: None,
            })
            .await
            .unwrap()
            .plaintext;
        let state = AppState::for_testing(store.clone()).await;
        let snapshots = state.snapshots.clone();
        let listener = listen().await;
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            axum::serve(
                listener,
                app(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .into_future(),
        );
        Self {
            _dir: dir,
            store,
            snapshots,
            db,
            pool,
            addr,
            client,
        }
    }

    async fn add_proxy(&self, listener: &TcpListener, scheme: &str) -> i64 {
        self.store
            .add_proxy_entry(
                self.pool,
                scheme,
                "127.0.0.1",
                listener.local_addr().unwrap().port().into(),
                "",
                None,
                &KeyStore::testing(),
            )
            .await
            .unwrap()
            .id
    }

    async fn open(&self, path: &str) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, u16> {
        let mut request = format!("ws://{}{path}?model=audio", self.addr)
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            http::header::AUTHORIZATION,
            format!("Bearer {}", self.client).parse().unwrap(),
        );
        match timeout(LIMIT, connect_async(request)).await.unwrap() {
            Ok((socket, _)) => Ok(socket),
            Err(Error::Http(response)) => Err(response.status().as_u16()),
            Err(_) => panic!("WebSocket transport failed"),
        }
    }

    async fn counts(&self) -> (i64, i64, i64) {
        sqlx::query_as("SELECT (SELECT COUNT(*) FROM requests), (SELECT COUNT(*) FROM realtime_sessions), (SELECT COUNT(*) FROM quota_reservations)")
            .fetch_one(&self.db).await.unwrap()
    }

    // The gateway releases both sockets before it settles the session, so a
    // closed client socket does not imply the database has caught up yet.
    async fn settled(&self) -> (i64, i64, i64) {
        timeout(LIMIT, async {
            loop {
                let open: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM realtime_sessions WHERE ended_at IS NULL",
                )
                .fetch_one(&self.db)
                .await
                .unwrap();
                if open == 0 {
                    return self.counts().await;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    async fn close_reason(&self) -> String {
        timeout(LIMIT, async {
            loop {
                let reason: String =
                    sqlx::query_scalar("SELECT close_reason FROM realtime_sessions")
                        .fetch_one(&self.db)
                        .await
                        .unwrap();
                if !reason.is_empty() {
                    return reason;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }
}

async fn listen() -> TcpListener {
    TcpListener::bind(("127.0.0.1", 0)).await.unwrap()
}

async fn tunnel(proxy: &TcpListener, target: SocketAddr, status: u16) -> TcpStream {
    let (mut socket, _) = proxy.accept().await.unwrap();
    let mut lines = BufReader::new(&mut socket).lines();
    let first = lines.next_line().await.unwrap().unwrap();
    assert!(first == format!("CONNECT {target} HTTP/1.1"));
    while let Some(line) = lines.next_line().await.unwrap() {
        if line.is_empty() {
            break;
        }
        assert!(!line.split_once(':').is_some_and(|(name, _)| {
            name.eq_ignore_ascii_case(http::header::AUTHORIZATION.as_str())
        }));
    }
    socket
        .write_all(format!("HTTP/1.1 {status} Reply\r\n\r\n").as_bytes())
        .await
        .unwrap();
    socket
}

async fn exchange(gateway: &Gateway, path: &str, socket: impl Future<Output = TcpStream>) {
    exchange_checked(gateway, path, socket, |req| {
        req.uri().query() == Some("model=candidate")
    })
    .await
}

async fn exchange_checked(
    gateway: &Gateway,
    path: &str,
    socket: impl Future<Output = TcpStream>,
    check: fn(&Request) -> bool,
) {
    let client = async {
        let mut ws = gateway.open(path).await.unwrap();
        let frame = Message::text("ping");
        assert!(ws.send(frame.clone()).await.is_ok());
        assert!(matches!(ws.next().await, Some(Ok(reply)) if reply == frame));
        let _ = ws.close(None).await;
    };
    let upstream = async {
        // The rejection type is tungstenite's fixed HTTP response type.
        #[allow(clippy::result_large_err)]
        let Ok(mut ws) = accept_hdr_async(socket.await, |request: &Request, response| {
            assert!(check(request));
            Ok(response)
        })
        .await
        else {
            panic!("upstream handshake failed")
        };
        let Some(Ok(frame)) = ws.next().await else {
            panic!("no frame")
        };
        assert!(ws.send(frame).await.is_ok());
    };
    timeout(LIMIT, async { tokio::join!(client, upstream) })
        .await
        .unwrap();
}

#[tokio::test]
async fn both_paths_require_a_healthy_bound_pool_and_rotate_nodes() {
    let direct = listen().await;
    let target = direct.local_addr().unwrap();
    let gateway = Gateway::new(target, true, true).await;
    for path in PATHS {
        assert!(matches!(gateway.open(path).await, Err(503)));
    }
    assert_eq!(gateway.counts().await, (0, 0, 0));
    let proxies = [listen().await, listen().await];
    let first = gateway.add_proxy(&proxies[0], "http").await;
    let second = gateway.add_proxy(&proxies[1], "http").await;
    gateway
        .store
        .set_proxy_pool_enabled(gateway.pool, false)
        .await
        .unwrap();
    assert!(matches!(gateway.open(PATHS[0]).await, Err(503)));
    gateway
        .store
        .set_proxy_pool_enabled(gateway.pool, true)
        .await
        .unwrap();
    for (path, proxy) in PATHS.into_iter().zip(&proxies) {
        exchange(&gateway, path, tunnel(proxy, target, 200)).await;
    }
    let health = gateway.store.proxy_health(gateway.pool).await.unwrap();
    for id in [first, second] {
        assert_eq!(health[&id].consecutive_failures, 0);
        assert!(health[&id].last_latency_ms.is_some());
    }
    assert!(
        matches!(direct.into_std().unwrap().accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
    );
}

#[tokio::test]
async fn disabled_or_unbound_pool_preserves_direct_connections() {
    for (enabled, bound) in [(false, true), (true, false)] {
        let direct = listen().await;
        let gateway = Gateway::new(direct.local_addr().unwrap(), enabled, bound).await;
        exchange(&gateway, PATHS[0], async {
            direct.accept().await.unwrap().0
        })
        .await;
        assert!(
            gateway
                .store
                .proxy_health(gateway.pool)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn only_proxy_rejection_cools_the_node_and_never_retries_direct() {
    let direct = listen().await;
    let target = direct.local_addr().unwrap();
    let gateway = Gateway::new(target, true, true).await;
    let proxy = listen().await;
    let id = gateway.add_proxy(&proxy, "http").await;
    for status in [200, 407] {
        let mut ws = gateway.open(PATHS[1]).await.unwrap();
        timeout(LIMIT, async {
            let mut socket = tunnel(&proxy, target, status).await;
            if status == 200 {
                socket
                    .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                    .await
                    .unwrap();
            }
            drop(socket);
            let _ = ws.next().await;
        })
        .await
        .unwrap();
        let health = gateway.store.proxy_health(gateway.pool).await.unwrap();
        assert_eq!(health[&id].consecutive_failures, i64::from(status == 407));
    }
    assert!(matches!(gateway.open(PATHS[0]).await, Err(503)));
    assert_eq!(gateway.settled().await, (2, 2, 0));
    assert!(
        matches!(direct.into_std().unwrap().accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
    );
}

#[tokio::test]
async fn local_failures_do_not_leave_reservations() {
    let direct = listen().await;
    let gateway = Gateway::new(direct.local_addr().unwrap(), true, true).await;
    gateway.add_proxy(&listen().await, "http").await;
    sqlx::query("CREATE TRIGGER reject_session BEFORE INSERT ON realtime_sessions BEGIN SELECT RAISE(ABORT, 'unavailable'); END")
        .execute(&gateway.db).await.unwrap();
    assert!(matches!(gateway.open(PATHS[0]).await, Err(500)));
    assert_eq!(gateway.counts().await, (1, 0, 0));
    sqlx::query("DROP TABLE proxy_health")
        .execute(&gateway.db)
        .await
        .unwrap();
    assert!(matches!(gateway.open(PATHS[0]).await, Err(503)));
    assert_eq!(gateway.counts().await, (1, 0, 0));
}

#[tokio::test]
async fn socks_resolves_locally_only_for_socks5() {
    for (scheme, target) in [
        ("socks5", "localhost:8080"),
        ("socks5h", "upstream.invalid:8080"),
    ] {
        let gateway = Gateway::new(target, true, true).await;
        let proxy = listen().await;
        gateway.add_proxy(&proxy, scheme).await;
        exchange(&gateway, PATHS[1], async {
            let (mut stream, _) = proxy.accept().await.unwrap();
            let mut greeting = [0; 3];
            stream.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            stream.write_all(&[5, 0]).await.unwrap();
            let mut command = [0; 4];
            stream.read_exact(&mut command).await.unwrap();
            match (scheme, command[3]) {
                ("socks5", 1) => {
                    stream.read_exact(&mut [0; 4]).await.unwrap();
                }
                ("socks5", 4) => {
                    stream.read_exact(&mut [0; 16]).await.unwrap();
                }
                ("socks5h", 3) => {
                    let mut host = vec![0; stream.read_u8().await.unwrap().into()];
                    stream.read_exact(&mut host).await.unwrap();
                    assert!(host == b"upstream.invalid");
                }
                _ => panic!("wrong SOCKS address type"),
            }
            assert_eq!(stream.read_u16().await.unwrap(), 8080);
            stream
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            stream
        })
        .await;
    }
}

#[tokio::test]
async fn only_a_timeout_during_proxy_connect_cools_the_node() {
    for (scheme, cancel) in [("http", false), ("https", true), ("https", false)] {
        let gateway = Gateway::new("upstream.invalid:8080", true, true).await;
        gateway
            .store
            .set_setting("connect_timeout_seconds", &json!(1))
            .await
            .unwrap();
        gateway.snapshots.refresh(&gateway.store).await.unwrap();
        let proxy = listen().await;
        let id = gateway.add_proxy(&proxy, scheme).await;
        let mut ws = gateway.open(PATHS[0]).await.unwrap();
        timeout(LIMIT, async {
            let (mut socket, _) = proxy.accept().await.unwrap();
            // Stall the proxy's TLS handshake or the reply to CONNECT.
            let first = socket.read_u8().await.unwrap();
            assert_eq!(first, if scheme == "https" { 0x16 } else { b'C' });
            if cancel {
                ws.close(None).await.unwrap();
            }
            let _ = ws.next().await;
        })
        .await
        .unwrap();
        let reason = gateway.close_reason().await;
        assert_eq!(
            reason,
            if cancel {
                "client_disconnected_during_handshake"
            } else {
                "upstream_handshake_timeout"
            }
        );
        let health = gateway.store.proxy_health(gateway.pool).await.unwrap();
        if scheme == "https" && !cancel {
            assert_eq!(health[&id].consecutive_failures, 1);
            assert!(health[&id].cooldown_until.is_some());
            assert!(matches!(gateway.open(PATHS[1]).await, Err(503)));
        } else {
            assert!(health.is_empty());
        }
        assert_eq!(gateway.settled().await, (1, 1, 0));
    }
}

#[tokio::test]
async fn cancelling_a_pending_tunnel_releases_quota_without_penalizing_the_node() {
    let gateway = Gateway::new("upstream.invalid:8080", true, true).await;
    let proxy = listen().await;
    gateway.add_proxy(&proxy, "http").await;
    let mut ws = gateway.open(PATHS[0]).await.unwrap();
    timeout(LIMIT, async {
        let (_pending, _) = proxy.accept().await.unwrap();
        ws.close(None).await.unwrap();
        let _ = ws.next().await;
    })
    .await
    .unwrap();
    assert!(
        gateway
            .store
            .proxy_health(gateway.pool)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(gateway.settled().await, (1, 1, 0));
}

fn rules(name: &str, region: &str, model: &str) -> RewriteConfig {
    RewriteConfig {
        headers: vec![HeaderRule {
            name: name.into(),
            value: region.into(),
        }],
        param_replace: vec![ParamReplaceRule {
            field: "model".into(),
            pattern: "^candidate$".into(),
            replacement: model.into(),
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn both_paths_merge_handshake_rules_before_direct_or_proxy_transport() {
    for bound in [false, true] {
        let direct = listen().await;
        let target = direct.local_addr().unwrap();
        let mut provider = rules("X-Region", "south", "provider");
        provider.headers.push(HeaderRule {
            name: "X-Mode".into(),
            value: "voice".into(),
        });
        let route = rules("x-region", "north", "area/a + b&c");
        let gateway = Gateway::with_rules(target, true, bound, provider, route).await;
        let proxy = listen().await;
        gateway.add_proxy(&proxy, "http").await;
        for path in PATHS {
            exchange_checked(
                &gateway,
                path,
                async {
                    if bound {
                        tunnel(&proxy, target, 200).await
                    } else {
                        direct.accept().await.unwrap().0
                    }
                },
                |req| {
                    let headers = req.headers();
                    req.uri().path() == "/v1/realtime"
                        && req.uri().query() == Some("model=area%2Fa+%2B+b%26c")
                        && headers.get_all("x-region").iter().count() == 1
                        && headers.get("x-region").is_some_and(|v| v == "north")
                        && headers.get("x-mode").is_some_and(|v| v == "voice")
                        && headers.contains_key(http::header::AUTHORIZATION)
                        && !headers.contains_key(http::header::PROXY_AUTHORIZATION)
                },
            )
            .await;
        }
        let original: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM requests r JOIN realtime_sessions s ON r.id = s.request_id WHERE r.model = 'audio' AND s.model = 'audio'")
            .fetch_one(&gateway.db).await.unwrap();
        assert_eq!(original, 2);
    }
}

#[tokio::test]
async fn incompatible_handshake_rules_fail_before_admission() {
    let direct = listen().await;
    let mut body = rules("X-Region", "north", "voice");
    body.param_replace[0].field = "temperature".into();
    for invalid in [
        rules("Sec-WebSocket-Protocol", "voice", "voice"),
        rules("X-Mode", "a\nb", "voice"),
        body,
    ] {
        let gateway = Gateway::with_rules(
            direct.local_addr().unwrap(),
            true,
            true,
            invalid,
            Default::default(),
        )
        .await;
        for path in PATHS {
            assert!(matches!(gateway.open(path).await, Err(422)));
        }
        assert_eq!(gateway.counts().await, (0, 0, 0));
    }
}

#[tokio::test]
async fn both_realtime_routes_authorize_the_selected_provider_before_upgrade() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("realtime.db"))
        .await
        .unwrap();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut candidates = Vec::new();
    for name in ["first", "second"] {
        let provider = store
            .create_provider(
                NewProvider {
                    name: name.into(),
                    protocol: ProviderProtocol::OpenAI,
                    endpoint: format!("http://{}/v1", upstream.local_addr().unwrap()),
                    models: vec!["audio".into()],
                    plugin_id: None,
                    mode: "single".into(),
                    rewrite: Default::default(),
                },
                &uuid::Uuid::new_v4().to_string(),
                &[],
                &KeyStore::testing(),
            )
            .await
            .unwrap();
        candidates.push((provider.id, "audio".into()));
    }
    let (first, second) = (candidates[0].0, candidates[1].0);
    store
        .create_route(NewRoute {
            slug: "realtime".into(),
            name: "realtime".into(),
            description: String::new(),
            patterns: vec![],
            provider_id: first,
            model: "audio".into(),
            is_default: false,
            list_members: false,
            candidates,
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let client = store
        .create_client_key(UpsertClientKey {
            name: "listener".into(),
            models: vec!["realtime".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = app(AppState::for_testing(store.clone()).await);
    tokio::spawn(
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );

    let http = reqwest::Client::new();
    let upgrade = |path: &str, provider: Option<i64>| {
        let query = provider
            .map(|id| format!("?provider_id={id}"))
            .unwrap_or_default();
        let headers = format!("ws://{address}{path}{query}")
            .into_client_request()
            .unwrap()
            .into_parts()
            .0
            .headers;
        http.get(format!("http://{address}{path}{query}"))
            .headers(headers)
            .bearer_auth(&client.plaintext)
            .send()
    };
    let paths = ["/v1/realtime", "/v1/live"];
    for (allowed_groups, excluded_providers) in [
        (vec![], vec![first]),
        (vec!["team".into()], vec![]),
        (vec!["official".into()], vec![first]),
    ] {
        store
            .set_client_policy(
                client.id,
                &ClientPolicy {
                    allowed_groups,
                    excluded_providers,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        for path in paths {
            for provider in [None, Some(first)] {
                let response = upgrade(path, provider).await.unwrap();
                assert_eq!(response.status(), 403);
                assert_eq!(
                    response.json::<serde_json::Value>().await.unwrap()["error"]["message"],
                    "provider not allowed"
                );
            }
        }
    }
    // Neither a denied second choice nor a non-member can fall back to the first.
    store
        .set_client_policy(
            client.id,
            &ClientPolicy {
                allowed_groups: vec!["official".into()],
                excluded_providers: vec![second],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    for path in paths {
        assert_eq!(upgrade(path, Some(second)).await.unwrap().status(), 403);
        assert_eq!(upgrade(path, Some(-1)).await.unwrap().status(), 403);
    }
    // Keep the in-memory route while the policy's group lookup loses the provider.
    assert!(store.delete_provider(first).await.unwrap());
    for path in paths {
        let response = upgrade(path, None).await.unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["error"]["message"],
            "provider policy unavailable"
        );
    }
    assert!(store.requests().await.unwrap().is_empty());
    let upstream = upstream.into_std().unwrap();
    assert_eq!(
        upstream.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    store
        .set_client_policy(
            client.id,
            &ClientPolicy {
                allowed_groups: vec!["official".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    for path in paths {
        assert_eq!(upgrade(path, Some(second)).await.unwrap().status(), 101);
    }
}
