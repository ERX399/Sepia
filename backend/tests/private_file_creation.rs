//! Public contracts that can also be run against the pre-fix implementation.
#![cfg(unix)]

use sepia_gateway::{KeyStore, Store, backup, restore};
use std::{fs, os::unix::fs::PermissionsExt};

#[test]
fn k4_permissions_are_checked_before_decoding() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("document");
    let reject = |bytes: &[u8]| {
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let message = match KeyStore::at(&path) {
            Err(message) => message,
            Ok(_) => panic!("a public file must be rejected"),
        };
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o644);
        message
    };
    // Different malformed documents must yield the same permission error.
    let empty = reject(b"");
    let text = reject(b"notes");
    assert!(empty == text && empty.contains("0600"));
}

#[tokio::test]
async fn s1_no_snapshot_writer_may_use_a_group_writable_directory() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.db");
    let store = Store::connect(&source).await.unwrap();
    let shared = directory.path().join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o770)).unwrap();

    let full = backup::sqlite_snapshot(&source, &shared.join("full"), true).await;
    let filtered = backup::sqlite_snapshot(&source, &shared.join("filtered"), false).await;
    let exported = restore::snapshot_from_store(&store, &shared.join("exported"), true).await;
    assert_eq!(
        [full.is_err(), filtered.is_err(), exported.is_err()],
        [true; 3]
    );
    assert_eq!(fs::read_dir(&shared).unwrap().count(), 0);
    assert_eq!(
        shared.metadata().unwrap().permissions().mode() & 0o777,
        0o770
    );
}
