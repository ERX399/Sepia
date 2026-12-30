use std::{
    fs::{self, File, OpenOptions, TryLockError},
    path::Path,
};

const UNAVAILABLE: &str = "data directory lock unavailable";
const INVALID: &str = "invalid data directory lock file";
const LOCK_FILE: &str = ".sepia.lock";

/// Never unlink the file. The OS releases the lock on close, exit or exec,
/// and every contender (including a restarted gateway) opens the same file.
pub(super) struct InstanceDirectoryLock {
    _file: File,
}

impl InstanceDirectoryLock {
    pub(super) fn acquire(directory: &Path) -> Result<Self, String> {
        let root = directory.canonicalize().map_err(|_| UNAVAILABLE)?;
        let path = root.join(LOCK_FILE);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
            };
            // Deny replacement of the opened file for the lifetime of the lock.
            options
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(&path).map_err(|_| UNAVAILABLE)?;
        let metadata = file.metadata().map_err(|_| UNAVAILABLE)?;
        if !metadata.is_file() || metadata.len() != 0 {
            return Err(INVALID.into());
        }
        file.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => "data directory is already in use",
            TryLockError::Error(_) => UNAVAILABLE,
        })?;

        let named = fs::symlink_metadata(&path).map_err(|_| UNAVAILABLE)?;
        if !named.is_file() || directory.canonicalize().map_err(|_| UNAVAILABLE)? != root {
            return Err(INVALID.into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if named.nlink() != 1 || named.dev() != metadata.dev() || named.ino() != metadata.ino()
            {
                return Err(INVALID.into());
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
                GetFileInformationByHandle,
            };
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: file owns the live handle, and info is a writable output buffer.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
                || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || info.nNumberOfLinks != 1
            {
                return Err(INVALID.into());
            }
        }
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_survives_failed_restart_and_is_reusable_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let guard = InstanceDirectoryLock::acquire(dir.path()).unwrap();
        let path = dir.path().join(LOCK_FILE);
        assert!(
            sepia_gateway::self_update::restart_process(
                &dir.path().join("missing"),
                dir.path(),
                dir.path()
            )
            .is_err()
        );
        assert!(InstanceDirectoryLock::acquire(dir.path()).is_err());
        drop(guard);
        assert!(path.is_file());
        assert!(InstanceDirectoryLock::acquire(dir.path()).is_ok());
    }

    #[test]
    fn rejects_unsafe_lock_files_without_overwriting_them() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join(LOCK_FILE);
        let target = dir.path().join("other");
        fs::write(&target, []).unwrap();
        fs::hard_link(&target, &lock).unwrap();
        assert!(InstanceDirectoryLock::acquire(dir.path()).is_err());
        fs::remove_file(&lock).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, &lock).unwrap();
            assert!(InstanceDirectoryLock::acquire(dir.path()).is_err());
            fs::remove_file(&lock).unwrap();
        }
        fs::write(&lock, b"existing").unwrap();
        assert!(InstanceDirectoryLock::acquire(dir.path()).is_err());
        assert_eq!(fs::read(lock).unwrap(), b"existing");
    }
}
