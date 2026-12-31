use super::*;
use crate::{KeyStore, restore, store::Store};
use tempfile::tempdir;

async fn source(directory: &Path) -> (Store, PathBuf) {
    let path = directory.join("sepia.db");
    let store = Store::connect(&path).await.unwrap();
    for query in [
        "INSERT INTO requests(id,protocol,model,status,created_at) VALUES ('page','text','draft','ok','today')",
        "INSERT INTO request_bodies(request_id,request_body,created_at) VALUES ('page','notes','today')",
        "INSERT INTO attempts(id,request_id,model,status,created_at) VALUES (42,'page','draft','ok','today')",
    ] {
        sqlx::query(query).execute(store.pool.raw()).await.unwrap();
    }
    (store, path)
}

async fn export(
    store: &Store,
    source: &Path,
    destination: &Path,
    route: usize,
) -> Result<(), String> {
    match route {
        0 => sqlite_snapshot(source, destination, true).await,
        1 => sqlite_snapshot(source, destination, false).await,
        _ => restore::snapshot_from_store(store, destination, route == 2).await,
    }
}

#[tokio::test]
async fn s1_all_routes_refuse_occupied_names_without_taking_ownership() {
    let dir = tempdir().unwrap();
    let (store, source) = source(dir.path()).await;
    let path = dir.path().join("occupied");
    for route in 0..4 {
        for bytes in [b"".as_slice(), b"notes".as_slice()] {
            fs::write(&path, bytes).unwrap();
            let before = path.metadata().unwrap();
            assert!(export(&store, &source, &path, route).await.is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(
                path.metadata().unwrap().modified().unwrap(),
                before.modified().unwrap()
            );
            assert_eq!(path.metadata().unwrap().permissions(), before.permissions());
            fs::remove_file(&path).unwrap();
        }
        fs::create_dir(&path).unwrap();
        assert!(export(&store, &source, &path, route).await.is_err());
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&source, &path).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_file(&source, &path).is_err() {
            continue; // Creation requires developer mode or the symlink privilege.
        }
        assert!(export(&store, &source, &path, route).await.is_err());
        assert_eq!(fs::read_link(&path).unwrap(), source);
        fs::remove_file(&path).unwrap();
    }
    store.pool.raw().close().await;
}

#[tokio::test]
async fn s2_private_zero_byte_reservation_survives_every_handoff() {
    let dir = tempdir().unwrap();
    let (store, path) = source(dir.path()).await;
    let out = tempdir().unwrap();
    let destination = out.path().join("copy");
    for route in 0..4 {
        let input = if route < 2 {
            SnapshotSource::Sqlite(path.clone())
        } else {
            SnapshotSource::Store(store.clone())
        };
        let snapshot = OwnedSnapshot::reserve(&destination).unwrap();
        snapshot.check_empty().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(destination.metadata().unwrap().mode() & 0o7777, 0o600);
        }
        let snapshot = snapshot.build(input, route % 2 == 0).await.unwrap();
        snapshot.check_complete().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(destination.metadata().unwrap().mode() & 0o7777, 0o600);
        }
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
        snapshot.remove().unwrap();
        assert!(!destination.exists());
    }
    store.pool.raw().close().await;
}

#[tokio::test]
async fn s3_linked_sqlite_vacuum_requires_an_existing_empty_target() {
    let dir = tempdir().unwrap();
    let (store, source) = source(dir.path()).await;
    let path = dir.path().join("copy");
    let snapshot = OwnedSnapshot::reserve(&path).unwrap();
    let uri = snapshot.uri().unwrap();
    let mut conn = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&source))
        .await
        .unwrap();
    let version: String = sqlx::query_scalar("SELECT sqlite_version()")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    println!("linked SQLite {version}");
    sqlx::query("VACUUM INTO ?")
        .bind(&uri)
        .execute(&mut conn)
        .await
        .unwrap();
    snapshot.check_complete().unwrap();
    assert!(
        sqlx::query("VACUUM INTO ?")
            .bind(&uri)
            .execute(&mut conn)
            .await
            .is_err()
    );
    assert!(snapshot.check_empty().is_err());
    snapshot.remove().unwrap();
    for statement in ["VACUUM INTO ?", "ATTACH DATABASE ? AS snapshot"] {
        assert!(
            sqlx::query(statement)
                .bind(&uri)
                .execute(&mut conn)
                .await
                .is_err()
        );
        assert!(!path.exists());
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM request_bodies")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(count, 1);
    conn.close().await.unwrap();
    store.pool.raw().close().await;
}

