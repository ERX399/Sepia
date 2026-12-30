use super::{File, Path, denied, io};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
};

pub(super) type Identity = (u64, u64);

pub(super) fn identity(file: &File) -> io::Result<Identity> {
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

pub(super) fn entry_identity(path: &Path) -> io::Result<Identity> {
    let metadata = fs::symlink_metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

fn owner(metadata: &fs::Metadata) -> bool {
    // SAFETY: geteuid takes no arguments and cannot fail.
    metadata.uid() == unsafe { libc::geteuid() }
}

pub(super) fn check_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !owner(&metadata) || metadata.mode() & 0o022 != 0 {
        return Err(denied("unsafe directory"));
    }
    Ok(())
}

pub(super) fn create_directory(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)?;
    if fs::symlink_metadata(path)?.mode() & 0o777 != 0o700 {
        return Err(denied("new backup directory requires mode 0700"));
    }
    Ok(())
}

pub(super) fn try_create_private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

pub(super) fn open(path: &Path) -> io::Result<File> {
    // Do not block on a FIFO before we can reject its type.
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

pub(super) fn check_private(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || !owner(&metadata)
        || !matches!(metadata.mode() & 0o7777, 0o400 | 0o600)
    {
        return Err(denied(
            "expected a service-owned regular file with mode 0600 or 0400",
        ));
    }
    Ok(())
}

pub(super) fn check_new(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !owner(&metadata) || metadata.mode() & 0o7177 != 0 {
        return Err(denied("unsafe permissions at file creation"));
    }
    if metadata.mode() & 0o600 != 0o600 {
        // Restore owner bits masked by umask only on our own empty handle.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    check_private(file)?;
    if file.metadata()?.mode() & 0o7777 != 0o600 {
        return Err(denied("private file requires mode 0600"));
    }
    Ok(())
}
