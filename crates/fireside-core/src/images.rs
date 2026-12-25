//! Avatars, server icons and custom emoji: a cache (see [`ImageStore`]) plus bookkeeping so each
//! image is fetched from a server at most once, and only kept if this client asked for it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use fireside_proto::{ClientMsg, ImageHash, image};
use tokio::sync::mpsc;

use crate::store::ImageStore;
use crate::{Event, Sink};

/// Most hashes each list below remembers. A server that names more than this many images loses
/// the oldest bookkeeping (the lists start over), never memory.
const MAX_TRACKED: usize = 32 * 1024;

pub struct Images {
    store: ImageStore,
    /// Hashes already sent to the UI as [`Event::ImageReady`].
    announced: Mutex<HashSet<ImageHash>>,
    /// Hashes asked of a server and not answered yet, with the connection asked. Nothing else
    /// is accepted from one.
    requested: Mutex<HashMap<ImageHash, mpsc::UnboundedSender<ClientMsg>>>,
    /// The connection that last mentioned each hash, to fetch it from again if it's gone from
    /// the cache by the time the UI wants it back.
    sources: Mutex<HashMap<ImageHash, mpsc::UnboundedSender<ClientMsg>>>,
    /// Hashes whose file a server sent and wasn't an image within the limits. The same file
    /// would be no better the next time, so it isn't fetched again.
    refused: Mutex<HashSet<ImageHash>>,
    sink: Sink,
}

/// Makes room in one of the lists for one more hash, by starting it over if it's full.
fn make_room<T>(list: &mut HashMap<ImageHash, T>) {
    if list.len() >= MAX_TRACKED {
        list.clear();
    }
}

impl Images {
    pub fn new(store: ImageStore, sink: Sink) -> Self {
        Self {
            store,
            announced: Mutex::default(),
            requested: Mutex::default(),
            sources: Mutex::default(),
            refused: Mutex::default(),
            sink,
        }
    }

    /// Notes that the UI has been sent `hash`. True if it hadn't been.
    fn note_announced(&self, hash: ImageHash) -> bool {
        let mut announced = self.announced.lock().unwrap();
        if announced.len() >= MAX_TRACKED {
            announced.clear();
        }
        announced.insert(hash)
    }

    /// Sends the UI an image it hasn't been sent.
    fn announce(&self, hash: ImageHash, bytes: &[u8]) {
        if self.note_announced(hash) {
            (self.sink)(Event::ImageReady { hash, bytes: Arc::from(bytes) });
        }
    }

    /// Sends the UI an image whether or not it's had it before.
    fn send(&self, hash: ImageHash, bytes: &[u8]) {
        self.note_announced(hash);
        (self.sink)(Event::ImageReady { hash, bytes: Arc::from(bytes) });
    }

    /// Whether there's nothing to fetch: the UI has been sent `hash`, or it's no good.
    fn settled(&self, hash: &ImageHash) -> bool {
        self.announced.lock().unwrap().contains(hash) || self.refused.lock().unwrap().contains(hash)
    }

    /// Notes that `hash` is being asked of `connection`. False if a connection that's still
    /// open has been asked already, so its answer is on the way, or if that has just arrived.
    fn ask(&self, hash: ImageHash, connection: &mpsc::UnboundedSender<ClientMsg>) -> bool {
        let mut requested = self.requested.lock().unwrap();
        if requested.get(&hash).is_some_and(|asked| !asked.is_closed()) || self.settled(&hash) {
            return false;
        }
        make_room(&mut requested);
        requested.insert(hash, connection.clone());
        true
    }

