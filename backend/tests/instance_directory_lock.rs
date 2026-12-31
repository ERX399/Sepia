//! Exercise the real SQLite startup order, including failure before recovery.
use std::{fs, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(30);

fn gateway(directory: &Path, address: &str) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sepia-gateway"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("SEPIA_") {
            command.env_remove(name);
        }
    }
    command
        .env("SEPIA_DATA_DIR", directory)
        .env("SEPIA_LISTEN", address)
        .env("SEPIA_DEV_INSECURE_KEYSTORE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn ready(directory: &Path) -> (Child, String) {
    let mut child = gateway(directory, "127.0.0.1:0");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let address = timeout(DEADLINE, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(address) = line.strip_prefix("Sepia gateway listening on http://") {
                return address.to_owned();
            }
        }
        panic!("gateway exited before serving");
    })
    .await
    .unwrap();
    (child, address)
}

async fn busy(directory: &Path, address: &str) {
    let output = timeout(DEADLINE, gateway(directory, address).wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("data directory is already in use"));
}

#[tokio::test]
async fn second_gateway_cannot_recover_live_sqlite_work() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (mut first, address) = ready(root).await;
    let backups = root.join("backups");
    fs::create_dir_all(&backups).unwrap();
    let staged = backups.join(".active.part");
    let record = backups.join("20260101T000000Z-0123456789ab.json");
    let pending = br#"{"id":"20260101T000000Z-0123456789ab","remote":"pending"}"#;
    fs::write(&staged, b"work").unwrap();
    fs::write(&record, pending).unwrap();

    busy(root, "127.0.0.1:0").await;
    // Even a malformed transition must not be examined by a contender.
    let transition = root.join("database-transition.json");
    fs::write(&transition, b"uncommitted").unwrap();
    fs::create_dir(root.join("alias")).unwrap();
    busy(&root.join("alias/.."), &address).await;
    assert_eq!(fs::read(&transition).unwrap(), b"uncommitted");
    fs::remove_file(transition).unwrap();
    assert_eq!(fs::read(&staged).unwrap(), b"work");
    assert_eq!(fs::read(&record).unwrap(), pending);
    let (mut other, _) = ready(&root.join("other")).await;
    assert!(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{address}/api/v1/auth/status"))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    other.kill().await.unwrap();
    first.kill().await.unwrap();

    let (mut restarted, _) = ready(root).await;
    assert!(!staged.exists());
    assert_ne!(fs::read(record).unwrap(), pending);
    restarted.kill().await.unwrap();
}
