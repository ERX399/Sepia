use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    policy::ClientPolicy,
    server::{AppState, app},
};
use std::net::SocketAddr;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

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
