use axum::{
    body::Body,
    http::{Method, Request},
};
use sepia_gateway::server::{AppState, app};
use serde_json::json;
use tokio::sync::broadcast::error::TryRecvError;
use tower::ServiceExt;

/// Exercise the same authenticated router and persistence checks on each backend.
pub async fn channel_group_action_names_publish_after_commit(
    state: &AppState,
    cookie: &str,
    provider_id: i64,
) {
    let router = app(state.clone());
    let store = &state.store;
    let check = async |method: Method, id: &str, name: &str, status: u16, stored: Option<&str>| {
        let mut events = state.events.subscribe();
        let before = store.config_version().await.unwrap();
        let collection = method == Method::POST || method == Method::GET;
        let mut path = String::from("/api/v1/groups");
        if !collection {
            path.push_str(&format!("/{id}?view=groups"));
        }
        let body = if method == Method::POST || method == Method::PUT {
            Body::from(json!({"id": id, "name": name}).to_string())
        } else {
            Body::empty()
        };
        let request = Request::builder()
            .method(method.clone())
            .uri(path)
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status, "{method} {id}");
        let groups = store.channel_groups().await.unwrap();
        let row = groups.iter().find(|group| group.id == id);
        assert_eq!(
            row.map(|group| group.name.as_str()),
            stored,
            "{method} {id}"
        );
        let after = store.config_version().await.unwrap();
        if status == 200 && method != Method::GET {
            assert_eq!(after, before + 1, "{method} {id}");
            assert_eq!(events.try_recv().unwrap(), ["groups"]);
        } else {
            assert_eq!(after, before, "{method} {id}");
        }
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    };

    let ids = [
        "test",
        "probe",
        "refresh",
        "fingerprint",
        "delete",
        "update",
        "create",
    ];
    for id in ids {
        check(Method::POST, id, id, 200, Some(id)).await;
    }
    check(Method::GET, "test", "", 200, Some("test")).await;
    check(Method::PUT, "test", "probe", 400, Some("test")).await;
    check(Method::PUT, "missing", "other", 404, None).await;
    check(Method::DELETE, "missing", "", 404, None).await;
    let groups = store.channel_groups().await.unwrap();
    let official = groups.iter().find(|group| group.id == "official").unwrap();
    for method in [Method::PUT, Method::DELETE] {
        check(method, "official", "other", 400, Some(&official.name)).await;
    }
    let original = store.provider(provider_id).await.unwrap().group_id;
    store.set_provider_group(provider_id, "test").await.unwrap();
    check(Method::DELETE, "test", "", 409, Some("test")).await;
    store
        .set_provider_group(provider_id, &original)
        .await
        .unwrap();

    for id in ids {
        let renamed = format!("Renamed {id}");
        check(Method::PUT, id, &renamed, 200, Some(&renamed)).await;
        check(Method::DELETE, id, "", 200, None).await;
    }
}
