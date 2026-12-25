//! Soundboard clips (see [`fireside_proto::sound`]): cached on disk, decoded the first time
//! they play, and fetched from the servers that list them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fireside_audio::Source;
use fireside_proto::{ClientMsg, ImageHash, image};

use crate::rt::Instant;
use crate::store::ImageStore;

/// A sound someone plays while its clip is still on its way plays when it arrives, unless that
/// takes longer than this.
const WAIT_AT_MOST: Duration = Duration::from_secs(2);

/// A clip as 48 kHz interleaved stereo.
pub(crate) type Pcm = Arc<[f32]>;

pub(crate) struct Sounds {
    store: ImageStore,
    /// Clips that have played, ready to play again.
    decoded: Mutex<HashMap<ImageHash, Pcm>>,
    /// Sounds to play once their clip arrives: which, from whom, and until when.
    waiting: Mutex<Vec<(ImageHash, Option<Source>, Instant)>>,
}

impl Sounds {
    pub fn new(store: ImageStore) -> Self {
        Self { store, decoded: Mutex::default(), waiting: Mutex::default() }
    }

    /// The clip, ready to play, if this client has it.
    pub fn pcm(&self, clip: ImageHash) -> Option<Pcm> {
        if let Some(pcm) = self.decoded.lock().unwrap().get(&clip) {
            return Some(pcm.clone());
        }
        let pcm: Pcm = fireside_audio::sound::decode(&self.store.get(&clip)?)?.into();
        self.decoded.lock().unwrap().insert(clip, pcm.clone());
        Some(pcm)
    }

    /// The message that fetches `clip`, unless it's cached and intact. Asked again even if a fetch
    /// is on its way, since that one's connection may have ended.
    pub fn want(&self, clip: ImageHash) -> Option<ClientMsg> {
        let cached = self.decoded.lock().unwrap().contains_key(&clip) || self.store.get(&clip).is_some();
        (!cached).then_some(ClientMsg::FetchSound { hash: clip })
    }

    /// The bytes this browser saved for `clip` on an earlier visit, if any and intact.
    #[cfg(web)]
    pub async fn saved(&self, clip: &ImageHash) -> Option<Vec<u8>> {
        self.store.saved(clip).await
    }

    /// The clip, to play now, if this client has it. Otherwise it plays when it arrives, if
    /// that's soon.
    pub fn pcm_or_wait(&self, clip: ImageHash, from: Option<Source>) -> Option<Pcm> {
        // Held while looking: the clip may be arriving on another stream right now, and is kept
        // before `received` looks for who's waiting.
        let mut waiting = self.waiting.lock().unwrap();
        let pcm = self.pcm(clip);
        if pcm.is_none() {
            let now = Instant::now();
            waiting.retain(|(_, _, until)| *until > now);
            waiting.push((clip, from, now + WAIT_AT_MOST));
        }
        pcm
    }

    /// A server answered a fetch. Keeps the clip if it's what was asked for, and returns the
    /// sounds that were waiting for it. Clips are decoded only to play: a full soundboard decoded
    /// would take about 90 MB.
    pub fn received(&self, clip: ImageHash, bytes: Option<&[u8]>) -> Vec<(Pcm, Option<Source>)> {
        let bytes = bytes.filter(|bytes| {
            let good = fireside_proto::sound::validate(bytes) == Ok(clip);
            if !good {
                tracing::warn!("server sent a bad sound for {}", image::to_hex(&clip));
            } else if let Err(e) = self.store.put(bytes) {
                tracing::warn!("caching a sound: {e:#}");
            }
            good
        });
        let waiting: Vec<_> = {
            let mut waiting = self.waiting.lock().unwrap();
            let now = Instant::now();
            let (mine, rest) = waiting.drain(..).filter(|(_, _, until)| *until > now).partition(|(c, ..)| *c == clip);
            *waiting = rest;
            mine
        };
        let Some(bytes) = bytes.filter(|_| !waiting.is_empty()) else { return Vec::new() };
        let Some(pcm) = fireside_audio::sound::decode(bytes).map(Pcm::from) else { return Vec::new() };
        self.decoded.lock().unwrap().insert(clip, pcm.clone());
        waiting.into_iter().map(|(_, from, _)| (pcm.clone(), from)).collect()
    }
}

#[cfg(all(test, not(web)))]
mod tests {
    use super::*;

    fn clip() -> Vec<u8> {
        // A CELT 20 ms packet of silence.
        fireside_proto::sound::pack([&[31 << 3, 0xff, 0xfe][..]])
    }

    #[test]
    fn caches_clips_and_plays_what_waited() {
        let dir = std::env::temp_dir().join(format!("fireside-test-sounds-{}", std::process::id()));
        let sounds = Sounds::new(ImageStore::sounds(dir.clone()));
        let bytes = clip();
        let hash = image::hash(&bytes);
        assert!(sounds.pcm(hash).is_none());
        assert_eq!(sounds.want(hash), Some(ClientMsg::FetchSound { hash }));

        let from = Source { server: 1, session: 2 };
        assert!(sounds.pcm_or_wait(hash, Some(from)).is_none());
        // Something else, or not a clip at all, plays nothing.
        assert!(sounds.received([9; 32], Some(&bytes)).is_empty());
        let played = sounds.received(hash, Some(&bytes));
        assert_eq!(played.len(), 1);
        assert_eq!(played[0].1, Some(from));
        assert_eq!(played[0].0.len(), 960 * 2);
        assert!(sounds.received(hash, Some(&bytes)).is_empty(), "nothing waiting any more");
        assert!(sounds.pcm_or_wait(hash, Some(from)).is_some());
        assert!(sounds.received(hash, Some(&bytes)).is_empty(), "played at once, not again when it comes");

        // One nobody is waiting for is kept but not decoded until it plays.
        let other = fireside_proto::sound::pack([&[31 << 3, 0xff, 0xfd][..]]);
        let other_hash = image::hash(&other);
        assert!(sounds.received(other_hash, Some(&other)).is_empty());
        assert_eq!(sounds.want(other_hash), None);
        assert!(!sounds.decoded.lock().unwrap().contains_key(&other_hash));
        assert!(sounds.pcm(other_hash).is_some());

        // Cached on disk for next time.
        let again = Sounds::new(ImageStore::sounds(dir.clone()));
        assert_eq!(again.want(hash), None);
        assert!(again.pcm(hash).is_some());

        // One whose file is damaged is fetched again, and plays from then on.
        std::fs::write(dir.join(image::to_hex(&hash)), [0; 8]).unwrap();
        let damaged = Sounds::new(ImageStore::sounds(dir.clone()));
        assert_eq!(damaged.want(hash), Some(ClientMsg::FetchSound { hash }));
        damaged.received(hash, Some(&bytes));
        assert_eq!(damaged.want(hash), None);
        assert!(damaged.pcm(hash).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
}
