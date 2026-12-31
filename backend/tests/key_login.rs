use sepia_gateway::{
    Store, UpsertClientKey,
    server::{AppState, TrustedProxies, app, app_with_trusted_proxies},
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::net::TcpListener;

/// An empty gateway with its HTTP interface up. The caller keeps the
/// directory: dropping it removes the database while the gateway runs.
async fn harness() -> (tempfile::TempDir, String, Store, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("key-login.db");
    let store = Store::connect(&database).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    (directory, format!("http://{address}"), store, database)
}

/// A second connection to the gateway's database, to seed rows directly.
async fn seed(database: &Path) -> sqlx::SqlitePool {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", database.display()))
        .await
        .unwrap()
}

fn key(name: &str, models: &[&str]) -> UpsertClientKey {
    UpsertClientKey {
        name: name.into(),
        models: models.iter().map(|model| (*model).to_string()).collect(),
        token_limit: 1_000_000,
        max_amount_micros: 2_000_000,
        rpm: 60,
        tpm: 10_000,
        expires_at: Some("2999-01-01T00:00:00+00:00".into()),
        secret: None,
    }
}

/// A sign-in whose client address the proxy forwards (`X-Forwarded-For`).
async fn sign_in_forwarded(base: &str, token: &str, client: &str) -> (reqwest::StatusCode, Value) {
    let response = reqwest::Client::new()
        .get(format!("{base}/api/v1/auth/key"))
        .header("authorization", format!("Bearer {token}"))
        .header("x-forwarded-for", client)
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

async fn sign_in(base: &str, token: &str) -> (reqwest::StatusCode, Value) {
    let response = reqwest::Client::new()
        .get(format!("{base}/api/v1/auth/key"))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

#[tokio::test]
async fn a_client_key_signs_in_without_a_console_session_and_sees_its_own_usage() {
    let (_directory, base, store, database) = harness().await;
    let pool = seed(&database).await;
    let mine = store
        .create_client_key_with_mcp(key("team key", &["route-a", "vendor/model-x"]), None, None)
        .await
        .unwrap();
    let other = store
        .create_client_key_with_mcp(key("other key", &["*"]), None, None)
        .await
        .unwrap();
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string();
    for (id, key_id, status, input, output, cost) in [
        ("k-1", mine.id, "success", 100, 40, 250),
        ("k-2", mine.id, "success", 200, 10, 125),
        ("k-3", mine.id, "failed", 50, 0, 0),
        ("k-4", mine.id, "cancelled", 7, 0, 0),
        ("k-5", other.id, "success", 999, 999, 999),
    ] {
        sqlx::query(
            "INSERT INTO requests (id, client_key_id, protocol, model, status, input_tokens, output_tokens, cost_micros, created_at) VALUES (?, ?, 'openai', 'route-a', ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(key_id)
        .bind(status)
        .bind(input)
        .bind(output)
        .bind(cost)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
    }
    let day = chrono::Utc::now().format("%Y%m%d").to_string();
    let minute = chrono::Utc::now().format("%Y%m%d%H%M").to_string();
    for (period, requests, tokens, amount) in [
        (minute.as_str(), 3, 400, 0),
        (day.as_str(), 5, 900, 250_000),
        ("20261201", 2, 100, 0),
    ] {
        sqlx::query(
            "INSERT INTO quota_usage (client_key_id, period, requests, tokens, amount_micros) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(mine.id)
        .bind(period)
        .bind(requests)
        .bind(tokens)
        .bind(amount)
        .execute(&pool)
        .await
        .unwrap();
    }

    let (status, panel) = sign_in(&base, &mine.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{panel}");
    assert_eq!(
        panel,
        json!({
            "key": {
                "id": mine.id,
                "name": "team key",
                // The gateway stores the expiry in its own RFC 3339 shape.
                "expires_at": "2999-01-01T00:00:00.000Z",
                "models": ["route-a", "vendor/model-x"],
                "token_limit": 1_000_000,
                "max_amount_micros": 2_000_000,
                "rpm": 60,
                "tpm": 10_000,
            },
            // Cancelled requests are not part of a key's usage, like every
            // other key grouping.
            "usage": {
                "requests": 3,
                "successful": 2,
                "input_tokens": 350,
                "output_tokens": 50,
                "cost_micros": 375,
                "avg_first_byte_ms": null,
                "last_active": now,
                // 0: the gateway keeps its request history forever.
                "retention_days": 0,
            },
            "quota": {
                "token_limit_used": 1_400,
                "amount_used_today_micros": 250_000,
                "rpm_used": 3,
                "tpm_used": 400,
            },
        })
    );
    assert!(!panel.to_string().contains("other key"));
    assert!(!panel.to_string().contains(&mine.plaintext));

    // The other key answers with its own figures.
    let (status, panel) = sign_in(&base, &other.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{panel}");
    assert_eq!(panel["key"]["name"], "other key");
    assert_eq!(panel["key"]["models"], json!(["*"]));
    assert_eq!(panel["usage"]["requests"], 1);
    assert_eq!(panel["quota"]["token_limit_used"], 0);
}

#[tokio::test]
async fn unknown_disabled_and_expired_keys_are_rejected_alike_and_the_ip_whitelist_applies() {
    let (_directory, base, store, database) = harness().await;
    let pool = seed(&database).await;
    let disabled = store
        .create_client_key_with_mcp(key("disabled", &["m"]), None, None)
        .await
        .unwrap();
    // An expiry has to lie in the future when a key is created; it passes
    // afterwards, as for any key that outlives its expiry.
    let expired = store
        .create_client_key_with_mcp(key("expired", &["m"]), None, None)
        .await
        .unwrap();
    let whitelisted = store
        .create_client_key_with_mcp(key("whitelisted", &["m"]), None, None)
        .await
        .unwrap();
    sqlx::query("UPDATE client_keys SET enabled = 0 WHERE id = ?")
        .bind(disabled.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE client_keys SET expires_at = '2000-01-01T00:00:00+00:00' WHERE id = ?")
        .bind(expired.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO client_key_policies (client_key_id, ip_whitelist) VALUES (?, ?)")
        .bind(whitelisted.id)
        .bind(r#"["203.0.113.5"]"#)
        .execute(&pool)
        .await
        .unwrap();

    // An unknown, a disabled and an expired key are not told apart — nor is
    // the valid key used from an address outside its whitelist.
    for token in [
        "sk-unknown".to_string(),
        disabled.plaintext.clone(),
        expired.plaintext.clone(),
        whitelisted.plaintext,
    ] {
        let (status, body) = sign_in(&base, &token).await;
        assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(
            body,
            json!({"error":{"message":"invalid API key","code":"invalid_key"}})
        );
    }

    // A request without a key did not try to sign in.
    let response = reqwest::Client::new()
        .get(format!("{base}/api/v1/auth/key"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn behind_a_trusted_proxy_the_whitelist_sees_the_forwarded_client_address() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("key-login-proxy.db");
    let store = Store::connect(&database).await.unwrap();
    let mut state = AppState::for_testing(store.clone()).await;
    state.trusted_proxy = true;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(
        axum::serve(
            listener,
            app_with_trusted_proxies(state, TrustedProxies::new(&["127.0.0.1"], false).unwrap())
                .into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    let pool = seed(&database).await;
    let whitelisted = store
        .create_client_key_with_mcp(key("whitelisted", &["m"]), None, None)
        .await
        .unwrap();
    sqlx::query("INSERT INTO client_key_policies (client_key_id, ip_whitelist) VALUES (?, ?)")
        .bind(whitelisted.id)
        .bind(r#"["203.0.113.5"]"#)
        .execute(&pool)
        .await
        .unwrap();
    let sign_in_from =
        |client: &'static str| sign_in_forwarded(&base, &whitelisted.plaintext, client);
    // The proxy's own address is nowhere near the whitelist; the address it
    // forwards for is what the whitelist judges, as for an inference call.
    let (status, panel) = sign_in_from("203.0.113.5").await;
    assert_eq!(status, reqwest::StatusCode::OK, "{panel}");
    let (status, body) = sign_in_from("198.51.100.9").await;
    // Refused as an unknown key is: the answer does not say the key exists.
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"]["code"], "invalid_key");
}

#[tokio::test]
async fn the_panel_names_the_retention_window_its_figures_cover() {
    let (_directory, base, store, _database) = harness().await;
    store
        .set_setting("body_retention_days", &json!(30))
        .await
        .unwrap();
    let valid = store
        .create_client_key_with_mcp(key("valid", &["m"]), None, None)
        .await
        .unwrap();
    let (status, panel) = sign_in(&base, &valid.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{panel}");
    // The usage figures come from the retained request history.
    assert_eq!(panel["usage"]["retention_days"], 30);
}

#[tokio::test]
async fn failed_sign_ins_are_limited_per_address_and_a_success_does_not_clear_them() {
    let (_directory, base, store, _database) = harness().await;
    let valid = store
        .create_client_key_with_mcp(key("valid", &["m"]), None, None)
        .await
        .unwrap();
    // The limit is the administrator's setting; five when nothing is stored.
    for attempt in 1..=4 {
        let (status, _) = sign_in(&base, "sk-wrong").await;
        assert_eq!(
            status,
            reqwest::StatusCode::UNAUTHORIZED,
            "attempt {attempt}"
        );
    }
    // A valid key still signs in, and its success leaves the address's
    // failures where they are: one more wrong key reaches the limit.
    assert_eq!(
        sign_in(&base, &valid.plaintext).await.0,
        reqwest::StatusCode::OK
    );
    assert_eq!(
        sign_in(&base, "sk-wrong").await.0,
        reqwest::StatusCode::UNAUTHORIZED
    );
    // A blocked address is refused before its key is judged, even for a
    // valid key, and the refusal names its reason.
    let (status, body) = sign_in(&base, &valid.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(
        body,
        json!({"error":{"message":"too many key login attempts","code":"key_login_blocked"}})
    );
}

#[tokio::test]
async fn the_limit_is_the_administrator_s_setting_and_is_validated() {
    let (_directory, base, store, _database) = harness().await;
    let valid = store
        .create_client_key_with_mcp(key("valid", &["m"]), None, None)
        .await
        .unwrap();
    store
        .set_setting("key_login_max_failed", &json!(2))
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            sign_in(&base, "sk-wrong").await.0,
            reqwest::StatusCode::UNAUTHORIZED
        );
    }
    let (status, body) = sign_in(&base, &valid.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "key_login_blocked");

    // The limit is validated where every workspace setting is.
    for rejected in [json!(0), json!(101), json!("many")] {
        assert!(
            store
                .set_setting("key_login_max_failed", &rejected)
                .await
                .is_err()
        );
    }
    // A raised limit admits the address again without waiting for its
    // failures to age out.
    store
        .set_setting("key_login_max_failed", &json!(100))
        .await
        .unwrap();
    assert_eq!(
        sign_in(&base, &valid.plaintext).await.0,
        reqwest::StatusCode::OK
    );
}

#[tokio::test]
async fn the_key_panel_grants_no_console_access() {
    let (_directory, base, store, _database) = harness().await;
    let valid = store
        .create_client_key_with_mcp(key("valid", &["*"]), None, None)
        .await
        .unwrap();
    assert_eq!(
        sign_in(&base, &valid.plaintext).await.0,
        reqwest::StatusCode::OK
    );
    // The key is an inference credential: the management API still wants a
    // console session.
    for path in ["/api/v1/keys", "/api/v1/settings", "/api/v1/requests"] {
        let response = reqwest::Client::new()
            .get(format!("{base}{path}"))
            .header("authorization", format!("Bearer {}", valid.plaintext))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path}"
        );
    }
}

#[tokio::test]
async fn untrusted_forwarded_addresses_share_one_login_limit() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("limits.db"))
        .await
        .unwrap();
    let mut state = AppState::for_testing(store).await;
    state.trusted_proxy = true;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = app_with_trusted_proxies(
        state,
        TrustedProxies::new(&["192.0.2.0/24"], false).unwrap(),
    );
    tokio::spawn(
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    let unknown = uuid::Uuid::new_v4().to_string();
    for i in 1..=6 {
        let (status, _) = sign_in_forwarded(&base, &unknown, &format!("198.51.100.{i}")).await;
        assert_eq!(status, if i <= 5 { 401 } else { 429 });
    }
}
