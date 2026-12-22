//! Opening and saving files the person picks. Desktops read and write them straight away; a
//! browser hands over a file (or a download) without a path, and reads it asynchronously.

use rune::{FileDialogOptions, FileHandle, Tx, WebFile};

use crate::state::State;

/// A picked file: its name, without the extension, and its bytes.
pub struct Picked {
    pub stem: String,
    pub bytes: Vec<u8>,
}

pub(crate) const PICKER_FAILED: &str = "Couldn't open the file picker. Try again, or restart Fireside.";

/// Where a file to attach comes from.
pub enum Incoming {
    /// Picked or dropped.
    Handle(FileHandle),
    /// Pasted in a browser.
    Web(WebFile),
    /// Already here, like a pasted picture.
    Bytes { name: String, bytes: Vec<u8> },
}

/// A file to attach, read.
pub struct Read {
    pub name: String,
    /// What the browser or the system says it is.
    pub mime: Option<String>,
    pub bytes: Vec<u8>,
}

/// Bigger files are refused unread. Everything the app opens is far smaller.
const MAX_PICKED_BYTES: u64 = 16 * 1024 * 1024;

impl State {
    /// Asks for a file, then calls `then` with it, or with why it couldn't be read. Nothing
    /// happens if the person cancels.
    pub(crate) fn pick_file(
        &mut self,
        tx: &mut Tx,
        options: FileDialogOptions,
        then: impl FnOnce(&mut State, Result<Picked, String>) + Send + 'static,
    ) {
        tx.pick_file(options, move |s: &mut State, result, _| match result {
            Ok(Some(handle)) if handle.size().is_some_and(|size| size > MAX_PICKED_BYTES) => {
                then(s, Err(format!("{} is too big.", where_is(&handle))))
            }
            Ok(Some(handle)) => s.read_handle(handle, then),
            Ok(None) => {}
            Err(e) => {
                tracing::error!("file dialog failed: {e}");
                s.error = Some(PICKER_FAILED.into());
            }
        });
    }

    /// Asks where to save, then writes what `contents` returns there (a download in the
    /// browser). `done` hears where it went, or why it didn't.
    pub(crate) fn save_file(
        &mut self,
        tx: &mut Tx,
        options: FileDialogOptions,
        contents: impl FnOnce(&mut State) -> Result<Vec<u8>, String> + Send + 'static,
        done: impl FnOnce(&mut State, Result<String, String>) + Send + 'static,
    ) {
        tx.pick_save_file(options, move |s: &mut State, result, _| {
            let handle = match result {
                Ok(Some(handle)) => handle,
                Ok(None) => return,
                Err(e) => {
                    tracing::error!("file dialog failed: {e}");
                    s.error = Some(PICKER_FAILED.into());
                    return;
                }
            };
            // Asked for only now: it may have changed while the dialog was open.
            match contents(s) {
                Ok(bytes) => s.write_handle(handle, bytes, done),
                Err(why) => done(s, Err(why)),
            }
        });
    }

