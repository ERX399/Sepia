use super::*;
use crate::{KeyStore, restore, store::Store};
use tempfile::tempdir;

async fn source(directory: &Path) -> (Store, PathBuf) {
    let path = directory.join("source.db");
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

async fn export(store: &Store, source: &Path, destination: &Path, route: usize) -> Result<(), String> {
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
            assert_eq!(path.metadata().unwrap().modified().unwrap(), before.modified().unwrap());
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
        .await.unwrap();
    let version: String = sqlx::query_scalar("SELECT sqlite_version()").fetch_one(&mut conn).await.unwrap();
    println!("linked SQLite {version}");
    sqlx::query("VACUUM INTO ?").bind(&uri).execute(&mut conn).await.unwrap();
    snapshot.check_complete().unwrap();
    assert!(sqlx::query("VACUUM INTO ?").bind(&uri).execute(&mut conn).await.is_err());
    assert!(snapshot.check_empty().is_err());
    snapshot.remove().unwrap();
    for statement in ["VACUUM INTO ?", "ATTACH DATABASE ? AS snapshot"] {
        assert!(sqlx::query(statement).bind(&uri).execute(&mut conn).await.is_err());
        assert!(!path.exists());
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM request_bodies").fetch_one(&mut conn).await.unwrap();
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
    for stage in ["migration", "attach", "copy", "commit", "detach", "isolation", "export", "target commit"] {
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
        sqlx::query("SELECT 1").execute(store.pool.raw()).await.unwrap();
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
    assert!(snapshot.build(SnapshotSource::Sqlite(source), true).await.is_err());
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
    let store = Store::connect(&dir.path().join("restored.db")).await.unwrap();
    restore::replace_from_snapshot(snapshot, &store, &KeyStore::testing(), &mut |_, _, _| {})
        .await.unwrap();
    let pool = store.pool.raw();
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check").fetch_one(pool).await.unwrap();
    assert_eq!(integrity, "ok");
    let bodies: i64 = sqlx::query_scalar("SELECT count(*) FROM request_bodies").fetch_one(pool).await.unwrap();
    assert_eq!(bodies, i64::from(with_bodies));
    if with_bodies {
        let body: String = sqlx::query_scalar("SELECT request_body FROM request_bodies").fetch_one(pool).await.unwrap();
        assert_eq!(body, "notes");
    }
    sqlx::query("INSERT INTO attempts(request_id,model,status,created_at) VALUES ('page','new','ok','later')")
        .execute(pool).await.unwrap();
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM attempts ORDER BY id").fetch_all(pool).await.unwrap();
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
