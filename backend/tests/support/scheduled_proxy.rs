use axum::{Router, routing::get};
use sepia_gateway::{proxy_refresh::refresh_scheduled_subscription, server::AppState};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, broadcast::error::TryRecvError};

pub fn plain_node(revision: u32) -> String {
    let mut node = url::Url::parse("http://127.0.0.1:8001").unwrap();
    node.set_username("example").unwrap();
    if revision != 0 {
        node.set_password(Some(&format!("row{revision}"))).unwrap();
    }
    node.to_string()
}

/// Shared by the proxy integration suite and the portable database contract.
pub async fn assert_scheduled_merges(state: &AppState) {
    let store = &state.store;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let pool = store.create_proxy_pool("Scheduled", 3, 60).await.unwrap();
    let body = Arc::new(Mutex::new(plain_node(1)));
    let response = body.clone();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (arrived, resume) = (started.clone(), release.clone());
    let router = Router::new()
        .route(
            "/",
            get(move || async move { response.lock().unwrap().clone() }),
        )
        .route(
            "/paused",
            get(move || async move {
                arrived.notify_one();
                resume.notified().await;
                plain_node(4)
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(axum::serve(listener, router).into_future());
    let sub = store
        .create_proxy_subscription(pool.id, &url, "raw", 3600, true)
        .await
        .unwrap();
    store
        .refresh_proxy_subscription(sub.id, &client, &state.keys, None)
        .await
        .unwrap();
    let initial = store.proxy_entries(pool.id).await.unwrap().remove(0);
    store
        .record_proxy_outcome(initial.id, false, 5, "offline", 3, 60)
        .await
        .unwrap();
    store
        .set_proxy_entry_enabled(pool.id, initial.id, false)
        .await
        .unwrap();

    let refresh = || refresh_scheduled_subscription(state, sub.id, &client);
    let check = async |input: String, expected: bool| {
        *body.lock().unwrap() = input;
        let mut events = state.events.subscribe();
        let before = store.config_version().await.unwrap();
        assert_eq!(refresh().await.unwrap(), expected);
        let entries = store.proxy_entries(pool.id).await.unwrap();
        let entry = entries.iter().find(|entry| entry.id == initial.id).unwrap();
        assert_eq!(entry.position, initial.position);
        assert!(!entry.enabled);
        assert_eq!(
            store.proxy_health(pool.id).await.unwrap()[&initial.id].consecutive_failures,
            1
        );
        let after = store.config_version().await.unwrap();
        if expected {
            assert!(after > before);
            assert_eq!(events.try_recv().unwrap(), ["providers", "routes"]);
        } else {
            assert_eq!(after, before);
        }
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        entry.has_secret
    };

    // Only the nonempty value changes. Re-encryption and statistics are silent.
    assert!(check(plain_node(2), true).await);
    for _ in 0..2 {
        assert!(check(plain_node(2), false).await);
    }
    check(format!("{}\nunsupported", plain_node(2)), false).await;
    let stats = store.proxy_subscription(pool.id, sub.id).await.unwrap();
    assert_eq!((stats.last_imported, stats.last_skipped), (1, 1));
    assert!(stats.last_error.is_empty());
    assert!(!check(plain_node(0), true).await);
    assert!(!check(plain_node(0), false).await);
    assert!(check(plain_node(2), true).await);

    let pair = |revision| format!("{}\nhttp://127.0.0.1:8002", plain_node(revision));
    check(pair(2), true).await;
    check(pair(3), true).await; // only the first of two nodes changed
    check(pair(3), false).await;
    check(plain_node(3), true).await; // only the second node disappeared

    *body.lock().unwrap() = plain_node(4);
    let mut events = state.events.subscribe();
    let before = store.config_version().await.unwrap();
    let (one, two) = tokio::join!(refresh(), refresh());
    assert_ne!(one.unwrap(), two.unwrap());
    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, initial.id);
    assert!(store.config_version().await.unwrap() > before);
    assert_eq!(events.try_recv().unwrap(), ["providers", "routes"]);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));

    // A different subscription commits to the same pool during our download.
    let fixed = store
        .add_proxy_entry(pool.id, "http", "127.0.0.1", 8003, "", None, &state.keys)
        .await
        .unwrap();
    let other = store
        .create_proxy_subscription(pool.id, &url, "raw", 3600, true)
        .await
        .unwrap();
    store
        .update_proxy_subscription(
            pool.id,
            sub.id,
            Some(&format!("{url}paused")),
            "raw",
            3600,
            true,
        )
        .await
        .unwrap();
    *body.lock().unwrap() = "http://127.0.0.1:8004".into();
    let before = store.config_version().await.unwrap();
    let (result, ()) = tokio::join!(refresh(), async {
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        store
            .refresh_proxy_subscription(other.id, &client, &state.keys, None)
            .await
            .unwrap();
        release.notify_one();
    });
    assert!(!result.unwrap());
    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(entries.len(), 3);
    assert!(entries.iter().any(|e| e.id == fixed.id));
    assert!(entries.iter().any(|e| e.subscription_id == Some(other.id)));
    assert_eq!(store.config_version().await.unwrap(), before);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    server.abort();
    store.delete_proxy_pool(pool.id).await.unwrap();
}
