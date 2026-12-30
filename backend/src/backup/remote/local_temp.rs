//! Keep the exclusive file handle until the upload has been published or removed.
use std::{fs::File, io, path::Path};

pub(super) const ANONYMOUS: bool = cfg!(any(target_os = "linux", target_os = "android"));

pub(super) struct LocalTemp {
    pub(super) file: File,
    #[cfg(unix)]
    parent: File,
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    name: String,
    #[cfg(windows)]
    _parent: File,
    #[cfg(windows)]
    directory: std::path::PathBuf,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod anonymous {
    use super::*;
    use rustix::fs::{AtFlags, CWD, Mode, OFlags, linkat, open, openat};
    use rustix::io::Errno;
    use std::os::fd::AsRawFd;

    impl LocalTemp {
        pub fn create(directory: &Path, _name: &str) -> io::Result<Self> {
            let parent = open(
                directory,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            // No directory entry exists for another writer to replace. Do
            // not fall back to a checked pathname on unsupported mounts.
            let file = openat(
                &parent,
                ".",
                OFlags::TMPFILE | OFlags::WRONLY | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?;
            Ok(Self {
                file: file.into(),
                parent: parent.into(),
            })
        }

        pub fn finish(&self, publish: Option<&str>) -> io::Result<()> {
            let Some(target) = publish else {
                // Closing the last descriptor reclaims the anonymous inode.
                return Ok(());
            };
            // Publish the exact open inode in one operation. An existing
            // destination wins, including one created during the upload.
            match linkat(&self.file, "", &self.parent, target, AtFlags::EMPTY_PATH) {
                // Older kernels restrict AT_EMPTY_PATH to privileged callers.
                Err(Errno::NOENT | Errno::PERM) => linkat(
                    CWD,
                    format!("/proc/self/fd/{}", self.file.as_raw_fd()),
                    &self.parent,
                    target,
                    AtFlags::SYMLINK_FOLLOW,
                ),
                result => result,
            }?;
            Ok(())
        }
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
mod unix {
    use super::*;
    use rustix::fs::{AtFlags, Mode, OFlags, fstat, open, openat, renameat, statat, unlinkat};
    use std::os::unix::fs::MetadataExt;

    // Without anonymous inodes, require a private namespace. The gateway's
    // service account must be the only writer, including across mounts.
    fn require_private_parent(parent: &File) -> io::Result<()> {
        let metadata = parent.metadata()?;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    impl LocalTemp {
        pub fn create(directory: &Path, name: &str) -> io::Result<Self> {
            let parent = File::from(open(
                directory,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            require_private_parent(&parent)?;
            let file = openat(
                &parent,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?;
            Ok(Self {
                file: file.into(),
                parent,
                name: name.into(),
            })
        }

        pub fn finish(&self, publish: Option<&str>) -> io::Result<()> {
            require_private_parent(&self.parent)?;
            let entry = statat(&self.parent, self.name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
            let owned = fstat(&self.file)?;
            if (entry.st_dev, entry.st_ino) != (owned.st_dev, owned.st_ino) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if let Some(target) = publish {
                renameat(&self.parent, self.name.as_str(), &self.parent, target)?;
            } else {
                unlinkat(&self.parent, self.name.as_str(), AtFlags::empty())?;
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::mem::{size_of, size_of_val};
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_WRITE,
        FILE_RENAME_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, FileRenameInfo,
        SetFileInformationByHandle,
    };

    impl LocalTemp {
        pub fn create(directory: &Path, name: &str) -> io::Result<Self> {
            // Deny delete sharing on both entries. Only duplicate the original
            // file handle for Tokio, so a pending write cannot block cleanup.
            let parent = File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(directory)?;
            let file = File::options()
                .write(true)
                .create_new(true)
                .access_mode(FILE_GENERIC_WRITE | DELETE)
                .share_mode(0)
                .open(directory.join(name))?;
            Ok(Self {
                file,
                _parent: parent,
                directory: directory.into(),
            })
        }

        pub fn finish(&self, publish: Option<&str>) -> io::Result<()> {
            let handle = self.file.as_raw_handle();
            let ok = if let Some(target) = publish {
                let name: Vec<u16> = self
                    .directory
                    .join(target)
                    .as_os_str()
                    .encode_wide()
                    .collect();
                let bytes = size_of_val(name.as_slice());
                let size = size_of::<FILE_RENAME_INFO>() + bytes;
                let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
                let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
                // SAFETY: the zeroed, pointer-aligned allocation includes space
                // for the entire variable-length filename and lives through the call.
                unsafe {
                    (*info).Anonymous.ReplaceIfExists = true.into();
                    (*info).FileNameLength = bytes as u32;
                    std::ptr::copy_nonoverlapping(
                        name.as_ptr(),
                        (&raw mut (*info).FileName).cast(),
                        name.len(),
                    );
                    SetFileInformationByHandle(handle, FileRenameInfo, info.cast(), size as u32)
                }
            } else {
                let info = FILE_DISPOSITION_INFO {
                    DeleteFile: true.into(),
                };
                // SAFETY: the handle has DELETE access and info lives through the call.
                unsafe {
                    SetFileInformationByHandle(
                        handle,
                        FileDispositionInfo,
                        (&raw const info).cast(),
                        size_of_val(&info) as u32,
                    )
                }
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}
