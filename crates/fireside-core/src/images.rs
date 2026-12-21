//! Avatars and server icons: a cache (see [`ImageStore`]) plus bookkeeping so each image is fetched from a
//! server at most once and announced to the UI at most once per run.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use fireside_proto::{ClientMsg, ImageHash, image};

use crate::store::ImageStore;
use crate::{Event, Sink};

pub struct Images {
    store: ImageStore,
    /// Hashes already sent to the UI as [`Event::ImageReady`].
    announced: Mutex<HashSet<ImageHash>>,
    /// Hashes asked of some server and not answered yet.
    requested: Mutex<HashSet<ImageHash>>,
    sink: Sink,
}

impl Images {
    pub fn new(store: ImageStore, sink: Sink) -> Self {
        Self { store, announced: Mutex::default(), requested: Mutex::default(), sink }
    }

    fn announce(&self, hash: ImageHash, bytes: &[u8]) {
        if self.announced.lock().unwrap().insert(hash) {
            (self.sink)(Event::ImageReady { hash, bytes: Arc::from(bytes) });
        }
    }

    /// Tells the UI about an image that's already in the cache (the local avatar at startup).
    pub fn announce_local(&self, hash: ImageHash) {
        if let Some(bytes) = self.store.get(&hash) {
            self.announce(hash, &bytes);
        }
    }

    /// Validates, caches and announces a picture the user picked.
    pub fn store_local(&self, bytes: &[u8]) -> anyhow::Result<ImageHash> {
        let hash = self.store.put_local(bytes)?;
        self.announce(hash, bytes);
        Ok(hash)
    }

    /// Cached bytes, for answering a server's `NeedImage`.
    pub fn bytes(&self, hash: &ImageHash) -> Option<Vec<u8>> {
        self.store.get(hash)
    }

    /// Makes sure the UI gets `hash`: announces it from the cache, or returns the message that
    /// fetches it from the server that mentioned it.
    pub fn want(&self, hash: ImageHash) -> Option<ClientMsg> {
        if self.announced.lock().unwrap().contains(&hash) {
            return None;
        }
        if let Some(bytes) = self.store.get(&hash) {
            self.announce(hash, &bytes);
            return None;
        }
        self.requested.lock().unwrap().insert(hash).then_some(ClientMsg::FetchImage { hash })
    }

    /// A server sent image bytes. Kept only if they match the hash and are a real image.
    pub fn received(&self, hash: ImageHash, bytes: &[u8]) {
        self.requested.lock().unwrap().remove(&hash);
        if image::validate(bytes) != Ok(hash) {
            tracing::warn!("server sent a bad image for {}", image::to_hex(&hash));
            return;
        }
        if let Err(e) = self.store.put(bytes) {
            tracing::warn!("caching image: {e:#}");
        }
        self.announce(hash, bytes);
    }

    pub fn unavailable(&self, hash: ImageHash) {
        self.requested.lock().unwrap().remove(&hash);
    }
}
