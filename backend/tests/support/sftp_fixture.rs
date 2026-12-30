use russh_sftp::protocol::{
    Attrs, Data, FileAttributes, Handle, Name, OpenFlags, Packet, SftpHandle, SftpString, Status,
    StatusCode as SftpCode, Version,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, Notify};

#[derive(Default)]
pub struct SftpStore {
    pub files: HashMap<String, Vec<u8>>,
    pub directories: HashSet<String>,
    pub removes: Vec<String>,
    pub removed: Arc<Notify>,
    pub plain_rename: bool,
    pub collide: bool,
    pub write_errors: VecDeque<&'static str>,
    pub fsync_delay: Option<Duration>,
    pub fsyncs: usize,
    pub pause: Option<Arc<RequestPause>>,
    pub pause_open: Option<Arc<RequestPause>>,
    pub pause_close: Option<Arc<RequestPause>>,
}

#[derive(Default)]
pub struct RequestPause {
    pub after_move: bool,
    pub entered: Notify,
    pub release: Notify,
    pub finished: Notify,
}

impl RequestPause {
    async fn wait(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

#[derive(Clone)]
enum OpenFile {
    Read { path: String },
    Write { path: String, data: Vec<u8> },
}

/// An SFTP server over the shared in-memory store. A file may only be created
/// inside a directory the server knows, so the gateway's "create the missing
/// directory and retry" path is exercised for real.
pub struct MemorySftp {
    store: Arc<Mutex<SftpStore>>,
    handles: HashMap<Vec<u8>, OpenFile>,
    next_handle: u32,
}

impl MemorySftp {
    pub fn new(store: Arc<Mutex<SftpStore>>) -> Self {
        Self {
            store,
            handles: HashMap::new(),
            next_handle: 0,
        }
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or("")
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: SftpCode::Ok,
        error_message: "Ok".to_string(),
        language_tag: "en-US".to_string(),
    }
}

fn size(id: u32, size: u64) -> Attrs {
    Attrs {
        id,
        attrs: FileAttributes {
            size: Some(size),
            ..Default::default()
        },
    }
}

/// One length-prefixed string of an `extended` request, and what follows it.
fn take_string(bytes: &[u8]) -> Option<(&[u8], String)> {
    let length = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    let text = bytes.get(4..4 + length)?;
    Some((
        &bytes[4 + length..],
        String::from_utf8_lossy(text).into_owned(),
    ))
}

/// The two length-prefixed strings a `posix-rename` request carries.
fn extended_strings(data: &[u8]) -> Option<(String, String)> {
    let (rest, first) = take_string(data)?;
    let (_, second) = take_string(rest)?;
    Some((first, second))
}

impl russh_sftp::server::Handler for MemorySftp {
    type Error = SftpCode;

    fn unimplemented(&self) -> Self::Error {
        SftpCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        let mut version = Version::new();
        let store = self.store.lock().await;
        if !store.plain_rename {
            version
                .extensions
                .insert("posix-rename@openssh.com".to_string(), "1".to_string());
        }
        if store.fsync_delay.is_some() {
            version
                .extensions
                .insert("fsync@openssh.com".into(), "1".into());
        }
        Ok(version)
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let path = filename.to_string();
        let file = if pflags.contains(OpenFlags::WRITE) {
            let mut store = self.store.lock().await;
            if !store.directories.contains(parent(&path)) {
                return Err(SftpCode::NoSuchFile);
            }
            if store.collide {
                store.files.insert(path.clone(), b"other".to_vec());
            }
            if !pflags.contains(OpenFlags::CREATE | OpenFlags::EXCLUDE)
                || pflags.contains(OpenFlags::TRUNCATE)
            {
                return Err(SftpCode::Failure);
            }
            let refused = store.files.contains_key(&path);
            if let Some(gate) = store.pause_open.take() {
                // Fix the refusal before pausing, or delay creation itself.
                drop(store);
                gate.wait().await;
                if !refused {
                    self.store
                        .lock()
                        .await
                        .files
                        .insert(path.clone(), Vec::new());
                }
            }
            if refused {
                return Err(SftpCode::Failure);
            }
            OpenFile::Write {
                path,
                data: Vec::new(),
            }
        } else {
            if !self.store.lock().await.files.contains_key(&path) {
                return Err(SftpCode::NoSuchFile);
            }
            OpenFile::Read { path }
        };
        self.next_handle += 1;
        let handle = self.next_handle.to_be_bytes().to_vec();
        self.handles.insert(handle.clone(), file);
        Ok(Handle {
            id,
            handle: SftpHandle::from(handle),
        })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        if let Some(OpenFile::Write { path, data }) = self.handles.remove(handle.as_bytes()) {
            let pause = self.store.lock().await.pause_close.take();
            if let Some(gate) = pause {
                gate.wait().await;
            }
            self.store.lock().await.files.insert(path, data);
        }
        Ok(ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let Some(OpenFile::Read { path }) = self.handles.get(handle.as_bytes()) else {
            return Err(SftpCode::Failure);
        };
        let store = self.store.lock().await;
        let Some(bytes) = store.files.get(path) else {
            return Err(SftpCode::NoSuchFile);
        };
        if offset >= bytes.len() as u64 {
            return Err(SftpCode::Eof);
        }
        let end = (offset + len as u64).min(bytes.len() as u64) as usize;
        Ok(Data {
            id,
            data: bytes[offset as usize..end].to_vec(),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let Some(OpenFile::Write { data: buffer, .. }) = self.handles.get_mut(handle.as_bytes())
        else {
            return Err(SftpCode::Failure);
        };
        if let Some(message) = self.store.lock().await.write_errors.pop_front() {
            return Ok(Status {
                status_code: SftpCode::Failure,
                error_message: message.into(),
                ..ok(id)
            });
        }
        let end = offset as usize + data.len();
        if buffer.len() < end {
            buffer.resize(end, 0);
        }
        buffer[offset as usize..end].copy_from_slice(&data);
        Ok(ok(id))
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        match self.store.lock().await.files.get(&path.to_string()) {
            Some(bytes) => Ok(size(id, bytes.len() as u64)),
            None => Err(SftpCode::NoSuchFile),
        }
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        self.store.lock().await.directories.insert(path.to_string());
        Ok(ok(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: SftpString,
        newpath: SftpString,
    ) -> Result<Status, Self::Error> {
        // CLOSE has already made the temporary visible. Block only this
        // request, without holding the store lock needed by a second session.
        let pause = self.store.lock().await.pause.take();
        if let Some(gate) = &pause
            && !gate.after_move
        {
            gate.wait().await;
        }
        let result = {
            let mut store = self.store.lock().await;
            match store.files.remove(&oldpath.to_string()) {
                Some(bytes) => {
                    store.files.insert(newpath.to_string(), bytes);
                    Ok(ok(id))
                }
                None => Err(SftpCode::NoSuchFile),
            }
        };
        if let Some(gate) = pause {
            if gate.after_move {
                gate.wait().await;
            }
            gate.finished.notify_one();
        }
        result
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        let mut store = self.store.lock().await;
        let path = filename.to_string();
        store.removes.push(path.clone());
        store.removed.notify_one();
        store.files.remove(&path).ok_or(SftpCode::NoSuchFile)?;
        Ok(ok(id))
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        Ok(Name {
            id,
            files: vec![russh_sftp::protocol::File::dummy(path)],
        })
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        if request == "fsync@openssh.com" {
            let delay = {
                let mut store = self.store.lock().await;
                store.fsyncs += 1;
                store.fsync_delay.ok_or(SftpCode::OpUnsupported)?
            };
            tokio::time::sleep(delay).await;
            return Ok(Packet::Status(ok(id)));
        }
        if request != "posix-rename@openssh.com" {
            return Err(SftpCode::OpUnsupported);
        }
        let (oldpath, newpath) = extended_strings(&data).ok_or(SftpCode::BadMessage)?;
        self.rename(id, SftpString::from(oldpath), SftpString::from(newpath))
            .await
            .map(Packet::Status)
    }
}
