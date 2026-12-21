//! Opening and saving files the person picks. Desktops read and write them straight away; a
//! browser hands over a file (or a download) without a path, and reads it asynchronously.

use rune::{FileDialogOptions, FileHandle, Tx};

use crate::state::State;

/// A picked file: its name, without the extension, and its bytes.
pub struct Picked {
    pub stem: String,
    pub bytes: Vec<u8>,
}

const PICKER_FAILED: &str = "Couldn't open the file picker. Try again, or restart Fireside.";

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
