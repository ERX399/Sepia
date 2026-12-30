//! Only an exclusively created, private, empty file may be handed to SQLite.
use crate::{private_file::PrivateFile, store::Store};
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

pub(super) enum SnapshotSource {
    Sqlite(PathBuf),
    Store(Store),
}

#[cfg(test)]
type Hook = std::sync::Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

pub(crate) struct OwnedSnapshot {
    file: PrivateFile,
    #[cfg(test)]
    pub(super) hook: Option<Hook>,
}

impl OwnedSnapshot {
    pub(super) fn reserve(path: &Path) -> Result<Self, String> {
        let path = std::path::absolute(path).map_err(|_| "invalid snapshot path")?;
        if path.to_str().is_none() || path.file_name().is_none() {
            return Err("unsupported snapshot path".into());
        }
        let mut file = PrivateFile::create(&path).map_err(|error| match error.kind() {
            ErrorKind::AlreadyExists => "snapshot already exists".into(),
            _ => format!("cannot reserve private snapshot: {error}"),
        })?;
        // Windows creates with share mode zero. The guard still owns the name.
        file.close();
        let snapshot = Self {
            file,
            #[cfg(test)]
            hook: None,
        };
        snapshot.check_empty()?;
        Ok(snapshot)
    }

    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    fn size(&self) -> Result<u64, String> {
        let metadata = self
            .file
            .verify()
            .map_err(|e| format!("invalid snapshot: {e}"))?;
        // Never let SQLite recover from an unrelated journal or deliver a
        // database that needs a separate WAL. We do not own these names.
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut sibling = self.path().as_os_str().to_owned();
            sibling.push(suffix);
            match fs::symlink_metadata(sibling) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                _ => return Err("snapshot has an unexpected journal or shared-memory file".into()),
            }
        }
        Ok(metadata.len())
    }

    pub(crate) fn check_empty(&self) -> Result<(), String> {
        if self.size()? != 0 {
            return Err("snapshot reservation is no longer empty".into());
        }
        Ok(())
    }

    pub(super) fn check_complete(&self) -> Result<(), String> {
        if self.size()? < 512 {
            return Err("snapshot database is incomplete".into());
        }
        Ok(())
    }

    pub(super) fn uri(&self) -> Result<String, String> {
        let mut uri =
            url::Url::from_file_path(self.path()).map_err(|_| "unsupported snapshot path")?;
        if uri.host().is_some()
            || uri.to_file_path().as_deref() != Ok(self.path())
            || self
                .path()
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err("snapshot path cannot be represented losslessly".into());
        }
        uri.set_query(Some("mode=rw"));
        Ok(uri.into())
    }

    #[cfg(test)]
    pub(crate) fn checkpoint(&self, point: &str) -> Result<(), String> {
        if let Some(hook) = &self.hook {
            hook(point)?;
        }
        Ok(())
    }

    async fn validate_main_file(&self) -> Result<(), String> {
        self.check_complete()?;
        let options = SqliteConnectOptions::new()
            .filename(self.path())
            .create_if_missing(false)
            .read_only(true)
            .immutable(true);
        let mut connection = SqliteConnection::connect_with(&options)
            .await
            .map_err(|_| "snapshot main file could not be opened")?;
        let schema = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sqlite_schema")
            .fetch_one(&mut connection)
            .await;
        let close = connection.close().await;
        if schema.is_err() || close.is_err() {
            return Err("snapshot main file could not be read independently".into());
        }
        self.check_complete()
    }

    pub(super) async fn build(
        self,
        source: SnapshotSource,
        include_bodies: bool,
    ) -> Result<Self, String> {
        let result = async {
            match source {
                SnapshotSource::Sqlite(path) => {
                    super::fill_sqlite(&path, &self, include_bodies).await?
                }
                SnapshotSource::Store(store) => {
                    crate::restore::fill_from_store(&store, &self, include_bodies).await?
                }
            }
            self.validate_main_file().await
        }
        .await;
        match result {
            Ok(()) => Ok(self),
            Err(message) => match self.remove() {
                Ok(()) => Err(message),
                Err(error) => Err(format!("{message}, {error}")),
            },
        }
    }

    pub(super) fn remove(mut self) -> Result<(), String> {
        self.file
            .remove()
            .map_err(|e| format!("snapshot cleanup failed: {e}"))
    }

    fn release(self) {
        self.file.release();
    }
}

pub(crate) async fn export_store(
    source: &Store,
    destination: &Path,
    include_bodies: bool,
) -> Result<(), String> {
    export(
        SnapshotSource::Store(source.clone()),
        destination,
        include_bodies,
    )
    .await
}

pub(super) async fn export(
    source: SnapshotSource,
    destination: &Path,
    include_bodies: bool,
) -> Result<(), String> {
    let snapshot = OwnedSnapshot::reserve(destination)?;
    // A cancelled waiter must not unlink while a SQLx worker still owns the file.
    // Only the waiter can accept delivery of a completed public export.
    let snapshot = finish_owned(snapshot.build(source, include_bodies)).await?;
    snapshot.check_complete()?;
    snapshot.release();
    Ok(())
}

/// Detach the owner, never the SQL work from its cleanup responsibility.
pub(super) async fn finish_owned<T: Send + 'static>(
    work: impl Future<Output = Result<T, String>> + Send + 'static,
) -> Result<T, String> {
    tokio::spawn(work)
        .await
        .map_err(|_| "backup task did not finish")?
}
