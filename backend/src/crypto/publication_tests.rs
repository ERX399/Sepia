use super::*;
use std::sync::{Arc, Barrier};

#[test]
fn k3_two_publishers_observe_one_file_and_one_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("result");
    let barrier = Arc::new(Barrier::new(2));
    let handles = ["first", "second"].map(|marker| {
        let path = path.clone();
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            let mut staged = stage(&path, || marker.into()).unwrap();
            staged.writer().write_all(marker.as_bytes()).unwrap();
            assert!(!path.exists());
            barrier.wait();
            let published = publish(staged, &path).unwrap();
            let result = read_existing(&path).unwrap().unwrap();
            (published, result)
        })
    });
    let [(first, a), (second, b)] = handles.map(|task| task.join().unwrap());
    assert_ne!(first, second);
    assert_eq!(&*a, &*b);
    assert_eq!(
        &*a,
        if first {
            b"first".as_slice()
        } else {
            b"second".as_slice()
        }
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn k3_staging_collision_and_preempted_publication_preserve_the_occupant() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("result");
    let occupied = dir.path().join(".master-busy.tmp");
    std::fs::write(&occupied, b"notes").unwrap();
    let mut candidates = ["busy", "next"].into_iter();
    let mut staged = stage(&path, || candidates.next().unwrap().into()).unwrap();
    staged.writer().write_all(b"draft").unwrap();
    let mut winner = PrivateFile::create(&path).unwrap();
    winner.writer().write_all(b"completed").unwrap();
    winner.close();
    assert!(!publish(staged, &path).unwrap());
    assert_eq!(winner.verify().unwrap().len(), 9);
    assert_eq!(&*read_existing(&path).unwrap().unwrap(), b"completed");
    assert_eq!(std::fs::read(&occupied).unwrap(), b"notes");
    assert!(stage(&path, || "busy".into()).is_err());
}

#[test]
fn k4_invalid_existing_entries_are_never_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("result");
    let mut file = PrivateFile::create(&path).unwrap();
    file.close();
    assert!(KeyStore::at(&path).is_err());
    assert_eq!(file.verify().unwrap().len(), 0);
    std::fs::write(&path, b"invalid data").unwrap();
    assert!(KeyStore::at(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"invalid data");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let link = dir.path().join("alias");
        symlink(&path, &link).unwrap();
        assert!(read_existing(&link).is_err());
        assert!(link.is_symlink());
        for mode in [0o644, 0o660, 0o200, 0o000] {
            std::fs::set_permissions(&path, PermissionsExt::from_mode(mode)).unwrap();
            assert!(read_existing(&path).is_err());
            assert_eq!(path.metadata().unwrap().len(), 12);
        }
    }
    file.remove().unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(read_existing(&path).is_err());
    assert!(path.is_dir());
}

#[test]
fn k4_partial_write_sync_and_link_failures_only_remove_the_staging_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("result");
    let partial = || -> io::Result<()> {
        let mut file = stage(&path, || "partial".into())?;
        file.writer().write_all(b"part")?;
        Err(io::Error::other("write interrupted"))
    };
    assert!(partial().is_err());
    for step in ["file sync", "link"] {
        let mut file = stage(&path, || "draft".into()).unwrap();
        file.writer().write_all(b"notes").unwrap();
        FAIL_STAGE.set(Some(step));
        assert!(publish(file, &path).is_err());
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[test]
fn k5_publication_survives_cleanup_errors_and_read_only_lookup_never_creates() {
    for step in ["first directory sync", "unlink", "last directory sync"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result");
        assert!(read_existing(&path).unwrap().is_none());
        assert!(!path.exists());
        let mut file = stage(&path, || "draft".into()).unwrap();
        file.writer().write_all(b"notes").unwrap();
        FAIL_STAGE.set(Some(step));
        let error = publish(file, &path).unwrap_err();
        assert!(error.to_string().contains("published"));
        assert_eq!(&*read_existing(&path).unwrap().unwrap(), b"notes");
    }
}

#[test]
fn k5_interruption_leaves_at_most_a_second_name_for_the_complete_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("result");
    let mut draft = stage(&path, || "draft".into()).unwrap();
    draft.writer().write_all(b"notes").unwrap();
    draft.writer().sync_all().unwrap();
    draft.close();
    assert!(read_existing(&path).unwrap().is_none());
    std::fs::hard_link(draft.path(), &path).unwrap();
    assert_eq!(&*read_existing(&path).unwrap().unwrap(), b"notes");
    draft.remove().unwrap();
    assert_eq!(&*read_existing(&path).unwrap().unwrap(), b"notes");
}