    /// Tells the UI about an image that's already in the cache and no server could send again
    /// (the local avatar at startup, the people you've messaged), and keeps it there.
    pub fn announce_local(&self, hash: ImageHash) {
        self.store.keep(hash);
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

    /// The bytes this browser saved for `hash` on an earlier visit, if any and intact.
    #[cfg(web)]
    pub async fn saved(&self, hash: &ImageHash) -> Option<Vec<u8>> {
        self.store.saved(hash).await
    }

    /// Cached bytes, for answering a server's `NeedImage`.
    pub fn bytes(&self, hash: &ImageHash) -> Option<Vec<u8>> {
        self.store.get(hash)
    }

    /// Makes sure the UI gets `hash`, which the server on `connection` mentioned: announces it
    /// from the cache, or returns the message that fetches it from that server.
    pub fn want(&self, hash: ImageHash, connection: &mpsc::UnboundedSender<ClientMsg>) -> Option<ClientMsg> {
        {
            let mut sources = self.sources.lock().unwrap();
            make_room(&mut sources);
            sources.insert(hash, connection.clone());
        }
        if self.settled(&hash) {
            return None;
        }
        if let Some(bytes) = self.store.get(&hash) {
            self.announce(hash, &bytes);
            return None;
        }
        self.ask(hash, connection).then_some(ClientMsg::FetchImage { hash })
    }

    /// The UI let go of `hash` to save memory and needs it again. Sends it from the cache; if
    /// it's gone from there too, fetches it from the server that mentioned it, or failing that
    /// leaves it to be fetched the next time one does.
    pub fn reload(&self, hash: ImageHash) {
        if let Some(bytes) = self.store.get(&hash) {
            self.send(hash, &bytes);
            return;
        }
        self.announced.lock().unwrap().remove(&hash);
        if self.refused.lock().unwrap().contains(&hash) {
            return;
        }
        let Some(source) = self.sources.lock().unwrap().get(&hash).cloned() else { return };
        // Nothing to do if it's already on its way, or if that connection has closed.
        if self.ask(hash, &source) && source.send(ClientMsg::FetchImage { hash }).is_err() {
            self.requested.lock().unwrap().remove(&hash);
        }
    }

    /// Whether `hash` was asked of the server on `connection` and not answered yet.
    fn awaited(&self, hash: ImageHash, connection: &mpsc::UnboundedSender<ClientMsg>) -> bool {
        self.requested.lock().unwrap().get(&hash).is_some_and(|asked| asked.same_channel(connection))
    }

    /// Takes the answer of the server on `connection` for `hash`: the next one for it isn't one.
    fn answered(&self, hash: ImageHash, connection: &mpsc::UnboundedSender<ClientMsg>) {
        let mut requested = self.requested.lock().unwrap();
        if requested.get(&hash).is_some_and(|asked| asked.same_channel(connection)) {
            requested.remove(&hash);
        }
    }

    /// The server on `connection` sent image bytes. Kept only if this client asked that server
    /// for that hash, the bytes match it, and they're an image within the limits.
    pub fn received(&self, hash: ImageHash, bytes: &[u8], connection: &mpsc::UnboundedSender<ClientMsg>) {
        if !self.awaited(hash, connection) {
            tracing::warn!("server sent an image it wasn't asked for: {}", image::to_hex(&hash));
            return;
        }
        self.take_in(hash, bytes);
        // Not before: until it's in the cache and with the UI, another thread that wants it would
        // ask for it again.
        self.answered(hash, connection);
    }

    fn take_in(&self, hash: ImageHash, bytes: &[u8]) {
        if image::validate(bytes) != Ok(hash) {
            tracing::warn!("server sent a bad image for {}", image::to_hex(&hash));
            if image::hash(bytes) == hash {
                let mut refused = self.refused.lock().unwrap();
                if refused.len() >= MAX_TRACKED {
                    refused.clear();
                }
                refused.insert(hash);
            }
            return;
        }
        if let Err(e) = self.store.put(bytes) {
            tracing::warn!("caching image: {e:#}");
        }
        // Another thread that wants it may have found it in the cache by now, and sent it.
        self.announce(hash, bytes);
    }

    /// The server on `connection` doesn't have an image it was asked for.
    pub fn unavailable(&self, hash: ImageHash, connection: &mpsc::UnboundedSender<ClientMsg>) {
        self.answered(hash, connection);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1 by 1 GIF with `n` in its colour table, so each is a different image.
    fn gif(n: u8) -> Vec<u8> {
        let mut gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00".to_vec();
        gif.extend([n, n, n, 255, 255, 255]);
        gif.extend(b"\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b");
        gif
    }

    struct Fixture {
        images: Images,
        dir: std::path::PathBuf,
        events: Arc<Mutex<Vec<ImageHash>>>,
        connection: mpsc::UnboundedSender<ClientMsg>,
        sent: mpsc::UnboundedReceiver<ClientMsg>,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("fireside-test-images-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let events = Arc::new(Mutex::new(Vec::new()));
            let sink: Sink = {
                let events = events.clone();
                Arc::new(move |event| {
                    if let Event::ImageReady { hash, bytes } = event {
                        assert_eq!(image::hash(&bytes), hash);
                        events.lock().unwrap().push(hash);
                    }
                })
            };
            let (connection, sent) = mpsc::unbounded_channel();
            Self { images: Images::new(ImageStore::new(dir.clone()), sink), dir, events, connection, sent }
        }

        /// Hashes the UI has been sent since the last call.
        fn announced(&self) -> Vec<ImageHash> {
            std::mem::take(&mut self.events.lock().unwrap())
        }

        fn cached(&self, hash: &ImageHash) -> bool {
            self.dir.join(image::to_hex(hash)).exists()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn keeps_only_images_it_asked_for() {
        let mut f = Fixture::new("asked");
        let (wanted, pushed) = (gif(1), gif(2));
        let (hash, other) = (image::hash(&wanted), image::hash(&pushed));

        // A server pushes an image out of nowhere: not cached, not shown.
        f.images.received(other, &pushed, &f.connection);
        assert!(!f.cached(&other));
        assert!(f.announced().is_empty());

        // One it mentioned is fetched, once, and kept when it arrives.
        assert_eq!(f.images.want(hash, &f.connection), Some(ClientMsg::FetchImage { hash }));
        assert_eq!(f.images.want(hash, &f.connection), None);
        f.images.received(hash, &wanted, &f.connection);
        assert!(f.cached(&hash));
        assert_eq!(f.announced(), [hash]);

        // The answer is taken once: sending it again, or sending it for a fetch the server
        // said it couldn't answer, does nothing.
        f.images.received(hash, &wanted, &f.connection);
        assert!(f.announced().is_empty());
        assert_eq!(f.images.want(other, &f.connection), Some(ClientMsg::FetchImage { hash: other }));
        f.images.unavailable(other, &f.connection);
        f.images.received(other, &pushed, &f.connection);
        assert!(!f.cached(&other));
        assert!(f.announced().is_empty());
        assert!(f.sent.try_recv().is_err(), "want returns its fetch, it doesn't send it");
    }

    #[test]
    fn refuses_answers_that_arent_the_image_asked_for() {
        let mut f = Fixture::new("bad");
        let (real, fake) = (gif(1), gif(2));
        let hash = image::hash(&real);
        // The wrong bytes for the hash. The right ones may still come, so it's asked for again.
        assert!(f.images.want(hash, &f.connection).is_some());
        f.images.received(hash, &fake, &f.connection);
        assert!(!f.cached(&hash) && !f.cached(&image::hash(&fake)));
        assert!(f.images.want(hash, &f.connection).is_some());
        // An image that's over the limits, under its own hash.
        let mut huge = gif(3);
        huge[6..8].copy_from_slice(&8192u16.to_le_bytes());
        let hash = image::hash(&huge);
        assert!(f.images.want(hash, &f.connection).is_some());
        f.images.received(hash, &huge, &f.connection);
        assert!(!f.cached(&hash));
        assert!(f.announced().is_empty());
        // That file is what the hash names, so fetching it again would bring the same.
        assert_eq!(f.images.want(hash, &f.connection), None);
        f.images.reload(hash);
        assert!(f.sent.try_recv().is_err());
    }

    #[test]
    fn takes_answers_only_from_the_server_it_asked() {
        let f = Fixture::new("other-server");
        let bytes = gif(1);
        let hash = image::hash(&bytes);
        assert!(f.images.want(hash, &f.connection).is_some());
        // Another server knows the hash too. It can't answer for the one that was asked, nor
        // call the fetch off.
        let (other, _other_sent) = mpsc::unbounded_channel();
        f.images.received(hash, &gif(2), &other);
        f.images.received(hash, &bytes, &other);
        f.images.unavailable(hash, &other);
        assert!(!f.cached(&hash));
        assert!(f.announced().is_empty());
        f.images.received(hash, &bytes, &f.connection);
        assert!(f.cached(&hash));
        assert_eq!(f.announced(), [hash]);
    }

    #[test]
    fn sends_an_image_again_when_the_ui_wants_it_back() {
        let mut f = Fixture::new("reload");
        let bytes = gif(1);
        let hash = image::hash(&bytes);
        assert!(f.images.want(hash, &f.connection).is_some());
        f.images.received(hash, &bytes, &f.connection);
        assert_eq!(f.announced(), [hash]);
        // Mentioned again, it isn't sent again...
        assert_eq!(f.images.want(hash, &f.connection), None);
        assert!(f.announced().is_empty());
        // ...unless the UI says it let go of it.
        f.images.reload(hash);
        assert_eq!(f.announced(), [hash]);

        // Gone from the cache too, it's fetched from the server that mentioned it, once.
        std::fs::remove_file(f.dir.join(image::to_hex(&hash))).unwrap();
        f.images.reload(hash);
        f.images.reload(hash);
        assert_eq!(f.sent.try_recv().ok(), Some(ClientMsg::FetchImage { hash }));
        assert!(f.sent.try_recv().is_err());
        assert!(f.announced().is_empty());
        f.images.received(hash, &bytes, &f.connection);
        assert_eq!(f.announced(), [hash]);
        assert!(f.cached(&hash));

        // With that connection closed there's nobody to ask, until a server mentions it again.
        std::fs::remove_file(f.dir.join(image::to_hex(&hash))).unwrap();
        f.sent.close();
        f.images.reload(hash);
        let (again, mut sent) = mpsc::unbounded_channel();
        assert_eq!(f.images.want(hash, &again), Some(ClientMsg::FetchImage { hash }));
        assert!(sent.try_recv().is_err());
        // An image nobody has mentioned is nobody's to fetch.
        f.images.reload(image::hash(&gif(9)));
        assert!(f.announced().is_empty());
    }

    #[test]
    fn asks_again_when_the_connection_it_asked_has_closed() {
        let mut f = Fixture::new("closed");
        let bytes = gif(1);
        let hash = image::hash(&bytes);
        assert!(f.images.want(hash, &f.connection).is_some());
        // Another server mentions it meanwhile: one fetch is enough.
        let (other, _other_sent) = mpsc::unbounded_channel();
        assert_eq!(f.images.want(hash, &other), None);
        // The first connection ends without answering, so the next mention fetches it.
        f.sent.close();
        assert_eq!(f.images.want(hash, &other), Some(ClientMsg::FetchImage { hash }));
        assert_eq!(f.images.want(hash, &other), None);
        f.images.received(hash, &bytes, &other);
        assert_eq!(f.announced(), [hash]);
    }

    /// Pictures are wanted on one thread while they arrive on another.
    #[test]
    fn one_that_is_arriving_isnt_asked_for_again() {
        let f = Fixture::new("arriving");
        let (other, _other_sent) = mpsc::unbounded_channel();
        for n in 0..200 {
            let bytes = gif(n);
            let hash = image::hash(&bytes);
            assert!(f.images.want(hash, &f.connection).is_some());
            std::thread::scope(|s| {
                s.spawn(|| f.images.received(hash, &bytes, &f.connection));
                while f.events.lock().unwrap().is_empty() {
                    assert_eq!(f.images.want(hash, &other), None, "asked again for {n}");
                }
            });
            assert_eq!(f.announced(), [hash]);
        }
    }

    #[test]
    fn local_pictures_are_announced_once() {
        let f = Fixture::new("local");
        let bytes = gif(1);
        let hash = f.images.store_local(&bytes).unwrap();
        assert_eq!(f.announced(), [hash]);
        f.images.announce_local(hash);
        assert!(f.announced().is_empty());
        assert_eq!(f.images.bytes(&hash), Some(bytes));
        // A server that mentions it has nothing to send.
        assert_eq!(f.images.want(hash, &f.connection), None);
    }

    #[test]
    fn bookkeeping_starts_over_when_full() {
        let f = Fixture::new("full");
        let hash = |n: usize| {
            let mut h = [0u8; 32];
            h[..8].copy_from_slice(&(n as u64).to_le_bytes());
            h
        };
        for n in 0..MAX_TRACKED + 10 {
            assert!(f.images.want(hash(n), &f.connection).is_some());
        }
        assert!(f.images.requested.lock().unwrap().len() <= MAX_TRACKED);
        assert!(f.images.sources.lock().unwrap().len() <= MAX_TRACKED);
    }
}
