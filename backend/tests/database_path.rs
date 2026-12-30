#[tokio::test]
async fn windows_absolute_database_path_is_supported() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nested").join("windows.db");
    let store = sepia_gateway::Store::connect(&path).await.unwrap();
    assert!(!store.initialized().await.unwrap());
}

fn gateway_command(startup: &std::path::Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_sepia-gateway"));
    command
        .current_dir(startup)
        .env("SEPIA_DATA_DIR", "data")
        .env_remove("SEPIA_DATABASE_URL")
        .env("SEPIA_LISTEN", "127.0.0.1:0")
        .env("SEPIA_DEV_INSECURE_KEYSTORE", "1")
        .env_remove("SEPIA_MASTER_KEY")
        .env_remove("SEPIA_HANDOFF_PARENT_PID")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn assert_gateway_ready(mut command: tokio::process::Command) {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut child = command.spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.starts_with("Sepia gateway listening") {
                return true;
            }
        }
        false
    })
    .await;
    child.kill().await.ok();
    child.wait().await.unwrap();
    assert!(ready.unwrap(), "gateway exited before listening");
}

#[tokio::test]
async fn relative_data_directory_keeps_database_and_master_key_at_requested_location() {
    let startup = tempfile::tempdir().unwrap();
    assert_gateway_ready(gateway_command(startup.path())).await;
    assert!(startup.path().join("data/sepia.db").is_file());
    assert!(startup.path().join("data/development-master-key").is_file());
    assert!(!startup.path().join("data/data").exists());
}

#[cfg(unix)]
fn gateway_with_umask(startup: &std::path::Path, mask: libc::mode_t) -> tokio::process::Command {
    let mut command = gateway_command(startup);
    // SAFETY: only the child changes its mask, using an async-signal-safe syscall.
    unsafe {
        command.pre_exec(move || {
            libc::umask(mask);
            Ok(())
        });
    }
    command
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_starts_and_restarts_with_permissive_umasks() {
    use std::os::unix::fs::MetadataExt;

    for mask in [0o002, 0o000] {
        let startup = tempfile::tempdir().unwrap();
        let data = startup.path().join("data");
        for _ in 0..2 {
            assert_gateway_ready(gateway_with_umask(startup.path(), mask)).await;
            assert_eq!(data.metadata().unwrap().mode() & 0o777, 0o700);
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_rejects_existing_group_or_world_writable_data_directories() {
    use std::os::unix::fs::PermissionsExt;

    for mode in [0o775, 0o757, 0o777] {
        let startup = tempfile::tempdir().unwrap();
        let data = startup.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();

        let output = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            gateway_with_umask(startup.path(), 0o002).output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("deny other users write access"));
        assert_eq!(data.metadata().unwrap().permissions().mode() & 0o777, mode);
        assert!(data.read_dir().unwrap().next().is_none());
    }
}
