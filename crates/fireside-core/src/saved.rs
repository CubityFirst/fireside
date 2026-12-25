//! The browser's stand-in for the image cache's folder: pictures and soundboard clips kept from one
//! visit to the next, in IndexedDB. [`ImageStore`](crate::store::ImageStore) uses it.
//!
//! Nothing depends on it. It opens and answers in its own time, while everything that draws or signs in
//! carries on, and whatever it doesn't have, or can't say in time, is fetched from the server as if it
//! weren't there. If the browser won't store anything, or stops answering, it's left alone until the next
//! visit.
//!
//! A database has two tables, always changed together, both by the file's hash in hex: the bytes, and when
//! it was last used with its size. Tabs share it. Each only knows of what was there when it opened and
//! what it added itself, so another tab's additions are fetched (or their loss noticed) as they're needed,
//! and count towards the limit from the next time either makes room.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use fireside_proto::{ImageHash, image};
use js_sys::{Array, Promise, Uint8Array};
use tokio::sync::Semaphore;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{IdbDatabase, IdbObjectStore, IdbRequest, IdbTransaction, IdbTransactionMode};

use crate::rt;
use crate::store::{MIN_FILE_COST, unused_longest};

/// How long the database may take to open, or to read one file, before this visit goes on without it.
const PATIENCE: Duration = Duration::from_secs(2);
/// Files read at once.
const READS: usize = 32;
/// New files wait this long for others, to be written together once the rush is over.
const SAVE_AFTER: Duration = Duration::from_millis(500);
/// Most written in one go. The page stands still while the browser copies them.
const BATCH_BYTES: usize = 1024 * 1024;
/// Most that waits to be written. Past it files aren't saved, and are fetched again on the next visit.
const MAX_WAITING_BYTES: usize = 16 * 1024 * 1024;

const FILES: &str = "files";
const USES: &str = "uses";

#[derive(Debug)]
pub(crate) struct Saved {
    db: OnceCell<IdbDatabase>,
    /// One permit per read. None until the database is open, and closed once it's given up on.
    reads: Semaphore,
    state: RefCell<State>,
}

#[derive(Debug, Default)]
struct State {
    /// What's in the database, as far as this tab knows, and what each file counts for.
    held: HashMap<ImageHash, u64>,
    bytes: u64,
    max_bytes: u64,
    /// To be written.
    waiting: Vec<(ImageHash, Box<[u8]>)>,
    waiting_bytes: usize,
    /// Read since the last write, so their time of use is to be written.
    used: HashSet<ImageHash>,
    /// Whether [`Saved::write_all`] is running.
    writing: bool,
}

impl Saved {
    /// Starts opening the database that stands in for the folder `dir`.
    pub fn open(dir: &Path, max_bytes: u64) -> Rc<Self> {
        let state = State { max_bytes, ..Default::default() };
        let saved = Rc::new(Self { db: OnceCell::new(), reads: Semaphore::new(0), state: RefCell::new(state) });
        let (opening, name) = (saved.clone(), format!("fireside-fs:{}", dir.to_string_lossy()));
        rt::spawn(async move {
            match in_time(open(&name)).await {
                Some(Ok((db, held))) => {
                    let mut state = opening.state.borrow_mut();
                    state.bytes = held.values().sum();
                    state.held = held;
                    let _ = opening.db.set(db);
                    opening.reads.add_permits(READS);
                }
                Some(Err(e)) => opening.give_up(&format!("couldn't open it: {e:?}")),
                None => opening.give_up("it takes too long to open"),
            }
        });
        saved
    }

    /// Does without the database from here on.
    fn give_up(&self, why: &str) {
        if !self.reads.is_closed() {
            tracing::warn!("pictures won't be kept for the next visit: {why}");
        }
        self.reads.close();
        let mut state = self.state.borrow_mut();
        *state = State { max_bytes: state.max_bytes, writing: state.writing, ..Default::default() };
    }

    /// The bytes saved for `hash`, if any. They may have been changed since: check them, and
    /// [`Saved::forget`] them if they're no good. Counts as using them.
    pub async fn read(self: &Rc<Self>, hash: &ImageHash) -> Option<Vec<u8>> {
        let held = || self.state.borrow().held.contains_key(hash);
        if self.db.get().is_some() && !held() {
            return None;
        }
        // Waits for the database to open. Not for ever, whatever became of that.
        let Some(permit) = in_time(self.reads.acquire()).await else {
            if self.db.get().is_none() {
                self.give_up("it never opened");
            }
            return None;
        };
        let _permit = permit.ok()?;
        let db = self.db.get().filter(|_| held())?;
        let read = async {
            let files = transaction(db, IdbTransactionMode::Readonly)?.object_store(FILES)?;
            done(&files.get(&key(hash))?).await?.dyn_into::<Uint8Array>()
        };
        match in_time(read).await {
            Some(Ok(bytes)) => {
                self.state.borrow_mut().used.insert(*hash);
                self.write_soon();
                Some(bytes.to_vec())
            }
            // Deleted by another tab or by the browser, or damaged.
            Some(Err(e)) => {
                tracing::debug!("a saved picture is gone: {e:?}");
                self.forget(hash);
                None
            }
            None => {
                self.give_up("it stopped answering");
                None
            }
        }
    }

