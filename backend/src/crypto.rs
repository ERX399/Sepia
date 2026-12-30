use crate::private_file::{PrivateFile, open_private};
use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::{
    Aes256Gcm, KeyInit,
    aead::{Aead, OsRng},
};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use sha2::{Digest, Sha256};
use std::{
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[cfg(test)]
mod publication_tests;

fn read_existing(path: &Path) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    let mut file = match open_private(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let mut bytes = Zeroizing::new(Vec::new());
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn stage(path: &Path, mut candidate: impl FnMut() -> String) -> io::Result<PrivateFile> {
    for _ in 0..16 {
        let temporary = path.with_file_name(format!(".master-{}.tmp", candidate()));
        match PrivateFile::create(&temporary) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            result => return result,
        }
    }
    Err(io::Error::other("private staging name unavailable"))
}

#[cfg(test)]
thread_local! {
    static FAIL_STAGE: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn fail_at(stage: &str) -> io::Result<()> {
    if FAIL_STAGE.get() == Some(stage) {
        FAIL_STAGE.set(None);
        return Err(io::Error::other("injected storage failure"));
    }
    Ok(())
}

fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(parent)?
            .sync_all()?;
    }
    #[cfg(windows)]
    let _ = path;
    Ok(())
}

/// A hard link is the only commit point. Never fall back to replacing the
/// destination, even on a filesystem with no hard-link support.
fn publish(mut staged: PrivateFile, path: &Path) -> io::Result<bool> {
    #[cfg(test)]
    fail_at("file sync")?;
    staged.writer().sync_all()?;
    staged.close();
    staged.verify()?;
    #[cfg(test)]
    fail_at("link")?;
    match std::fs::hard_link(staged.path(), path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            staged.remove()?;
            return Ok(false);
        }
        Err(e) => return Err(e),
    }
    let mut finish = || -> io::Result<()> {
        staged.verify_at(path)?;
        #[cfg(test)]
        fail_at("first directory sync")?;
        sync_parent(path)?;
        #[cfg(test)]
        fail_at("unlink")?;
        staged.remove()?;
        #[cfg(test)]
        fail_at("last directory sync")?;
        sync_parent(path)
    };
    finish()
        .map_err(|e| io::Error::other(format!("master key published, finalization failed: {e}")))?;
    Ok(true)
}

fn load_or_publish(path: &Path) -> io::Result<Zeroizing<Vec<u8>>> {
    if let Some(bytes) = read_existing(path)? {
        return Ok(bytes);
    }
    let mut staged = stage(path, || uuid::Uuid::new_v4().simple().to_string())?;
    {
        let mut master = Zeroizing::new([0; 32]);
        OsRng.fill_bytes(&mut *master);
        let encoded = Zeroizing::new(BASE64.encode(master.as_slice()));
        staged.writer().write_all(encoded.as_bytes())?;
    }
    publish(staged, path)?;
    // Re-open the winner even if we won. A vanished or invalid winner is
    // an error, never an invitation to try another initialization.
    read_existing(path)?.ok_or_else(|| io::Error::other("published master key disappeared"))
}