#[tokio::test]
async fn s4_s5_every_failure_closes_resources_before_owned_cleanup() {
    let dir = tempdir().unwrap();
    let (store, path) = source(dir.path()).await;
    let out = tempdir().unwrap();
    let destination = out.path().join("copy");
    let other = out.path().join("unrelated");
    fs::write(&other, b"notes").unwrap();
    for stage in [
        "migration",
        "attach",
        "copy",
        "commit",
        "detach",
        "isolation",
        "export",
        "target commit",
    ] {
        let input = match stage {
            "isolation" | "export" | "target commit" => SnapshotSource::Store(store.clone()),
            _ => SnapshotSource::Sqlite(path.clone()),
        };
        let mut snapshot = OwnedSnapshot::reserve(&destination).unwrap();
        let hit = Arc::new(AtomicBool::new(false));
        let observed = hit.clone();
        snapshot.hook = Some(Arc::new(move |point| {
            if point == stage {
                observed.store(true, Ordering::SeqCst);
                return Err("injected failure".into());
            }
            Ok(())
        }));
        assert!(snapshot.build(input, false).await.is_err());
        assert!(hit.load(Ordering::SeqCst), "{stage}");
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
        assert_eq!(fs::read(&other).unwrap(), b"notes");
        sqlx::query("SELECT 1")
            .execute(store.pool.raw())
            .await
            .unwrap();
    }
    store.pool.raw().close().await;
}

#[tokio::test]
async fn s6_path_round_trip_and_replaced_reservation() {
    let dir = tempdir().unwrap();
    let (store, source) = source(dir.path()).await;
    #[cfg(unix)]
    let path = dir.path().join("一 张'%?#.db");
    #[cfg(windows)]
    let path = dir.path().join("一 张'%#.db");
    for route in 0..4 {
        export(&store, &source, &path, route).await.unwrap();
        assert!(path.metadata().unwrap().len() > 0);
        fs::remove_file(&path).unwrap();
    }
    let snapshot = OwnedSnapshot::reserve(&path).unwrap();
    let moved = dir.path().join("moved");
    fs::rename(&path, &moved).unwrap();
    let replacement = crate::private_file::PrivateFile::create(&path).unwrap();
    replacement.release();
    assert!(
        snapshot
            .build(SnapshotSource::Sqlite(source), true)
            .await
            .is_err()
    );
    assert_eq!(path.metadata().unwrap().len(), 0);
    assert_eq!(moved.metadata().unwrap().len(), 0);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let invalid = dir.path().join(std::ffi::OsStr::from_bytes(&[0xff]));
        assert!(OwnedSnapshot::reserve(&invalid).is_err());
        assert!(!invalid.exists());
    }
    store.pool.raw().close().await;
}

async fn assert_restore(snapshot: &Path, with_bodies: bool) {
    let dir = tempdir().unwrap();
    let store = Store::connect(&dir.path().join("restored.db"))
        .await
        .unwrap();
    restore::replace_from_snapshot(snapshot, &store, &KeyStore::testing(), &mut |_, _, _| {})
        .await
        .unwrap();
    let pool = store.pool.raw();
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(integrity, "ok");
    let bodies: i64 = sqlx::query_scalar("SELECT count(*) FROM request_bodies")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(bodies, i64::from(with_bodies));
    if with_bodies {
        let body: String = sqlx::query_scalar("SELECT request_body FROM request_bodies")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(body, "notes");
    }
    sqlx::query("INSERT INTO attempts(request_id,model,status,created_at) VALUES ('page','new','ok','later')")
        .execute(pool).await.unwrap();
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM attempts ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(ids, [42, 43]);
    pool.close().await;
}

#[tokio::test]
async fn s3_s4_s5_exported_main_file_alone_restores_rows_and_sequences() {
    let dir = tempdir().unwrap();
    let (store, source) = source(dir.path()).await;
    for route in 0..4 {
        let path = dir.path().join("copy");
        export(&store, &source, &path, route).await.unwrap();
        let isolated = tempdir().unwrap();
        let restored = isolated.path().join("isolated.db");
        fs::rename(&path, &restored).unwrap();
        assert_restore(&restored, route % 2 == 0).await;
    }
    store.pool.raw().close().await;
}