    /// Takes it that `hash` isn't saved, so that it will be when it's next fetched.
    pub fn forget(&self, hash: &ImageHash) {
        let mut state = self.state.borrow_mut();
        if let Some(cost) = state.held.remove(hash) {
            state.bytes -= cost;
        }
        state.used.remove(hash);
    }

    /// Saves a file, in a moment, if it isn't already.
    pub fn save(self: &Rc<Self>, hash: ImageHash, bytes: &[u8]) {
        {
            let mut state = self.state.borrow_mut();
            let room = state.waiting_bytes + bytes.len() <= MAX_WAITING_BYTES;
            let there = state.held.contains_key(&hash) || state.waiting.iter().any(|(waiting, _)| *waiting == hash);
            if self.reads.is_closed() || !room || there {
                return;
            }
            state.waiting_bytes += bytes.len();
            state.waiting.push((hash, bytes.into()));
        }
        self.write_soon();
    }

    fn write_soon(self: &Rc<Self>) {
        if !std::mem::replace(&mut self.state.borrow_mut().writing, true) {
            let saved = self.clone();
            rt::spawn(async move { saved.write_all().await });
        }
    }

    /// Writes what's waiting, and goes on until nothing is.
    async fn write_all(&self) {
        loop {
            rt::sleep(SAVE_AFTER).await;
            // Waits for the database to open.
            drop(self.reads.acquire().await);
            loop {
                let (files, used) = self.state.borrow_mut().next_batch();
                let Some(db) = self.db.get().filter(|_| !files.is_empty() || !used.is_empty()) else { break };
                if let Err(e) = write(db, &files, &used).await {
                    // Without these files, but the ones after them may fit once there's room.
                    if !is_full(&e) || !self.shrink() {
                        return self.stop_writing(&e);
                    }
                } else {
                    let mut state = self.state.borrow_mut();
                    for (hash, bytes) in files {
                        let cost = cost(bytes.len());
                        state.bytes += cost - state.held.insert(hash, cost).unwrap_or(0);
                    }
                }
                let over = self.state.borrow().bytes > self.state.borrow().max_bytes;
                if over && let Err(e) = self.make_room(db).await {
                    return self.stop_writing(&e);
                }
            }
            let mut state = self.state.borrow_mut();
            if state.waiting.is_empty() && state.used.is_empty() {
                state.writing = false;
                return;
            }
        }
    }

    fn stop_writing(&self, e: &JsValue) {
        self.give_up(&format!("couldn't write to it: {e:?}"));
        self.state.borrow_mut().writing = false;
    }

    /// The browser gives less room than the limit: what's there now is over it from here on. False if
    /// there's nothing to delete.
    fn shrink(&self) -> bool {
        let mut state = self.state.borrow_mut();
        state.max_bytes = state.bytes.saturating_sub(1);
        state.bytes > 0
    }

    /// Deletes the files unused for longest, as the desktop's cache does.
    async fn make_room(&self, db: &IdbDatabase) -> Result<(), JsValue> {
        let transaction = transaction(db, IdbTransactionMode::Readwrite)?;
        let (files, uses) = (transaction.object_store(FILES)?, transaction.object_store(USES)?);
        // What's really there, whichever tab saved it.
        let all = read_uses(&uses).await?;
        let files_there = all.iter().map(|(hash, (used, cost))| (*used, *cost, *hash)).collect();
        let dropped = unused_longest(files_there, self.state.borrow().max_bytes);
        for hash in &dropped {
            files.delete(&key(hash))?;
            uses.delete(&key(hash))?;
        }
        committed(&transaction).await?;
        let mut state = self.state.borrow_mut();
        state.held = all.into_iter().map(|(hash, (_, cost))| (hash, cost)).collect();
        for hash in &dropped {
            state.held.remove(hash);
        }
        state.bytes = state.held.values().sum();
        tracing::debug!("deleted {} saved pictures, {} bytes left", dropped.len(), state.bytes);
        Ok(())
    }
}

/// The files to write, and the time of use of others with what they count for.
type Batch = (Vec<(ImageHash, Box<[u8]>)>, Vec<(ImageHash, u64)>);

impl State {
    fn next_batch(&mut self) -> Batch {
        let mut bytes = 0;
        let fit = self.waiting.iter().take_while(|(_, file)| {
            let first = bytes == 0;
            bytes += file.len();
            first || bytes <= BATCH_BYTES
        });
        let fit = fit.count();
        let files: Vec<_> = self.waiting.drain(..fit).collect();
        self.waiting_bytes -= files.iter().map(|(_, file)| file.len()).sum::<usize>();
        let used = self.used.drain().filter_map(|hash| Some((hash, *self.held.get(&hash)?))).collect();
        (files, used)
    }
}

