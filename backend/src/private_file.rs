//! Exclusive creation and ownership of private directory entries.
use std::{
    fs::{self, File, Metadata},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

#[cfg(unix)]
#[path = "private_file/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "private_file/windows.rs"]
mod platform;
#[cfg(test)]
mod tests;

use platform::try_create_private_file;

fn denied(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::PermissionDenied, message)
}

fn check_parent(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| denied("missing parent directory"))?;
    check_directory(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })
}

fn check_directory(path: &Path) -> io::Result<()> {
    platform::check_directory(path).map_err(|_| {
        denied("use a directory owned by the service account and deny other users write access")
    })
}

pub(crate) fn ensure_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => return check_directory(path),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    check_parent(path)?;
    match platform::create_directory(path) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        result => result?,
    }
    check_directory(path)
}

/// The only NotFound returned here comes from opening the requested entry.
pub(crate) fn open_private(path: &Path) -> io::Result<File> {
    check_parent(path)?;
    let file = platform::open(path)?;
    platform::check_private(&file)?;
    Ok(file)
}

/// Only a successful CREATE_NEW gives us the right to unlink a name. Closing
/// the exclusive handle for SQLite or hard-link publication retains that right.
pub(crate) struct PrivateFile {
    path: PathBuf,
    file: Option<File>,
    identity: Option<platform::Identity>,
    armed: bool,
}

impl PrivateFile {
    pub(crate) fn create(path: &Path) -> io::Result<Self> {
        check_parent(path)?;
        let mut owned = Self {
            path: path.to_owned(),
            file: Some(try_create_private_file(path)?),
            identity: None,
            armed: true,
        };
        owned.identity = Some(platform::identity(owned.writer())?);
        let file = owned.writer();
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != 0 {
            return Err(denied("expected a new empty regular file"));
        }
        platform::check_new(file)?;
        Ok(owned)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn writer(&mut self) -> &mut File {
        self.file.as_mut().expect("private file is still open")
    }

    pub(crate) fn close(&mut self) {
        self.file.take();
    }

    pub(crate) fn verify(&self) -> io::Result<Metadata> {
        self.verify_at(&self.path)
    }

    pub(crate) fn verify_at(&self, path: &Path) -> io::Result<Metadata> {
        let file = open_private(path)?;
        if Some(platform::identity(&file)?) != self.identity {
            return Err(denied("private file was replaced"));
        }
        file.metadata()
    }

    pub(crate) fn release(mut self) {
        self.armed = false;
    }

    pub(crate) fn remove(&mut self) -> io::Result<()> {
        if !self.armed {
            return Ok(());
        }
        if self.identity.is_none() {
            self.identity = Some(platform::identity(self.writer())?);
        }
        self.close();
        check_parent(&self.path)?;
        match platform::entry_identity(&self.path) {
            Ok(id) if Some(id) == self.identity => fs::remove_file(&self.path)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok(_) => return Err(denied("refusing to remove a replacement file")),
        }
        self.armed = false;
        Ok(())
    }
}

impl Drop for PrivateFile {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            eprintln!("private file cleanup failed: {error}");
        }
    }
}