    /// Reads files to attach, each at most `max` bytes, then calls `then` with all of them (or
    /// why one couldn't be read). Off the UI thread, since they can be large.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn read_incoming(
        &mut self,
        incoming: Vec<Incoming>,
        max: u64,
        then: impl FnOnce(&mut State, Vec<Result<Read, String>>) + Send + 'static,
    ) {
        let work = move || incoming.into_iter().map(|i| read_one(i, max)).collect();
        match self.app.clone() {
            Some(app) => {
                std::thread::spawn(move || {
                    let read = work();
                    app.update(move |s: &mut State, _| then(s, read));
                });
            }
            // Headless: nothing to come back to later.
            None => then(self, work()),
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn read_incoming(
        &mut self,
        incoming: Vec<Incoming>,
        max: u64,
        then: impl FnOnce(&mut State, Vec<Result<Read, String>>) + Send + 'static,
    ) {
        let Some(app) = self.app.clone() else { return };
        wasm_bindgen_futures::spawn_local(async move {
            let mut read = Vec::with_capacity(incoming.len());
            for i in incoming {
                read.push(read_one(i, max).await);
            }
            app.update(move |s: &mut State, _| then(s, read));
        });
    }

    /// Writes a file someone else sent. On Windows it's marked as from the internet, as a
    /// browser would, so opening a program or a document from it is checked first.
    pub(crate) fn write_download(
        &mut self,
        to: FileHandle,
        bytes: Vec<u8>,
        done: impl FnOnce(&mut State, Result<String, String>) + Send + 'static,
    ) {
        #[cfg(windows)]
        let path = to.path().map(ToOwned::to_owned);
        self.write_handle(to, bytes, move |s, written| {
            #[cfg(windows)]
            if let (Some(path), true) = (path, written.is_ok()) {
                let mut stream = path.into_os_string();
                stream.push(":Zone.Identifier");
                // Only NTFS keeps it.
                if let Err(e) = std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n") {
                    tracing::debug!("couldn't mark the download: {e}");
                }
            }
            done(s, written);
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn read_handle(&mut self, handle: FileHandle, then: impl FnOnce(&mut State, Result<Picked, String>)) {
        let read = handle.read_bytes().map(|bytes| Picked { stem: stem(&handle), bytes });
        then(self, read.map_err(|e| format!("Couldn't read {}: {e}", where_is(&handle))));
    }

    #[cfg(target_arch = "wasm32")]
    fn read_handle(
        &mut self,
        handle: FileHandle,
        then: impl FnOnce(&mut State, Result<Picked, String>) + Send + 'static,
    ) {
        let Some(app) = self.app.clone() else { return };
        wasm_bindgen_futures::spawn_local(async move {
            let read = handle.read().await.map(|bytes| Picked { stem: stem(&handle), bytes });
            let read = read.map_err(|e| format!("Couldn't read {}: {e}", where_is(&handle)));
            app.update(move |s: &mut State, _| then(s, read));
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn write_handle(
        &mut self,
        handle: FileHandle,
        bytes: Vec<u8>,
        done: impl FnOnce(&mut State, Result<String, String>),
    ) {
        done(self, handle.write_bytes(&bytes).map(|()| where_is(&handle)).map_err(|e| e.to_string()));
    }

    #[cfg(target_arch = "wasm32")]
    fn write_handle(
        &mut self,
        handle: FileHandle,
        bytes: Vec<u8>,
        done: impl FnOnce(&mut State, Result<String, String>) + Send + 'static,
    ) {
        let Some(app) = self.app.clone() else { return };
        wasm_bindgen_futures::spawn_local(async move {
            let written = handle.write(&bytes).await.map(|()| where_is(&handle)).map_err(|e| e.to_string());
            app.update(move |s: &mut State, _| done(s, written));
        });
    }
}

/// Reads one file, stopping past `max` bytes in case it's still growing (or never ends).
#[cfg(not(target_arch = "wasm32"))]
fn read_one(incoming: Incoming, max: u64) -> Result<Read, String> {
    use std::io::Read as _;
    let handle = match incoming {
        Incoming::Handle(handle) => handle,
        Incoming::Bytes { name, bytes } => return Ok(Read { name, mime: None, bytes }),
        Incoming::Web(file) => return Err(format!("Couldn't read {}.", file.name())),
    };
    let name = handle.name().to_owned();
    if let Some(path) = handle.path() {
        // Opening a pipe or a device could wait forever.
        let kind = std::fs::metadata(path).map_err(|e| format!("Couldn't read {name}: {e}."))?;
        if !kind.is_file() {
            return Err(format!("{name} isn't a file. Zip a folder to attach it."));
        }
    }
    if let Some(size) = handle.size().filter(|size| *size > max) {
        return Err(crate::attach::too_big(&name, size, max));
    }
    let mut bytes = Vec::new();
    let read = handle.reader().and_then(|r| r.take(max + 1).read_to_end(&mut bytes));
    read.map_err(|e| format!("Couldn't read {name}: {e}."))?;
    if bytes.len() as u64 > max {
        return Err(crate::attach::too_big(&name, bytes.len() as u64, max));
    }
    Ok(Read { name, mime: handle.mime().map(str::to_owned), bytes })
}

#[cfg(target_arch = "wasm32")]
async fn read_one(incoming: Incoming, max: u64) -> Result<Read, String> {
    match incoming {
        Incoming::Handle(handle) => {
            let name = handle.name().to_owned();
            if let Some(size) = handle.size().filter(|size| *size > max) {
                return Err(crate::attach::too_big(&name, size, max));
            }
            let bytes = handle.read().await.map_err(|e| format!("Couldn't read {name}: {e}."))?;
            Ok(Read { name, mime: handle.mime().map(str::to_owned), bytes })
        }
        Incoming::Web(file) => {
            let name = file.name().to_owned();
            if file.size() > max {
                return Err(crate::attach::too_big(&name, file.size(), max));
            }
            let bytes = file.read(max as usize).await.ok_or_else(|| format!("Couldn't read {name}."))?;
            Ok(Read { name, mime: Some(file.mime().to_owned()), bytes })
        }
        Incoming::Bytes { name, bytes } => Ok(Read { name, mime: None, bytes }),
    }
}

fn stem(handle: &FileHandle) -> String {
    let name = handle.name();
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_owned(),
        _ => name.to_owned(),
    }
}

/// The file's path on a desktop, or its name in the browser.
fn where_is(handle: &FileHandle) -> String {
    match handle.path() {
        Some(path) => path.display().to_string(),
        None => handle.name().to_owned(),
    }
}
