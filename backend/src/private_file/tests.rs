use super::*;
use std::io::Write;

#[cfg(windows)]
#[path = "../../tests/support/private_tempdir.rs"]
mod private_tempdir;

#[cfg(unix)]
#[test]
fn k1_masks_are_isolated_from_other_tests() {
    use std::os::unix::process::CommandExt;
    for mask in [0o022, 0, 0o777] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "private_file::tests::k1_before_first_write"]);
        // SAFETY: only the child changes its mask, using an async-signal-safe syscall.
        unsafe {
            child.pre_exec(move || {
                libc::umask(mask);
                Ok(())
            });
        }
        let result = child.output().unwrap();
        assert!(result.status.success());
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    }
}

#[cfg(unix)]
#[test]
fn k1_before_first_write() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o700)).unwrap();
    let path = dir.path().join("partial");
    let final_path = dir.path().join("finished");
    let mut file = PrivateFile::create(&path).unwrap();
    assert_eq!(file.verify().unwrap().len(), 0);
    assert_eq!(file.verify().unwrap().permissions().mode() & 0o7777, 0o600);
    assert!(!final_path.exists());
    file.writer().write_all(b"notes").unwrap();
    file.close();
    file.verify().unwrap();
    std::fs::hard_link(&path, &final_path).unwrap();
    file.remove().unwrap();
    assert_eq!(
        open_private(&final_path).unwrap().metadata().unwrap().len(),
        5
    );
    assert_eq!(
        final_path.metadata().unwrap().permissions().mode() & 0o7777,
        0o600
    );
}

#[cfg(windows)]
#[test]
fn k2_protected_acl_and_exclusive_non_inheritable_handle() {
    let dir = private_tempdir::private_tempdir();
    let folder = dir.path().join("backups");
    ensure_directory(&folder).unwrap();
    let path = folder.join("partial");
    let mut file = PrivateFile::create(&path).unwrap();
    platform::check_new(file.writer()).unwrap();
    assert_eq!(file.writer().metadata().unwrap().len(), 0);
    assert_eq!(File::open(&path).unwrap_err().raw_os_error(), Some(32));
    file.writer().write_all(b"notes").unwrap();
    file.close();
    let published = folder.join("finished");
    std::fs::hard_link(&path, &published).unwrap();
    file.remove().unwrap();
    assert_eq!(
        open_private(&published).unwrap().metadata().unwrap().len(),
        5
    );
    let inherited = folder.join("inherited");
    File::create(&inherited).unwrap();
    assert!(open_private(&inherited).is_err());
}

#[cfg(unix)]
#[test]
fn unsafe_parent_and_directory_links_are_rejected() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("backups");
    ensure_directory(&folder).unwrap();
    assert_eq!(
        folder.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    let link = dir.path().join("link");
    symlink(&folder, &link).unwrap();
    assert!(PrivateFile::create(&link.join("blocked")).is_err());
    std::fs::set_permissions(&folder, PermissionsExt::from_mode(0o770)).unwrap();
    assert!(PrivateFile::create(&folder.join("blocked")).is_err());
    assert!(!folder.join("blocked").exists());
}
