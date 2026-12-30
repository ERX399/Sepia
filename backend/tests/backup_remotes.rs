//! Remote copy destinations beyond S3: a WebDAV folder, a local directory,
//! several destinations side by side, and SFTP against an in-process SSH
//! server whose host key is the tracked test key.
use axum::{
    Router,
    body::Bytes,
    extract::{Path as WebPath, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::put,
};
use base64::Engine;
use russh::keys::{HashAlg, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
#[path = "support/sftp_fixture.rs"]
mod sftp_fixture;
use sepia_gateway::{
    KeyStore, Store,
    backup::{self, BackupConfig},
    server::{AppState, app},
    store::UserRole,
};
use serde_json::{Value, json};
use sftp_fixture::{MemorySftp, SftpStore};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
#[path = "support/private_tempdir.rs"]
mod private_tempdir;
use private_tempdir::private_tempdir;
use tokio::{
    net::TcpListener,
    sync::{Mutex, watch},
};

const ADMIN_PASSWORD: &str = "correct horse battery";
const RECOVERY_PHRASE: &str = "recovery phrase for the gateway archive";
/// A throwaway ed25519 key: the SSH server's host key and, in the key-login
/// test, the user's private key.
const HOST_KEY: &str = include_str!("fixtures/sftp-test-host-key");

async fn test_app(directory: &Path) -> (AppState, String) {
    let store = Store::connect(&directory.join("sepia.db")).await.unwrap();
    store.verify_keystore(&KeyStore::testing()).await.unwrap();
    store
        .bootstrap("admin", ADMIN_PASSWORD, "backup-test", "backup-test")
        .await
        .unwrap();
    store
        .create_user("viewer", ADMIN_PASSWORD, UserRole::Viewer)
        .await
        .unwrap();
    let mut state = AppState::for_testing(store).await;
    state.data_directory = directory.to_path_buf();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    (state, format!("http://{address}"))
}

async fn login(base: &str, username: &str) -> String {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"username": username, "password": ADMIN_PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "login failed for {username}");
    response
        .headers()
        .get("set-cookie")
        .expect("a session cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

async fn enable_backups(client: &reqwest::Client, base: &str, admin: &str) {
    let response = client
        .post(format!("{base}/api/v1/backups/recovery"))
        .header("cookie", admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
}

/// Starts one backup and follows its creation job to the end (at most 10 s):
/// the create request answers at once with the job and the archive is written
/// in the background, so a slow destination never holds the request. Returns
/// the record as the listing carries it once the job ended, which with
/// destinations enabled is one whose remote uploads are still running.
async fn start_backup(client: &reqwest::Client, base: &str, admin: &str) -> Value {
    let response = client
        .post(format!("{base}/api/v1/backups"))
        .header("cookie", admin)
        .json(&json!({"include_bodies": false}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let started: Value = response.json().await.unwrap();
    assert_eq!(
        status, 202,
        "the create request answers with its job: {started}"
    );
    let started_at = started["create"]["started_at"]
        .as_str()
        .expect("the job carries its start")
        .to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let listing: Value = client
            .get(format!("{base}/api/v1/backups"))
            .header("cookie", admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let creating = listing["creations"]
            .as_array()
            .and_then(|jobs| {
                jobs.iter()
                    .find(|job| job["started_at"] == json!(started_at))
            })
            .cloned()
            .unwrap_or(Value::Null);
        if creating["started_at"] == json!(started_at)
            && matches!(creating["phase"].as_str(), Some("done") | Some("failed"))
        {
            assert_eq!(
                creating["phase"],
                json!("done"),
                "the backup was not created: {creating}"
            );
            let id = creating["record_id"].as_str().unwrap();
            return listing["backups"]
                .as_array()
                .unwrap()
                .iter()
                .find(|record| record["id"] == id)
                .cloned()
                .expect("the listing carries the created record");
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the backup was not created in time: {creating}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn listed_backup(client: &reqwest::Client, base: &str, admin: &str, id: &str) -> Value {
    let status: Value = client
        .get(format!("{base}/api/v1/backups"))
        .header("cookie", admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    status["backups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["id"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

/// Waits (at most 10 s) for the check of `id` to end and returns the `check`
/// the listing carries for it; a check the listing shows running until the
/// deadline fails the caller's assertion on its phase.
async fn settled_check(client: &reqwest::Client, base: &str, admin: &str, id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let check = listed_backup(client, base, admin, id).await["check"].clone();
        if matches!(
            check["phase"].as_str(),
            Some("done") | Some("failed") | Some("cancelled")
        ) || tokio::time::Instant::now() > deadline
        {
            return check;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Polls the listed record until `ready` holds on it (at most 10 s) and
/// returns that record; the last one seen otherwise.
async fn wait_for_backup(
    client: &reqwest::Client,
    base: &str,
    admin: &str,
    id: &str,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut record = listed_backup(client, base, admin, id).await;
    while !ready(&record) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        record = listed_backup(client, base, admin, id).await;
    }
    record
}

/// Creates one backup and returns its record once its remote copies have
/// finished: the create request answers as soon as the archive exists, so
/// the listed record is what carries the outcome of the uploads.
async fn create_backup(client: &reqwest::Client, base: &str, admin: &str) -> Value {
    let started = start_backup(client, base, admin).await;
    let id = started["id"].as_str().unwrap();
    wait_for_backup(client, base, admin, id, |record| {
        record["remote"] != "pending"
    })
    .await
}

/// Adds an enabled destination, returning its id or the refusal.
async fn add_destination(
    client: &reqwest::Client,
    base: &str,
    admin: &str,
    name: &str,
    target: Value,
) -> Result<String, (StatusCode, Value)> {
    let response = client
        .post(format!("{base}/api/v1/backups/remotes"))
        .header("cookie", admin)
        .json(&json!({"name": name, "enabled": true, "target": target}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    match status {
        StatusCode::CREATED => Ok(body["id"].as_str().unwrap().to_string()),
        _ => Err((status, body)),
    }
}

async fn add_local(
    client: &reqwest::Client,
    base: &str,
    admin: &str,
    name: &str,
    directory: &Path,
) -> String {
    add_destination(
        client,
        base,
        admin,
        name,
        json!({"kind": "local", "directory": directory}),
    )
    .await
    .expect("a local destination in an existing folder is accepted")
}

async fn set_enabled(client: &reqwest::Client, base: &str, admin: &str, id: &str, enabled: bool) {
    let response = client
        .post(format!("{base}/api/v1/backups/remotes/{id}/enabled"))
        .header("cookie", admin)
        .json(&json!({"enabled": enabled}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204, "toggling {id}");
}

async fn check_local_retention(scheduled: bool, config: BackupConfig) {
    let directory = private_tempdir();
    let path = directory.path();
    let (state, base) = test_app(path).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    enable_backups(&client, &base, &admin).await;
    backup::save_config(path, &config).unwrap();
    let copies = private_tempdir();
    if scheduled {
        let id = add_local(&client, &base, &admin, "NAS", copies.path()).await;
        set_enabled(&client, &base, &admin, &id, false).await;
    }

    let oldest = start_backup(&client, &base, &admin).await;
    let middle = start_backup(&client, &base, &admin).await;
    let newest = if scheduled {
        serde_json::to_value(backup::create_scheduled_backup(&state).await.unwrap()).unwrap()
    } else {
        start_backup(&client, &base, &admin).await
    };
    assert_eq!(newest["remote"], "not_configured");
    let records = backup::list(path);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].id, newest["id"]);
    assert_eq!(records[1].id, middle["id"]);
    for (record, kept) in [(&oldest, false), (&middle, true), (&newest, true)] {
        let id = record["id"].as_str().unwrap();
        for extension in ["sepia", "json"] {
            let file = path.join("backups").join(format!("{id}.{extension}"));
            assert_eq!(file.is_file(), kept, "{}", file.display());
        }
    }
}

fn keep_only_newest_two() -> BackupConfig {
    BackupConfig {
        keep_daily: 0,
        keep_weekly: 0,
        keep_monthly: 0,
        ..Default::default()
    }
}

#[tokio::test]
async fn manual_backup_applies_retention_without_destinations() {
    check_local_retention(false, keep_only_newest_two()).await;
}

#[tokio::test]
async fn scheduled_backup_applies_retention_with_a_disabled_destination() {
    let config = BackupConfig {
        enabled: true,
        ..keep_only_newest_two()
    };
    check_local_retention(true, config).await;
}

#[tokio::test]
async fn manual_backup_applies_retention_size_cap_without_destinations() {
    // The default daily window would otherwise keep all three archives.
    let config = BackupConfig {
        max_bytes: 1024 * 1024,
        ..Default::default()
    };
    check_local_retention(false, config).await;
}

// ---------------------------------------------------------------------------
// WebDAV: Basic auth, PUT/GET on a folder the first MKCOL creates
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Dav {
    root: PathBuf,
    /// Whether the folder exists; the first MKCOL creates it.
    directory_created: Arc<AtomicBool>,
    /// When set, every PUT answers 500: an upstream that is up but broken.
    failing: Arc<AtomicBool>,
    /// When set, every PUT waits until the channel opens before answering.
    held: Option<watch::Receiver<bool>>,
}

fn authorized(headers: &HeaderMap) -> bool {
    let expected = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("dav-user:dav-pass")
    );
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        == Some(expected.as_str())
}

async fn put_object(
    State(dav): State<Dav>,
    WebPath(key): WebPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED;
    }
    if !dav.directory_created.load(Ordering::SeqCst) {
        return StatusCode::NOT_FOUND;
    }
    if dav.failing.load(Ordering::SeqCst) {
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    if let Some(held) = &dav.held {
        let mut open = held.clone();
        open.wait_for(|open| *open).await.unwrap();
    }
    let object = dav.root.join(&key);
    std::fs::create_dir_all(object.parent().unwrap()).unwrap();
    std::fs::write(object, &body).unwrap();
    StatusCode::CREATED
}

async fn get_object(
    State(dav): State<Dav>,
    WebPath(key): WebPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match std::fs::read(dav.root.join(&key)) {
        Ok(bytes) => (
            [(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
            bytes,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `MKCOL` has no method-router constant, so it is the route's fallback.
async fn make_collection(State(dav): State<Dav>, request: Request) -> StatusCode {
    if request.method().as_str() != "MKCOL" {
        return StatusCode::METHOD_NOT_ALLOWED;
    }
    if !authorized(request.headers()) {
        return StatusCode::UNAUTHORIZED;
    }
    dav.directory_created.store(true, Ordering::SeqCst);
    StatusCode::CREATED
}

fn webdav_router(state: Dav) -> Router {
    Router::new()
        .route(
            "/dav/{*key}",
            put(put_object).get(get_object).fallback(make_collection),
        )
        .with_state(state)
}

async fn mock_webdav(root: PathBuf) -> (String, Arc<AtomicBool>, Arc<AtomicBool>) {
    let directory_created = Arc::new(AtomicBool::new(false));
    let failing = Arc::new(AtomicBool::new(false));
    let router = webdav_router(Dav {
        root,
        directory_created: directory_created.clone(),
        failing: failing.clone(),
        held: None,
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router).into_future());
    (format!("http://{address}"), directory_created, failing)
}

/// A WebDAV server whose folder exists and whose PUTs are held until the
/// returned sender is set to `true`.
async fn held_webdav(root: PathBuf) -> (String, watch::Sender<bool>) {
    let (release, held) = tokio::sync::watch::channel(false);
    let router = webdav_router(Dav {
        root,
        directory_created: Arc::new(AtomicBool::new(true)),
        failing: Arc::new(AtomicBool::new(false)),
        held: Some(held),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router).into_future());
    (format!("http://{address}"), release)
}

#[tokio::test]
async fn create_returns_before_a_slow_destination_finishes_and_status_reports_progress() {
    let directory = private_tempdir();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    let store = directory.path().join("webdav");
    std::fs::create_dir_all(&store).unwrap();
    let (dav, release) = held_webdav(store.clone()).await;
    add_destination(
        &client,
        &base,
        &admin,
        "WebDAV",
        json!({"kind": "webdav", "url": format!("{dav}/dav/sepia/"), "username": "dav-user", "password": "dav-pass"}),
    )
    .await
    .expect("the destination is stored");
    enable_backups(&client, &base, &admin).await;

    // The destination holds its PUT: the create request must still answer
    // once the archive exists, with the uploads still running.
    let created =
        tokio::time::timeout(Duration::from_secs(5), start_backup(&client, &base, &admin))
            .await
            .expect("the create request must not wait for the destination")
            .clone();
    assert_eq!(created["remote"], "pending");
    assert_eq!(created["remotes"][0]["remote"], "pending");
    let backup_id = created["id"].as_str().unwrap().to_string();
    let bytes = created["bytes"].as_u64().unwrap();
    assert!(bytes > 0);

    let pending = listed_backup(&client, &base, &admin, &backup_id).await;
    assert_eq!(pending["remote"], "pending");
    assert_eq!(pending["remotes"][0]["remote"], "pending");
    let sent = pending["remotes"][0]["sent_bytes"]
        .as_u64()
        .expect("sent_bytes is an integer");
    assert!(sent <= bytes, "{sent} bytes sent of a {bytes}-byte archive");

    // The archive is still being copied: deleting it now would leave the
    // record pointing at a missing file.
    let refused = client
        .delete(format!("{base}/api/v1/backups/{backup_id}"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 409);
    assert!(
        refused
            .text()
            .await
            .unwrap()
            .contains("remote copy in progress")
    );

    // The copies keep the maintenance operation until the last destination
    // has answered: an update is refused for that reason, by name.
    let refused = client
        .post(format!("{base}/api/v1/update"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 409);
    assert!(
        refused
            .text()
            .await
            .unwrap()
            .contains("remote copies are still in progress"),
        "the refusal names what holds the operation"
    );

    // The whole archive is read for sending while the destination still
    // holds its answer, and the status reports that live.
    let held = wait_for_backup(&client, &base, &admin, &backup_id, |record| {
        record["remotes"][0]["sent_bytes"].as_u64() == Some(bytes)
    })
    .await;
    assert_eq!(
        held["remote"], "pending",
        "the destination has not answered yet"
    );

    release.send(true).unwrap();
    let finished = wait_for_backup(&client, &base, &admin, &backup_id, |record| {
        record["remote"] != "pending"
    })
    .await;
    assert_eq!(finished["remote"], "uploaded", "{}", finished["error"]);
    assert_eq!(finished["remotes"][0]["remote"], "uploaded");
    assert_eq!(
        std::fs::read(store.join("sepia").join(format!("{backup_id}.sepia"))).unwrap(),
        std::fs::read(
            directory
                .path()
                .join("backups")
                .join(format!("{backup_id}.sepia"))
        )
        .unwrap()
    );
}

#[tokio::test]
async fn a_copy_outcome_the_record_cannot_take_is_shown_with_the_reason_until_restart() {
    let directory = private_tempdir();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    let store = directory.path().join("webdav");
    std::fs::create_dir_all(&store).unwrap();
    let (dav, release) = held_webdav(store.clone()).await;
    add_destination(
        &client,
        &base,
        &admin,
        "WebDAV",
        json!({"kind": "webdav", "url": format!("{dav}/dav/sepia/"), "username": "dav-user", "password": "dav-pass"}),
    )
    .await
    .expect("the destination is stored");
    enable_backups(&client, &base, &admin).await;

    let created =
        tokio::time::timeout(Duration::from_secs(5), start_backup(&client, &base, &admin))
            .await
            .expect("the create request must not wait for the destination")
            .clone();
    let backup_id = created["id"].as_str().unwrap().to_string();
    let bytes = created["bytes"].as_u64().unwrap();
    // The destination holds its PUT until the record has been made
    // unwritable: a directory stands where the record file was, so every
    // later write of the outcome fails.
    wait_for_backup(&client, &base, &admin, &backup_id, |record| {
        record["remotes"][0]["sent_bytes"].as_u64() == Some(bytes)
    })
    .await;
    let record_path = directory
        .path()
        .join("backups")
        .join(format!("{backup_id}.json"));
    std::fs::remove_file(&record_path).unwrap();
    std::fs::create_dir(&record_path).unwrap();

    release.send(true).unwrap();
    // The copy itself lands; the listing shows the outcome the process saw
    // and why the record does not carry it, instead of a copy still pending.
    let finished = wait_for_backup(&client, &base, &admin, &backup_id, |record| {
        !record["unsaved"].as_str().unwrap_or_default().is_empty()
    })
    .await;
    assert_eq!(finished["remote"], "uploaded", "{finished}");
    assert_eq!(finished["remotes"][0]["remote"], "uploaded", "{finished}");
    assert_eq!(
        std::fs::read(store.join("sepia").join(format!("{backup_id}.sepia"))).unwrap(),
        std::fs::read(
            directory
                .path()
                .join("backups")
                .join(format!("{backup_id}.sepia"))
        )
        .unwrap()
    );
}

#[tokio::test]
async fn webdav_destination_uploads_fetches_back_and_creates_its_folder() {
    let directory = private_tempdir();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    let store = directory.path().join("webdav");
    std::fs::create_dir_all(&store).unwrap();
    let (dav, folder_created, _failing) = mock_webdav(store.clone()).await;
    let target = |password: &str| json!({"kind": "webdav", "url": format!("{dav}/dav/sepia/"), "username": "dav-user", "password": password});

    // Credentials the server refuses are reported as an authentication
    // failure, once: a refused login is never retried.
    let wrong = add_destination(&client, &base, &admin, "WebDAV", target("dav-wrong"))
        .await
        .expect("the destination itself is stored");
    enable_backups(&client, &base, &admin).await;
    let refused = create_backup(&client, &base, &admin).await;
    assert_eq!(refused["remote"], "failed", "{}", refused["error"]);
    assert_eq!(refused["remotes"][0]["id"], wrong.as_str());
    assert_eq!(refused["remotes"][0]["remote"], "failed");
    assert_eq!(refused["remotes"][0]["code"], "auth_failed");
    assert_eq!(refused["remotes"][0]["error"], "WebDAV returned HTTP 401");
    assert_eq!(refused["remotes"][0]["attempts"], 1);

    // The real credentials, and a folder that does not exist yet: the first
    // copy creates it.
    let removed = client
        .delete(format!("{base}/api/v1/backups/remotes/{wrong}"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 204);
    let id = add_destination(&client, &base, &admin, "WebDAV", target("dav-pass"))
        .await
        .expect("the destination is stored");
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "uploaded", "{}", created["error"]);
    assert_eq!(created["remotes"][0]["id"], id.as_str());
    let backup_id = created["id"].as_str().unwrap();
    let archive = directory
        .path()
        .join("backups")
        .join(format!("{backup_id}.sepia"));
    let local = std::fs::read(&archive).unwrap();
    let remote = std::fs::read(store.join("sepia").join(format!("{backup_id}.sepia"))).unwrap();
    assert_eq!(local, remote);
    assert!(folder_created.load(Ordering::SeqCst));

    // A backup that only exists on the destination is fetched back and
    // restore-checked from that copy.
    std::fs::remove_file(&archive).unwrap();
    let started = client
        .post(format!("{base}/api/v1/backups/{backup_id}/restore-check"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), 202);
    let checked = settled_check(&client, &base, &admin, backup_id).await;
    assert_eq!(checked["phase"], "done", "{checked}");
    assert_eq!(std::fs::read(&archive).unwrap(), remote);
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn restored_local_destinations_cannot_copy_into_the_archive_directory() {
    use sepia_gateway::backup::{self, ArchiveSettings, RemoteSaveError};
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
    };

    let old = private_tempdir();
    let data = private_tempdir();
    let (state, base) = test_app(data.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    enable_backups(&client, &base, &admin).await;
    let backups = data.path().join("backups");
    let nested = backups.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let alias = data.path().join("alias");
    symlink(&nested, &alias).unwrap();
    for (name, directory) in [("same", &backups), ("nested", &alias)] {
        let input = serde_json::from_value(json!({
            "name": name, "target": {"kind": "local", "directory": directory}
        }))
        .unwrap();
        backup::create_remote(old.path(), &state.keys, &input).unwrap();
        assert!(matches!(
            backup::create_remote(data.path(), &state.keys, &input),
            Err(RemoteSaveError::Rejected(error)) if error.code == "local_inside_backups"
        ));
    }
    let settings = ArchiveSettings {
        remote: Some(fs::read(old.path().join("backup-remote.json")).unwrap()),
        ..Default::default()
    };
    backup::apply_restore_settings(data.path(), &settings).unwrap();
    let record = backup::create_backup(&state, true).await.unwrap();
    assert_eq!(record.remote, "pending");
    // Hold the original inode open before yielding to the upload task.
    let archive = backups.join(format!("{}.sepia", record.id));
    let original = fs::File::open(&archive).unwrap();
    let before = original.metadata().unwrap();
    let done = wait_for_backup(&client, &base, &admin, &record.id, |r| {
        r["remote"] != "pending"
    })
    .await;
    let after = fs::metadata(&archive).unwrap();
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert_eq!(done["remote"], "failed");
    let copies = done["remotes"].as_array().unwrap();
    assert_eq!(copies.len(), 2);
    for copy in copies {
        assert_eq!(copy["remote"], "failed");
        assert_eq!(copy["code"], "local_unavailable");
        assert!(
            copy["error"]
                .as_str()
                .unwrap()
                .contains("outside the backup directory")
        );
    }
    assert_eq!(fs::read_dir(nested).unwrap().count(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn verification_preserves_an_upload_completed_while_checking() {
    use sepia_gateway::backup;

    let data = private_tempdir();
    let copies = private_tempdir();
    let (state, base) = test_app(data.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    add_local(&client, &base, &admin, "NAS", copies.path()).await;
    enable_backups(&client, &base, &admin).await;

    let record = backup::create_backup(&state, true).await.unwrap();
    let read = || {
        backup::list(data.path())
            .into_iter()
            .find(|r| r.id == record.id)
            .unwrap()
    };
    let pending = read();
    assert_eq!(pending.remote, "pending");
    assert_eq!(pending.remotes[0].attempts, 0);
    // Poll past the initial lookup before yielding to the upload task.
    let mut check = std::pin::pin!(backup::verify_archive(
        data.path(),
        &record.id,
        RECOVERY_PHRASE
    ));
    assert!(futures_util::poll!(check.as_mut()).is_pending());
    let done = wait_for_backup(&client, &base, &admin, &record.id, |r| {
        r["remote"] != "pending"
    })
    .await;
    assert_eq!(done["remote"], "uploaded");
    assert_eq!(done["remotes"][0]["remote"], "uploaded");
    assert_eq!(done["remotes"][0]["attempts"], 1);

    let verified = check.await.unwrap();
    for result in [read(), verified] {
        assert!(result.verified);
        assert_eq!(result.remote, "uploaded");
        assert_eq!(result.remotes[0].remote, "uploaded");
        assert_eq!(result.remotes[0].attempts, 1);
    }
}

#[tokio::test]
async fn local_destination_copies_into_an_existing_folder_only() {
    let directory = private_tempdir();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    let copies = directory.path().join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    std::fs::create_dir_all(directory.path().join("backups").join("nested")).unwrap();

    let refusal = |target: Value| {
        let client = client.clone();
        let base = base.clone();
        let admin = admin.clone();
        async move {
            let response = client
                .post(format!("{base}/api/v1/backups/remotes"))
                .header("cookie", &admin)
                .json(&json!({"name": "Folder", "target": target}))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let body: Value = response.json().await.unwrap();
            (
                status,
                body["error"]["code"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        }
    };
    for (target, code) in [
        (
            json!({"kind": "local", "directory": directory.path().join("missing")}),
            "local_missing",
        ),
        (
            json!({"kind": "local", "directory": "relative/folder"}),
            "local_invalid",
        ),
        (
            json!({"kind": "local", "directory": directory.path().join("backups")}),
            "local_inside_backups",
        ),
        (
            json!({"kind": "local", "directory": directory.path().join("backups").join("nested")}),
            "local_inside_backups",
        ),
    ] {
        assert_eq!(
            refusal(target).await,
            (StatusCode::BAD_REQUEST, code.to_string())
        );
    }

    let id = add_local(&client, &base, &admin, "NAS", &copies).await;
    enable_backups(&client, &base, &admin).await;
    let created = create_backup(&client, &base, &admin).await;
    let backup_id = created["id"].as_str().unwrap();
    assert_eq!(created["remote"], "uploaded", "{}", created["error"]);
    assert_eq!(created["remotes"][0]["remote"], "uploaded");
    let archive = std::fs::read(
        directory
            .path()
            .join("backups")
            .join(format!("{backup_id}.sepia")),
    )
    .unwrap();
    assert_eq!(
        std::fs::read(copies.join(format!("{backup_id}.sepia"))).unwrap(),
        archive
    );
    // Nothing a finished copy left behind.
    assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 1);

    // Disabling the destination stops the copy; the list still shows it.
    set_enabled(&client, &base, &admin, &id, false).await;
    let status: Value = client
        .get(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["remotes"].as_array().unwrap().len(), 1);
    assert_eq!(status["remotes"][0]["enabled"], false);
    assert_eq!(
        status["remotes"][0]["target"]["directory"],
        copies.to_str().unwrap()
    );
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "not_configured");
    assert_eq!(created["remotes"].as_array().unwrap().len(), 0);
    assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 1);
    // Enabling it again resumes the copies.
    set_enabled(&client, &base, &admin, &id, true).await;
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "uploaded");
    assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 2);
}

#[tokio::test]
async fn several_destinations_each_report_their_own_outcome() {
    let directory = private_tempdir();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    let copies = directory.path().join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    let store = directory.path().join("webdav");
    std::fs::create_dir_all(&store).unwrap();
    let (dav, _created, failing) = mock_webdav(store).await;
    failing.store(true, Ordering::SeqCst);

    let local = add_local(&client, &base, &admin, "NAS", &copies).await;
    let webdav = add_destination(
        &client,
        &base,
        &admin,
        "WebDAV",
        json!({"kind": "webdav", "url": format!("{dav}/dav/sepia/"), "username": "dav-user", "password": "dav-pass"}),
    )
    .await
    .expect("the destination is stored");
    enable_backups(&client, &base, &admin).await;

    // One destination takes the copy while the other answers 500: the backup
    // is partial, and each destination is reported on its own.
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "partial");
    let remotes = created["remotes"].as_array().unwrap();
    assert_eq!(remotes.len(), 2);
    assert_eq!(remotes[0]["id"], local.as_str());
    assert_eq!(remotes[0]["name"], "NAS");
    assert_eq!(remotes[0]["remote"], "uploaded");
    assert_eq!(remotes[1]["id"], webdav.as_str());
    assert_eq!(remotes[1]["name"], "WebDAV");
    assert_eq!(remotes[1]["remote"], "failed");
    assert_eq!(remotes[1]["code"], "http_status");
    assert_eq!(remotes[1]["error"], "WebDAV returned HTTP 500");
    assert_eq!(remotes[1]["attempts"], 3);
    let error = created["error"].as_str().unwrap();
    assert!(error.starts_with("remote upload failed: "), "{error}");
    assert!(
        error.contains("WebDAV: WebDAV returned HTTP 500"),
        "{error}"
    );
    assert!(!error.contains("NAS"), "{error}");
    // A successful archive check must not clear a remote copy failure.
    let checked = sepia_gateway::backup::verify_archive(
        directory.path(),
        created["id"].as_str().unwrap(),
        RECOVERY_PHRASE,
    )
    .await
    .unwrap();
    assert!(checked.verified);
    assert_eq!(checked.error, error);
    // The same record, once listed.
    let status: Value = client
        .get(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["backups"][0]["remote"], "partial");
    assert_eq!(status["backups"][0]["error"], error);
    assert_eq!(status["backups"][0]["remotes"][1]["code"], "http_status");

    // With the local folder gone as well, no destination took the copy.
    std::fs::remove_dir_all(&copies).unwrap();
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "failed");
    let remotes = created["remotes"].as_array().unwrap();
    assert_eq!(remotes[0]["remote"], "failed");
    assert_eq!(remotes[0]["code"], "local_unavailable");
    assert_eq!(remotes[0]["attempts"], 1);
    assert_eq!(remotes[1]["code"], "http_status");
    let error = created["error"].as_str().unwrap();
    assert!(error.contains("NAS: local copy failed"), "{error}");
    assert!(
        error.contains("WebDAV: WebDAV returned HTTP 500"),
        "{error}"
    );

    // Without an enabled destination a backup stays on the gateway only.
    set_enabled(&client, &base, &admin, &local, false).await;
    set_enabled(&client, &base, &admin, &webdav, false).await;
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "not_configured");
    assert_eq!(created["remotes"].as_array().unwrap().len(), 0);
    assert_eq!(created["error"], "");
}

#[tokio::test]
async fn restore_check_skips_a_truncated_copy_and_caches_the_complete_archive() {
    let directory = private_tempdir();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    let first = private_tempdir();
    let second = private_tempdir();
    add_local(&client, &base, &admin, "First", first.path()).await;
    add_local(&client, &base, &admin, "Second", second.path()).await;
    enable_backups(&client, &base, &admin).await;
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remotes"][0]["remote"], "uploaded");
    assert_eq!(created["remotes"][1]["remote"], "uploaded");

    let backup_id = created["id"].as_str().unwrap();
    let filename = format!("{backup_id}.sepia");
    let backups = directory.path().join("backups");
    let archive = backups.join(&filename);
    let first_copy = first.path().join(&filename);
    let second_copy = second.path().join(&filename);
    let original = std::fs::read(&archive).unwrap();
    assert_eq!(created["bytes"], original.len() as u64);
    assert_eq!(std::fs::read(&first_copy).unwrap(), original);
    assert_eq!(std::fs::read(&second_copy).unwrap(), original);
    std::fs::remove_file(&archive).unwrap();
    std::fs::write(&first_copy, &original[..original.len() / 2]).unwrap();

    let started = client
        .post(format!("{base}/api/v1/backups/{backup_id}/restore-check"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), 202);
    let checked = settled_check(&client, &base, &admin, backup_id).await;
    assert_eq!(checked["phase"], "done", "{checked}");
    assert_eq!(std::fs::read(&archive).unwrap(), original);
    for entry in std::fs::read_dir(backups).unwrap() {
        let path = entry.unwrap().path();
        assert!(!path.to_string_lossy().ends_with(".tmp"), "{path:?}");
    }
}

#[tokio::test]
async fn a_remote_backup_is_fetched_from_the_first_destination_holding_it() {
    let directory = private_tempdir();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    add_local(&client, &base, &admin, "First", &first).await;
    add_local(&client, &base, &admin, "Second", &second).await;
    enable_backups(&client, &base, &admin).await;
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "uploaded", "{}", created["error"]);
    let backup_id = created["id"].as_str().unwrap();
    let archive = directory
        .path()
        .join("backups")
        .join(format!("{backup_id}.sepia"));
    let first_copy = first.join(format!("{backup_id}.sepia"));
    let second_copy = second.join(format!("{backup_id}.sepia"));
    assert!(first_copy.is_file() && second_copy.is_file());

    // Only the second destination holds a copy.
    std::fs::remove_file(&archive).unwrap();
    std::fs::remove_file(&first_copy).unwrap();
    let started = client
        .post(format!("{base}/api/v1/backups/{backup_id}/restore-check"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), 202);
    let checked = settled_check(&client, &base, &admin, backup_id).await;
    assert_eq!(checked["phase"], "done", "{checked}");
    assert_eq!(
        std::fs::read(&archive).unwrap(),
        std::fs::read(&second_copy).unwrap()
    );

    // Nowhere left to fetch from: the record is reported missing, not as a
    // failed transfer.
    std::fs::remove_file(&archive).unwrap();
    std::fs::remove_file(&second_copy).unwrap();
    let started = client
        .post(format!("{base}/api/v1/backups/{backup_id}/restore-check"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), 202);
    let checked = settled_check(&client, &base, &admin, backup_id).await;
    assert_eq!(checked["phase"], "failed", "{checked}");
    assert!(
        checked["error"]
            .as_str()
            .unwrap_or_default()
            .contains("remote backup not found"),
        "{checked}"
    );
}

// ---------------------------------------------------------------------------
// SFTP: an in-process SSH server with an in-memory SFTP filesystem
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SshServer {
    store: Arc<Mutex<SftpStore>>,
}

impl russh::server::Server for SshServer {
    type Handler = SshSession;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
        SshSession {
            store: self.store.clone(),
            channels: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

struct SshSession {
    store: Arc<Mutex<SftpStore>>,
    channels: Arc<Mutex<HashMap<ChannelId, Channel<Msg>>>>,
}

impl russh::server::Handler for SshSession {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.lock().await.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(channel) = self.channels.lock().await.remove(&channel_id) else {
            return session.channel_failure(channel_id);
        };
        if name != "sftp" {
            return session.channel_failure(channel_id);
        }
        session.channel_success(channel_id)?;
        russh_sftp::server::run(channel.into_stream(), MemorySftp::new(self.store.clone())).await;
        Ok(())
    }
}

async fn mock_sftp(store: Arc<Mutex<SftpStore>>) -> u16 {
    let mut config = russh::server::Config::default();
    config.keys = vec![PrivateKey::from_openssh(HOST_KEY).unwrap()];
    config.auth_rejection_time = Duration::from_secs(1);
    config.auth_rejection_time_initial = Some(Duration::ZERO);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut server = SshServer { store };
    tokio::spawn(async move {
        let _ = server.run_on_socket(Arc::new(config), &listener).await;
    });
    port
}

fn sftp_target(port: u16, auth: &str, host_key: &str, path: &str) -> Value {
    json!({
        "kind": "sftp", "host": "127.0.0.1", "port": port, "path": path, "auth": auth,
        "host_key": host_key, "username": "user", "password": "pw", "private_key": HOST_KEY,
    })
}

#[tokio::test]
async fn sftp_destination_copies_only_with_the_saved_host_key() {
    let directory = private_tempdir();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    let store = Arc::new(Mutex::new(SftpStore {
        directories: HashSet::from(["/srv/backups".to_string()]),
        ..Default::default()
    }));
    let port = mock_sftp(store.clone()).await;

    // The fingerprint is read before anything is saved.
    let read: Value = client
        .post(format!("{base}/api/v1/backups/remotes/sftp-host-key"))
        .header("cookie", &admin)
        .json(&json!({"host": "127.0.0.1", "port": port}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let fingerprint = read["fingerprint"].as_str().unwrap().to_string();
    assert_eq!(
        fingerprint,
        PrivateKey::from_openssh(HOST_KEY)
            .unwrap()
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string()
    );
    // A host nobody answers on is reported, not left waiting.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    let unreadable = client
        .post(format!("{base}/api/v1/backups/remotes/sftp-host-key"))
        .header("cookie", &admin)
        .json(&json!({"host": "127.0.0.1", "port": closed_port}))
        .send()
        .await
        .unwrap();
    assert_eq!(unreadable.status(), 400);
    assert_eq!(
        unreadable.json::<Value>().await.unwrap()["error"]["code"],
        "host_key_unreadable"
    );

    // Password login.
    let id = add_destination(
        &client,
        &base,
        &admin,
        "SFTP",
        sftp_target(port, "password", &fingerprint, "/srv/backups"),
    )
    .await
    .expect("the destination is stored");
    enable_backups(&client, &base, &admin).await;
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "uploaded", "{}", created["error"]);
    assert_eq!(created["remotes"][0]["remote"], "uploaded");
    let backup_id = created["id"].as_str().unwrap();
    let local = std::fs::read(
        directory
            .path()
            .join("backups")
            .join(format!("{backup_id}.sepia")),
    )
    .unwrap();
    assert_eq!(
        store
            .lock()
            .await
            .files
            .get(&format!("/srv/backups/{backup_id}.sepia"))
            .unwrap(),
        &local
    );
    assert!(
        !store
            .lock()
            .await
            .files
            .keys()
            .any(|path| path.ends_with(".tmp")),
        "the staged name must not survive the copy"
    );
    assert!(
        store.lock().await.removes.is_empty(),
        "a confirmed rename needs no cleanup"
    );

    // Private-key login with the same destination.
    let edited = client
        .put(format!("{base}/api/v1/backups/remotes/{id}"))
        .header("cookie", &admin)
        .json(&json!({"name": "SFTP", "enabled": true, "target": sftp_target(port, "key", &fingerprint, "/srv/backups")}))
        .send()
        .await
        .unwrap();
    assert_eq!(edited.status(), 204);
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "uploaded", "{}", created["error"]);
    let key_backup = created["id"].as_str().unwrap();
    assert!(
        store
            .lock()
            .await
            .files
            .contains_key(&format!("/srv/backups/{key_backup}.sepia"))
    );

    // A fingerprint that does not match the server is refused before any
    // credential is sent.
    let mut wrong = fingerprint.clone();
    let last = wrong.pop().unwrap();
    wrong.push(if last == 'A' { 'B' } else { 'A' });
    let edited = client
        .put(format!("{base}/api/v1/backups/remotes/{id}"))
        .header("cookie", &admin)
        .json(&json!({"name": "SFTP", "enabled": true, "target": sftp_target(port, "password", &wrong, "/srv/backups")}))
        .send()
        .await
        .unwrap();
    assert_eq!(edited.status(), 204);
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "failed");
    assert_eq!(created["remotes"][0]["code"], "host_key_mismatch");
    assert_eq!(created["remotes"][0]["attempts"], 1);
    assert_eq!(
        created["remotes"][0]["error"],
        "SFTP host key does not match the saved fingerprint"
    );
    let refused_backup = created["id"].as_str().unwrap();
    assert!(
        !store
            .lock()
            .await
            .files
            .contains_key(&format!("/srv/backups/{refused_backup}.sepia"))
    );

    // A remote directory that does not exist yet is created once.
    let edited = client
        .put(format!("{base}/api/v1/backups/remotes/{id}"))
        .header("cookie", &admin)
        .json(&json!({"name": "SFTP", "enabled": true, "target": sftp_target(port, "password", &fingerprint, "/srv/new")}))
        .send()
        .await
        .unwrap();
    assert_eq!(edited.status(), 204);
    let created = create_backup(&client, &base, &admin).await;
    assert_eq!(created["remote"], "uploaded", "{}", created["error"]);
    let new_backup = created["id"].as_str().unwrap();
    assert!(store.lock().await.directories.contains("/srv/new"));
    assert!(
        store
            .lock()
            .await
            .files
            .contains_key(&format!("/srv/new/{new_backup}.sepia"))
    );
}

#[tokio::test]
async fn destination_changes_name_their_refusal() {
    let directory = private_tempdir();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let viewer = login(&base, "viewer").await;
    let client = reqwest::Client::new();
    let fingerprint = PrivateKey::from_openssh(HOST_KEY)
        .unwrap()
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();

    // Every destination change is an administrator action.
    let denied = client
        .post(format!("{base}/api/v1/backups/remotes"))
        .header("cookie", &viewer)
        .json(&json!({"name": "x", "target": {"kind": "local", "directory": "C:\\"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);

    let refusal = |name: &'static str, target: Value| {
        let client = client.clone();
        let base = base.clone();
        let admin = admin.clone();
        async move {
            let response = client
                .post(format!("{base}/api/v1/backups/remotes"))
                .header("cookie", &admin)
                .json(&json!({"name": name, "target": target}))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let body: Value = response.json().await.unwrap();
            (
                status,
                body["error"]["code"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        }
    };
    for (name, target, code) in [
        (
            "",
            json!({"kind": "local", "directory": "C:\\"}),
            "name_invalid",
        ),
        (
            "SFTP",
            sftp_target(22, "password", "", "/srv/backups"),
            "sftp_invalid",
        ),
        (
            "SFTP",
            sftp_target(22, "token", &fingerprint, "/srv/backups"),
            "sftp_invalid",
        ),
        (
            "SFTP",
            json!({
                "kind": "sftp", "host": "nas", "path": "/srv", "auth": "key", "host_key": fingerprint,
                "username": "u", "password": "", "private_key": "not a key",
            }),
            "sftp_key_invalid",
        ),
    ] {
        assert_eq!(
            refusal(name, target).await,
            (StatusCode::BAD_REQUEST, code.to_string())
        );
    }

    // A destination's type is fixed once it exists, and switching the SFTP
    // authentication method requires the new method's secret.
    let id = add_destination(
        &client,
        &base,
        &admin,
        "SFTP",
        sftp_target(22, "key", &fingerprint, "/srv/backups"),
    )
    .await
    .expect("a well-formed key destination is stored");
    // The stored private key must not silently become the password: the new
    // method's secret has to be entered.
    let mut blank_password = sftp_target(22, "password", &fingerprint, "/srv/backups");
    blank_password["password"] = json!("");
    let switched = client
        .put(format!("{base}/api/v1/backups/remotes/{id}"))
        .header("cookie", &admin)
        .json(&json!({"name": "SFTP", "enabled": true, "target": blank_password}))
        .send()
        .await
        .unwrap();
    assert_eq!(switched.status(), 400);
    assert_eq!(
        switched.json::<Value>().await.unwrap()["error"]["code"],
        "sftp_auth_changed"
    );
    let retyped = client
        .put(format!("{base}/api/v1/backups/remotes/{id}"))
        .header("cookie", &admin)
        .json(&json!({"name": "Folder", "enabled": true, "target": {"kind": "local", "directory": "C:\\"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(retyped.status(), 400);
    assert_eq!(
        retyped.json::<Value>().await.unwrap()["error"]["code"],
        "type_changed"
    );

    // An unknown or malformed id is the same as a missing destination.
    for (method, path) in [
        (
            reqwest::Method::DELETE,
            "/api/v1/backups/remotes/does-not-exist",
        ),
        (reqwest::Method::DELETE, "/api/v1/backups/remotes/UPPER"),
        (
            reqwest::Method::POST,
            "/api/v1/backups/remotes/no-such-id/enabled",
        ),
    ] {
        let response = client
            .request(method, format!("{base}{path}"))
            .header("cookie", &admin)
            .json(&json!({"enabled": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{path}");
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "not_found"
        );
    }
    // The stored list is untouched by every refusal above.
    let status: Value = client
        .get(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["remotes"].as_array().unwrap().len(), 1);
    assert_eq!(status["remotes"][0]["id"], id.as_str());
    // No credential or username is ever listed.
    assert!(status["remotes"][0]["target"].get("private_key").is_none());
    assert!(status["remotes"][0]["target"].get("username").is_none());
    assert!(status["remotes"][0]["target"].get("password").is_none());
}