/// What a file counts for towards the limit, as on a disk.
fn cost(len: usize) -> u64 {
    (len as u64).max(MIN_FILE_COST)
}

fn key(hash: &ImageHash) -> JsValue {
    image::to_hex(hash).into()
}

/// What `answer` comes to, unless that takes longer than [`PATIENCE`]. That's counted in two halves: when
/// the page was busy for a while it may hear that the time is up before it hears an answer that came
/// sooner.
async fn in_time<T>(answer: impl Future<Output = T>) -> Option<T> {
    let mut answer = std::pin::pin!(answer);
    for _ in 0..2 {
        if let Ok(answer) = rt::timeout(PATIENCE / 2, &mut answer).await {
            return Some(answer);
        }
    }
    None
}

/// Opens a database, and lists what's in it.
async fn open(name: &str) -> Result<(IdbDatabase, HashMap<ImageHash, u64>), JsValue> {
    let factory = web_sys::window().and_then(|w| w.indexed_db().transpose()).ok_or("there's no IndexedDB")??;
    let request = factory.open_with_u32(name, 1)?;
    let new = request.clone();
    let create = Closure::once_into_js(move || {
        let db: IdbDatabase = new.result()?.unchecked_into();
        db.create_object_store(FILES)?;
        db.create_object_store(USES).map(drop)
    });
    request.set_onupgradeneeded(Some(create.unchecked_ref()));
    let db: IdbDatabase = done(&request).await?.unchecked_into();
    // A newer version in another tab has to wait for this one to let go. From then on nothing is found here.
    let old = db.clone();
    let let_go = Closure::once_into_js(move || old.close());
    db.set_onversionchange(Some(let_go.unchecked_ref()));
    let uses = read_uses(&transaction(&db, IdbTransactionMode::Readonly)?.object_store(USES)?).await?;
    Ok((db, uses.into_iter().map(|(hash, (_, cost))| (hash, cost)).collect()))
}

/// When each file was last used, in milliseconds since 1970, and what it counts for.
async fn read_uses(uses: &IdbObjectStore) -> Result<HashMap<ImageHash, (u64, u64)>, JsValue> {
    let (keys, values) = (done(&uses.get_all_keys()?), done(&uses.get_all()?));
    let (keys, values) = (Array::from(&keys.await?), Array::from(&values.await?));
    let number = |value: &Array, at| value.get(at).as_f64().unwrap_or(0.0) as u64;
    let uses = keys.iter().zip(values.iter()).filter_map(|(key, value)| {
        let value = value.dyn_into::<Array>().unwrap_or_default();
        Some((image::from_hex(&key.as_string()?)?, (number(&value, 0), number(&value, 1))))
    });
    Ok(uses.collect())
}

/// Writes `files`, and that they and `used` were used now.
async fn write(db: &IdbDatabase, files: &[(ImageHash, Box<[u8]>)], used: &[(ImageHash, u64)]) -> Result<(), JsValue> {
    let transaction = transaction(db, IdbTransactionMode::Readwrite)?;
    let (table, uses) = (transaction.object_store(FILES)?, transaction.object_store(USES)?);
    let now = js_sys::Date::now();
    let note = |hash, cost: u64| uses.put_with_key(&Array::of2(&now.into(), &(cost as f64).into()), &key(hash));
    for (hash, bytes) in files {
        // In this order, so that if the second fails there's no file that nothing counts.
        note(hash, cost(bytes.len()))?;
        table.put_with_key(&Uint8Array::from(&bytes[..]), &key(hash))?;
    }
    for (hash, cost) in used {
        note(hash, *cost)?;
    }
    committed(&transaction).await
}

fn transaction(db: &IdbDatabase, mode: IdbTransactionMode) -> Result<IdbTransaction, JsValue> {
    db.transaction_with_str_sequence_and_mode(&Array::of2(&FILES.into(), &USES.into()), mode)
}

/// What a request comes back with. Listens from now on, not from when it's first polled, by when the
/// answer may have been and gone.
fn done(request: &IdbRequest) -> impl Future<Output = Result<JsValue, JsValue>> + use<> {
    let answered = JsFuture::from(Promise::new(&mut |resolve, reject| {
        request.set_onsuccess(Some(&resolve));
        request.set_onerror(Some(&reject));
    }));
    let request = request.clone();
    async move {
        match answered.await {
            Ok(_) => request.result(),
            Err(_) => Err(request.error()?.into()),
        }
    }
}

/// Waits until all of a transaction is written. If any of it couldn't be, none of it is.
async fn committed(transaction: &IdbTransaction) -> Result<(), JsValue> {
    let ended = Promise::new(&mut |resolve, reject| {
        transaction.set_oncomplete(Some(&resolve));
        transaction.set_onabort(Some(&reject));
    });
    JsFuture::from(ended).await.map(drop).map_err(|_| transaction.error().into())
}

/// Whether the browser has no more room for this site.
fn is_full(e: &JsValue) -> bool {
    js_sys::Reflect::get(e, &"name".into()).is_ok_and(|name| name == "QuotaExceededError")
}