fn guards(maintenance: &crate::maintenance::Maintenance) -> BackupGuards {
    BackupGuards {
        activity: maintenance.try_activity().unwrap(),
        operation: maintenance.try_operation().unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s7_cancelled_waiter_leaves_sql_and_archive_owners_in_charge() {
    for phase in ["migration", "archive"] {
        let dir = tempdir().unwrap();
        let (store, source) = source(dir.path()).await;
        let destination = dir.path().join("copy");
        let mut snapshot = OwnedSnapshot::reserve(&destination).unwrap();
        let maintenance = store.maintenance();
        let guards = guards(&maintenance);
        let reached = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(std::sync::Barrier::new(2));
        let pause = {
            let reached = reached.clone();
            let resume = resume.clone();
            Arc::new(move |point: &str| {
                if point == phase {
                    reached.notify_one();
                    resume.wait();
                }
                Ok::<(), String>(())
            })
        };
        snapshot.hook = Some(pause.clone());
        let (done, completed) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(snapshot::finish_owned(async move {
            let built = snapshot
                .build(SnapshotSource::Sqlite(source), false)
                .await?;
            let (_, guards, warning) = archive_snapshot(built, guards, move |path| {
                pause("archive")?;
                assert!(path.is_file());
                Ok(())
            })
            .await?;
            assert!(warning.is_none());
            drop(guards);
            let _ = done.send(());
            Ok(())
        }));
        tokio::time::timeout(std::time::Duration::from_secs(30), reached.notified())
            .await
            .unwrap();
        waiter.abort();
        let cancelled = waiter.await.is_err();
        let present = destination.exists();
        let held = maintenance.try_operation().is_err();
        resume.wait();
        assert!(cancelled && held && present);
        completed.await.unwrap();
        assert!(!destination.exists());
        assert!(maintenance.try_operation().is_ok());
        store.pool.raw().close().await;
    }
}

#[tokio::test]
async fn s7_archive_failure_cleans_only_our_file_and_cleanup_failure_keeps_the_record() {
    let dir = tempdir().unwrap();
    let (store, source) = source(dir.path()).await;
    let destination = dir.path().join("copy");
    let maintenance = store.maintenance();
    let build = || {
        OwnedSnapshot::reserve(&destination)
            .unwrap()
            .build(SnapshotSource::Sqlite(source.clone()), true)
    };
    let failed = archive_snapshot(build().await.unwrap(), guards(&maintenance), |_| {
        Err::<(), _>("archive interrupted".to_string())
    })
    .await;
    assert!(failed.is_err());
    assert!(!destination.exists());
    let directory = dir.path().join("backups");
    crate::private_file::ensure_directory(&directory).unwrap();
    let id = format!(
        "{}-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        hex::encode(b"report")
    );
    let archive = directory.join(format!("{id}.sepia"));
    let staged = directory.join(format!(".{id}.sepia.tmp"));
    let output = staged.clone();
    let (_, held, warning) =
        archive_snapshot(build().await.unwrap(), guards(&maintenance), move |path| {
            fs::write(output, b"report").unwrap();
            fs::rename(path, path.with_extension("moved")).unwrap();
            fs::write(path, b"replacement").unwrap();
            Ok(())
        })
        .await
        .unwrap();
    assert!(warning.is_some());
    let mut record = BackupRecord {
        id: id.clone(),
        ..BackupRecord::default()
    };
    assert!(record_local_archive(dir.path(), &staged, &mut record, warning).is_err());
    assert!(
        read_record(dir.path(), &id)
            .unwrap()
            .error
            .contains("cleanup")
    );
    assert_eq!(fs::read(&archive).unwrap(), b"report");
    assert_eq!(fs::read(&destination).unwrap(), b"replacement");
    drop(held);
    assert!(maintenance.try_operation().is_ok());
    store.pool.raw().close().await;
}

#[tokio::test]
async fn s8_manual_background_and_scheduled_archives_restore_and_release_maintenance() {
    let dir = tempdir().unwrap();
    let (store, _) = source(dir.path()).await;
    let mut state = crate::server::AppState::for_testing(store).await;
    state.data_directory = dir.path().to_owned();
    // Initialize the same continuity marker that archive verification expects at startup.
    state.store.verify_keystore(&state.keys).await.unwrap();
    let marker = module_path!();
    configure_recovery(dir.path(), &state.keys, marker).unwrap();
    let manual = create_backup(&state, true).await.unwrap();
    let job = start_create(&state, false).unwrap();
    let background = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let status = job.snapshot();
            match status["phase"].as_str() {
                Some("failed") => panic!("background backup failed"),
                Some("done") => {
                    break read_record(dir.path(), status["record_id"].as_str().unwrap()).unwrap();
                }
                _ => tokio::task::yield_now().await,
            }
        }
    })
    .await
    .unwrap();
    let remote_dir = tempdir().unwrap();
    create_remote(
        dir.path(),
        &state.keys,
        &RemoteInput {
            name: "folder".into(),
            enabled: true,
            target: remote::RemoteTargetInput::Local(remote::LocalInput {
                directory: remote_dir.path().to_str().unwrap().into(),
            }),
        },
    )
    .unwrap();
    let scheduled = create_scheduled_backup(&state).await.unwrap();
    assert_eq!(scheduled.remote, "uploaded");
    assert!(!scheduled.remotes.is_empty());
    assert!(fs::read_dir(remote_dir.path()).unwrap().next().is_some());
    assert!(state.maintenance().try_operation().is_ok());
    let backups = dir.path().join("backups");
    for record in [manual, background, scheduled] {
        let verified = verify_archive(dir.path(), &record.id, marker)
            .await
            .unwrap();
        assert!(verified.verified);
        let archive = backups.join(format!("{}.sepia", record.id));
        let isolated = tempdir().unwrap();
        let plain = isolated.path().join("copy.db");
        decrypt_archive(&archive, &plain, marker).unwrap();
        assert_restore(&plain, record.include_bodies).await;
    }
    for entry in fs::read_dir(backups).unwrap() {
        let name = entry.unwrap().file_name();
        let name = name.to_str().unwrap();
        assert!(!name.ends_with(".snapshot.tmp") && !name.ends_with(".verify.db"));
    }
    state.store.pool.raw().close().await;
}