#[derive(Clone)]
pub struct KeyStore {
    master: Zeroizing<[u8; 32]>,
}
impl KeyStore {
    fn from_master(master: [u8; 32]) -> Self {
        Self {
            master: Zeroizing::new(master),
        }
    }
    pub fn testing() -> Self {
        Self::from_master([7; 32])
    }
    pub fn at(path: &Path) -> Result<Self, String> {
        let bytes = load_or_publish(path).map_err(|e| e.to_string())?;
        let decoded = BASE64.decode(&*bytes).map_err(|e| e.to_string())?;
        Ok(Self::from_master(
            decoded
                .try_into()
                .map_err(|_| "invalid master key".to_string())?,
        ))
    }
    pub fn production(data_directory: &Path) -> Result<Self, String> {
        Self::from_keyring(
            keyring::Entry::new("dev.sepia.gateway", "master-key").map_err(|e| e.to_string())?,
            data_directory,
        )
    }
    fn from_keyring(entry: keyring::Entry, data_directory: &Path) -> Result<Self, String> {
        // The keyring crate falls back to an in-memory mock store when no
        // platform backend is compiled in (e.g. Linux containers). A key
        // written there vanishes on restart while the database keeps its
        // continuity marker. Persist it in the data directory instead so
        // container restarts keep working without SEPIA_MASTER_KEY; the
        // key then lives beside the data it protects (same trust boundary
        // as the volume). An explicit SEPIA_MASTER_KEY keeps them separate.
        if entry
            .get_credential()
            .downcast_ref::<keyring::mock::MockCredential>()
            .is_some()
        {
            return Self::at(&data_directory.join("master-key"));
        }
        match entry.get_password() {
            Ok(encoded) => {
                let bytes = BASE64.decode(encoded).map_err(|e| e.to_string())?;
                Ok(Self::from_master(
                    bytes
                        .try_into()
                        .map_err(|_| "invalid keyring master key".to_string())?,
                ))
            }
            Err(keyring::Error::NoEntry) => {
                let mut master = [0; 32];
                OsRng.fill_bytes(&mut master);
                entry
                    .set_password(&BASE64.encode(master))
                    .map_err(|e| e.to_string())?;
                Ok(Self::from_master(master))
            }
            Err(error) => Err(format!("OS keyring unavailable: {error}")),
        }
    }
    pub fn production_with_override(
        encoded: Option<&str>,
        data_directory: &Path,
    ) -> Result<Self, String> {
        let Some(encoded) = encoded else {
            return Self::production(data_directory);
        };
        let bytes = BASE64
            .decode(encoded)
            .map_err(|_| "invalid master key".to_string())?;
        Ok(Self::from_master(
            bytes
                .try_into()
                .map_err(|_| "invalid master key".to_string())?,
        ))
    }
    /// Migration must never generate a replacement for a missing original key.
    pub fn existing_production(encoded: Option<&str>, directory: &Path) -> Result<Self, String> {
        if let Some(encoded) = encoded {
            return Self::production_with_override(Some(encoded), directory);
        }
        let path = directory.join("master-key");
        let encoded = if let Some(bytes) = read_existing(&path).map_err(|e| e.to_string())? {
            std::str::from_utf8(&bytes)
                .map_err(|_| "invalid master key")?
                .to_owned()
        } else {
            keyring::Entry::new("dev.sepia.gateway", "master-key")
                .map_err(|error| error.to_string())?
                .get_password()
                .map_err(|_| "original master key unavailable")?
        };
        Self::production_with_override(Some(encoded.trim()), directory)
    }
    /// Where this installation keeps its master key, resolved exactly as the
    /// gateway does at startup. A restore installs a backup's key in the
    /// place the next start reads it from.
    pub fn source(data_directory: &Path) -> Result<KeySource, String> {
        if cfg!(debug_assertions) && std::env::var_os("SEPIA_DEV_INSECURE_KEYSTORE").is_some() {
            return Ok(KeySource::Development(
                data_directory.join("development-master-key"),
            ));
        }
        if std::env::var_os("SEPIA_MASTER_KEY").is_some() {
            return Ok(KeySource::Environment);
        }
        let entry =
            keyring::Entry::new("dev.sepia.gateway", "master-key").map_err(|e| e.to_string())?;
        if entry
            .get_credential()
            .downcast_ref::<keyring::mock::MockCredential>()
            .is_some()
        {
            return Ok(KeySource::File(data_directory.join("master-key")));
        }
        Ok(KeySource::Keyring)
    }
    /// Loads the master key from `source`.
    pub fn load(source: &KeySource, data_directory: &Path) -> Result<Self, String> {
        match source {
            KeySource::Environment => Self::production_with_override(
                std::env::var("SEPIA_MASTER_KEY").ok().as_deref(),
                data_directory,
            ),
            KeySource::Development(path) | KeySource::File(path) => Self::at(path),
            KeySource::Keyring => {
                let entry = keyring::Entry::new("dev.sepia.gateway", "master-key")
                    .map_err(|e| e.to_string())?;
                if entry
                    .get_credential()
                    .downcast_ref::<keyring::mock::MockCredential>()
                    .is_some()
                {
                    // `source` maps a mock keyring to the data-directory file;
                    // reaching this means the keyring changed under us.
                    return Err("OS keyring unavailable".into());
                }
                Self::from_keyring(entry, data_directory)
            }
        }
    }
    /// Installs `master` as the master key the next gateway start loads.
    /// A key fixed by the environment cannot be rewritten.
    pub fn install(source: &KeySource, master: [u8; 32]) -> Result<(), String> {
        match source {
            KeySource::Environment => {
                Err("the master key is fixed by SEPIA_MASTER_KEY and cannot be replaced".into())
            }
            KeySource::Development(path) | KeySource::File(path) => {
                crate::db_settings::write_private_file(path, BASE64.encode(master).as_bytes())
            }
            KeySource::Keyring => keyring::Entry::new("dev.sepia.gateway", "master-key")
                .map_err(|e| e.to_string())?
                .set_password(&BASE64.encode(master))
                .map_err(|e| format!("OS keyring unavailable: {e}")),
        }
    }
    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new_from_slice(&*self.master).expect("32 byte key")
    }
    pub(crate) fn backup_master_key(&self) -> [u8; 32] {
        *self.master
    }
    pub fn from_backup_master(master: [u8; 32]) -> Self {
        Self::from_master(master)
    }
    pub fn encrypt(&self, plaintext: &str) -> Result<(String, String), String> {
        let mut nonce = [0; 12];
        OsRng.fill_bytes(&mut nonce);
        let ciphertext = self
            .cipher()
            .encrypt(&nonce.into(), plaintext.as_bytes())
            .map_err(|_| "encryption failed".to_string())?;
        Ok((BASE64.encode(nonce), BASE64.encode(ciphertext)))
    }
    pub fn decrypt(&self, nonce: &str, ciphertext: &str) -> Result<Zeroizing<String>, String> {
        let nonce: [u8; 12] = BASE64
            .decode(nonce)
            .map_err(|e| e.to_string())?
            .try_into()
            .map_err(|_| "invalid nonce".to_string())?;
        let ciphertext = BASE64.decode(ciphertext).map_err(|e| e.to_string())?;
        let plaintext = self
            .cipher()
            .decrypt(&nonce.into(), ciphertext.as_ref())
            .map_err(|_| "decryption failed".to_string())?;
        Ok(Zeroizing::new(
            String::from_utf8(plaintext).map_err(|e| e.to_string())?,
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeySource {
    /// `SEPIA_MASTER_KEY`: fixed by the environment, never rewritten.
    Environment,
    /// Debug builds with `SEPIA_DEV_INSECURE_KEYSTORE`.
    Development(PathBuf),
    /// No persistent OS keyring (containers): `<data dir>/master-key`.
    File(PathBuf),
    /// The OS credential store.
    Keyring,
}
pub fn random_token(prefix: &str) -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    format!("{prefix}{}", hex::encode(bytes))
}
pub fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}
pub fn password_hash(password: &str) -> Result<String, String> {
    use argon2::{
        Argon2, PasswordHasher,
        password_hash::{SaltString, rand_core::OsRng},
    };
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))
        .map_err(|e| e.to_string())?
        .to_string())
}
pub fn verify_password(hash: &str, password: &str) -> bool {
    use argon2::{Argon2, PasswordVerifier, password_hash::PasswordHash};
    PasswordHash::new(hash).ok().is_some_and(|hash| {
        Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok()
    })
}
pub fn default_data_directory() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("sepia")
}
