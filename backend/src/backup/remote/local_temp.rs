//! Keep the exclusive file handle until the upload has been published or removed.
use std::{fs::File, io, path::Path};

pub(super) struct LocalTemp {
    pub(super) file: File,
    #[cfg(unix)]
    parent: File,
    #[cfg(unix)]
    stage: File,
    #[cfg(unix)]
    name: String,
    #[cfg(windows)]
    _parent: File,
    #[cfg(windows)]
    directory: std::path::PathBuf,
}

#[cfg(unix)]
mod unix {
    use super::*;
    use rustix::fs::{
        AtFlags, Mode, OFlags, fstat, mkdirat, open, openat, renameat, statat, unlinkat,
    };
    use std::os::unix::fs::MetadataExt;

    const DIRECTORY: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const ARCHIVE: &str = "archive";

    fn verify(directory: &File, name: &str, handle: &File) -> io::Result<()> {
        let entry = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let owned = fstat(handle)?;
        if (entry.st_dev, entry.st_ino) != (owned.st_dev, owned.st_ino) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn remove_stage(parent: &File, name: &str, stage: &File) -> io::Result<()> {
        verify(parent, name, stage)?;
        unlinkat(parent, name, AtFlags::REMOVEDIR)?;
        Ok(())
    }

    impl LocalTemp {
        pub fn create(directory: &Path, name: &str) -> io::Result<Self> {
            // A stat followed by unlink in the shared destination still races
            // another writer. Only operate on the file inside a pinned 0700
            // directory, on the same filesystem as the published archive.
            let parent = File::from(open(directory, DIRECTORY, Mode::empty())?);
            mkdirat(&parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR)?;
            let stage = File::from(openat(&parent, name, DIRECTORY, Mode::empty())?);
            let metadata = stage.metadata()?;
            if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let file = openat(
                &stage,
                ARCHIVE,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
            .inspect_err(|_| {
                let _ = remove_stage(&parent, name, &stage);
            })?;
            Ok(Self {
                file: file.into(),
                parent,
                stage,
                name: name.into(),
            })
        }

        pub fn finish(&self, publish: Option<&str>) -> io::Result<()> {
            verify(&self.parent, &self.name, &self.stage)?;
            verify(&self.stage, ARCHIVE, &self.file)?;
            if let Some(target) = publish {
                renameat(&self.stage, ARCHIVE, &self.parent, target)?;
            } else {
                unlinkat(&self.stage, ARCHIVE, AtFlags::empty())?;
            }
            remove_stage(&self.parent, &self.name, &self.stage)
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
