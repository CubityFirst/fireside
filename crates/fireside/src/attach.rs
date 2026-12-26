//! Files on messages: the ones waiting in the message box, the ones on their way out, and the
//! pictures and files of messages on screen. The core moves the bytes
//! ([`fireside_core::files`]); drawing is in `ui/attachments.rs`.
//!
//! Attaching a file only reads it into memory. Nothing is uploaded until the message is sent.
//!
//! Pictures load by themselves once they scroll into view, from the server their message is on,
//! so nobody else learns you looked. They're decoded within the same limits as linked images
//! ([`crate::ui::embeds::DECODE_LIMITS`]), at the size they're drawn, and only so many are kept.
//! One that came with a preview loads that instead, and the file itself only if that's no good.
//! The files they came from are kept too, in memory and within [`MAX_ORIGINAL_BYTES`], so opening
//! or saving one doesn't download it again.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use fireside_core::dm::{DmMessage, MessageId as DmId};
use fireside_core::files::{self, FileCommand, FileEvent, FileKey, JobId, OutgoingFile, Place, Post, Source};
use fireside_core::{Command, ServerEvent};
use fireside_proto::attachment::{
    self, MAX_FILE_BYTES, MAX_NAME, MAX_PER_MESSAGE, MAX_PREVIEW_SIDE, UNKNOWN_TYPE, clean_media_type, clean_name,
    is_picture, size_label,
};
use fireside_proto::automod::{HeldOutcome, HeldReview};
use fireside_proto::dm::{DmAttachment, DmPreview};
use fireside_proto::image::{ImageFormat, sniff};
use fireside_proto::{ChannelId, Permissions, RoleId, ServerMsg, TextMessage};
use rune::{ClipboardContent, FileDialogOptions, FileHandle, ImageLimits, SurfaceFit, TextEdit, Tx};

use crate::compose::Target;
use crate::files::{Incoming, Read};
use crate::photo_previews;
use crate::replies::ReplyDraft;
use crate::state::{Page, State, Status};
use crate::ui::embeds;

/// Pictures larger than this wait for a click before they load, unless they have a preview.
pub const AUTO_LOAD_BYTES: u64 = 8 * 1024 * 1024;

/// Most memory the files waiting in message boxes and on their way out may take together.
const MAX_HELD_BYTES: u64 = 256 * 1024 * 1024;

/// Most pictures kept decoded, and the memory they may take, besides those on screen.
const MAX_PICTURES: usize = 200;
const MAX_PICTURE_BYTES: usize = 128 * 1024 * 1024;

/// Most memory the files of the pictures in chat may take, besides the decoded pictures. Room for at
/// least eight that loaded by themselves, or dozens of ordinary screenshots, for half of what the
/// decoded ones may take.
const MAX_ORIGINAL_BYTES: usize = 64 * 1024 * 1024;

/// The largest a picture opened from the chat is decoded, in points, and pixels to the point.
const VIEWER_SIZE: [f32; 2] = [1600.0, 1000.0];
const VIEWER_SCALE: f32 = 2.0;

/// How large the file of a preview may say it is.
const PREVIEW_LIMITS: ImageLimits = embeds::DECODE_LIMITS
    .with_max_side(MAX_PREVIEW_SIDE)
    .with_max_pixels(MAX_PREVIEW_SIDE as u64 * MAX_PREVIEW_SIDE as u64);

/// A message box: a channel's (server bookmark id, channel) or a conversation's (peer UID).
/// Files stay with the one they were added to, so switching channels can't post them elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Spot {
    Channel(u64, ChannelId),
    Dm(String),
}

/// A file waiting in a message box.
#[derive(Clone)]
pub struct Draft {
    pub file: OutgoingFile,
    /// The picture, if it is one.
    pub preview: Option<rune::Image>,
}

/// Where a message with files has got to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// `sent` of `total` bytes are on the server.
    Sending { sent: u64, total: u64 },
    /// You asked to stop it, and the core hasn't said yet whether that came in time.
    Stopping,
    /// The files are there and the server has been asked to post the message.
    Posting,
    /// Nothing was posted, and why.
    Failed(String),
}

enum What {
    Post {
        pings: Vec<String>,
        role_pings: Vec<RoleId>,
        reply: Option<ReplyDraft>,
        /// The `@` picks its text was written with, for writing on.
        chosen: Vec<(String, Target)>,
    },
    Dm {
        reply: Option<DmId>,
    },
}

/// A message with files on its way out.
pub struct Outgoing {
    pub job: JobId,
    pub spot: Spot,
    pub files: Vec<Draft>,
    pub body: String,
    pub stage: Stage,
    /// It's a voice message, on its own.
    voice: bool,
    what: What,
}

/// A picture on a message.
pub enum Shown {
    Loading,
    /// Handed to Rune's image cache; it may still be decoding.
    Ready(rune::Image),
    Failed(String),
}

struct Picture {
    source: Source,
    /// Its preview, if it came with one.
    preview: Option<Source>,
    /// It's shown from that, or going to be.
    by_preview: bool,
    /// Someone asked for it, so without a preview the file loads however large it is.
    asked: bool,
    shown: Shown,
    /// The file as it was downloaded, for opening or saving it. See [`State::original`].
    original: Option<Arc<[u8]>>,
    /// Whether to keep the file when it arrives. Not if it may have been asked for before
    /// [`Attach::drop_originals`]: asking again joins a download that's under way.
    keep: bool,
    /// It was in sight when last heard of. See [`Attach::on_screen`].
    seen: bool,
    /// The view pass that last drew it.
    drawn: Cell<u64>,
    /// When it last came into sight or left it, arrived, or was opened or saved, by
    /// [`Attach::clock`].
    used: u64,
}

impl Picture {
    /// What it's shown from.
    fn loads(&self) -> &Source {
        self.preview.as_ref().filter(|_| self.by_preview).unwrap_or(&self.source)
    }

    /// Whether it's waiting for the file `key`.
    fn awaits(&self, key: &FileKey) -> bool {
        matches!(self.shown, Shown::Loading) && self.loads().key() == *key
    }
}

/// A picture opened to fill the window.
pub struct Viewer {
    pub source: Source,
    pub name: String,
    pub shown: Shown,
    /// The small one from the chat, to show until it's here.
    pub meanwhile: Option<rune::Image>,
    /// How much of it is here.
    pub received: u64,
}

/// A file being saved.
struct Saving {
    to: FileHandle,
    received: u64,
}

#[derive(Default)]
pub struct Attach {
    drafts: HashMap<Spot, Vec<Draft>>,
    /// Files being read from disk, by message box.
    reading: HashMap<Spot, usize>,
    /// Why a file wasn't attached, shown over the message box.
    problems: HashMap<Spot, String>,
    pub outgoing: Vec<Outgoing>,
    last_job: JobId,
    /// Goes up with every identity: what was asked for or being read for an older one is dropped.
    identity: u64,
    pictures: HashMap<FileKey, Picture>,
    clock: u64,
    /// Counts view passes.
    view: Cell<u64>,
    pub viewer: Option<Viewer>,
    saving: HashMap<FileKey, Saving>,
    saved: HashSet<FileKey>,
    /// Files are being dragged over the chat.
    pub drop_over: bool,
}

/// A file on a message, as the chat draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub source: Source,
    pub name: String,
    pub media_type: String,
    /// A small copy of the picture it is, to show in the chat.
    pub preview: Option<Source>,
}

impl Item {
    pub fn of_channel(server: u64, m: &TextMessage) -> Vec<Self> {
        let item = |a: &fireside_proto::Attachment| Self {
            source: Source::Channel { server, id: a.id, size: a.size },
            name: clean_name(&a.name),
            media_type: a.media_type.clone(),
            preview: a.preview.filter(|p| p.acceptable(a.size)).map(|p| Source::Channel {
                server,
                id: p.id,
                size: p.size,
            }),
        };
        m.attachments.iter().take(MAX_PER_MESSAGE).map(item).collect()
    }

    pub fn of_dm(peer: &str, m: &DmMessage) -> Vec<Self> {
        let item = |a: &DmAttachment| Self {
            source: Source::Dm { peer: peer.to_owned(), file: a.clone() },
            name: clean_name(&a.name),
            media_type: a.media_type.clone(),
            preview: a.preview.as_ref().map(|p| Source::Dm { peer: peer.to_owned(), file: preview_file(p) }),
        };
        m.attachments.iter().take(MAX_PER_MESSAGE).map(item).collect()
    }

    pub fn is_picture(&self) -> bool {
        is_picture(&self.media_type)
    }
}

/// A direct message's preview, as the encrypted file it is.
fn preview_file(p: &DmPreview) -> DmAttachment {
    let (name, media_type) = (String::new(), UNKNOWN_TYPE.to_owned());
    DmAttachment { id: p.id, key: p.key, name, media_type, size: p.size, preview: None }
}

impl Attach {
    pub fn drafts(&self, spot: &Spot) -> &[Draft] {
        self.drafts.get(spot).map_or(&[], Vec::as_slice)
    }

    pub fn reading(&self, spot: &Spot) -> usize {
        self.reading.get(spot).copied().unwrap_or(0)
    }

    pub fn problem(&self, spot: &Spot) -> Option<&str> {
        self.problems.get(spot).map(String::as_str)
    }

    pub fn picture(&self, key: &FileKey) -> Option<&Shown> {
        self.pictures.get(key).map(|p| &p.shown)
    }

    /// [`Self::picture`], to draw it now.
    pub fn draw_picture(&self, key: &FileKey) -> Option<&Shown> {
        let p = self.pictures.get(key)?;
        p.drawn.set(self.view.get());
        Some(&p.shown)
    }

    /// Whether a picture is shown from its preview.
    pub fn by_preview(&self, key: &FileKey) -> bool {
        self.pictures.get(key).is_some_and(|p| p.by_preview)
    }

    /// The view is about to be built again.
    pub fn begin_view(&self) {
        self.view.set(self.view.get() + 1);
    }

    /// Whether a picture is in sight. One that's gone from the page altogether (another channel
    /// is open now) never hears that it left, but isn't drawn any more either.
    fn on_screen(&self, p: &Picture) -> bool {
        p.seen && p.drawn.get() == self.view.get()
    }

    /// How much of a file being saved is here.
    pub fn saving(&self, key: &FileKey) -> Option<u64> {
        self.saving.get(key).map(|s| s.received)
    }

    pub fn is_saved(&self, key: &FileKey) -> bool {
        self.saved.contains(key)
    }

    /// The memory the files of every message box and unsent message take.
    fn held(&self) -> u64 {
        let files = self.drafts.values().flatten().chain(self.outgoing.iter().flat_map(|o| &o.files));
        files.map(|d| d.file.bytes.len() as u64).sum()
    }

    fn take(&mut self, spot: &Spot) -> Vec<Draft> {
        self.problems.remove(spot);
        self.drafts.remove(spot).unwrap_or_default()
    }

    /// The message with files that `m` is, if it's one of ours that was waiting to be posted.
    pub fn job_of(&self, server: u64, m: &TextMessage) -> Option<JobId> {
        let spot = Spot::Channel(server, m.channel);
        let posted =
            |o: &&Outgoing| o.spot == spot && o.files.iter().all(|d| m.attachments.iter().any(|a| a.id == d.file.id));
        (!m.attachments.is_empty()).then(|| self.outgoing.iter().find(posted)).flatten().map(|o| o.job)
    }

    /// Lets go of the pictures seen longest ago when there are too many. Those on screen stay.
    fn trim(&mut self) {
        loop {
            let size = |p: &Picture| match &p.shown {
                Shown::Ready(image) => image.decoded_bytes(),
                _ => 0,
            };
            let bytes: usize = self.pictures.values().map(size).sum();
            if self.pictures.len() <= MAX_PICTURES && bytes <= MAX_PICTURE_BYTES {
                return;
            }
            let hidden = self.pictures.iter().filter(|(_, p)| !self.on_screen(p) && !matches!(p.shown, Shown::Loading));
            let Some(oldest) = hidden.min_by_key(|(_, p)| p.used).map(|(k, _)| k.clone()) else { return };
            self.pictures.remove(&oldest);
        }
    }

    /// Lets go of the files of `server`'s pictures, so it's asked for them again. Those of direct
    /// messages go too: it may have been the only server that had them.
    pub(crate) fn drop_originals(&mut self, server: u64) {
        let gone = |place: &Place| matches!(place, Place::Dm(_)) || *place == Place::Server(server);
        for (_, p) in self.pictures.iter_mut().filter(|(key, _)| gone(&key.place)) {
            (p.original, p.keep) = (None, false);
        }
    }

    /// Keeps the file a picture came from, letting go of others if they take too much together:
    /// those off screen first, then the ones used longest ago.
    fn keep_original(&mut self, key: &FileKey, bytes: &Arc<[u8]>) {
        if bytes.len() > MAX_ORIGINAL_BYTES {
            return;
        }
        let Some(p) = self.pictures.get_mut(key).filter(|p| p.keep) else { return };
        self.clock += 1;
        (p.original, p.used) = (Some(bytes.clone()), self.clock);
        loop {
            let held = self.pictures.iter().filter_map(|(k, p)| Some((k, p, p.original.as_ref()?.len())));
            if held.clone().map(|(.., len)| len).sum::<usize>() <= MAX_ORIGINAL_BYTES {
                return;
            }
            let oldest = held.filter(|(k, ..)| *k != key).min_by_key(|(_, p, _)| (self.on_screen(p), p.used));
            let Some(oldest) = oldest.map(|(k, ..)| k.clone()) else { return };
            if let Some(p) = self.pictures.get_mut(&oldest) {
                p.original = None;
            }
        }
    }
}

/// What a file is, for whoever gets it: a picture only if its bytes say so.
fn media_type(mime: Option<&str>, bytes: &[u8]) -> String {
    match sniff(bytes) {
        Some(ImageFormat::Png) => "image/png".into(),
        Some(ImageFormat::Jpeg) => "image/jpeg".into(),
        Some(ImageFormat::Webp) => "image/webp".into(),
        Some(ImageFormat::Gif) => "image/gif".into(),
        None => {
            let named = clean_media_type(mime.unwrap_or_default());
            if is_picture(&named) { UNKNOWN_TYPE.into() } else { named }
        }
    }
}

/// `name`, or `name-2`, `name-3`… if `taken` has it already.
fn unique_name(name: String, taken: &[Draft]) -> String {
    let free = |n: &str| !taken.iter().any(|d| d.file.name == n);
    if free(&name) {
        return name;
    }
    let (stem, ext) = match name.rfind('.') {
        // As `clean_name` has it, too long isn't an extension.
        Some(i) if i > 0 && name.len() - i <= 16 => name.split_at(i),
        _ => (name.as_str(), ""),
    };
    let numbered = |n: usize| {
        let end = format!("-{n}{ext}");
        // The number has to fit, or every try would come out the same.
        let stem = &stem[..stem.floor_char_boundary(MAX_NAME.saturating_sub(end.len()))];
        format!("{stem}{end}")
    };
    // More tries than there are names taken, so one is free.
    (2..=taken.len() + 2).map(numbered).find(|n| free(n)).unwrap_or(name)
}

impl State {
    // -----------------------------------------------------------------------------------------
    // Message boxes

    /// The message box of the channel on screen.
    pub fn channel_spot(&self) -> Option<Spot> {
        let server = self.current()?;
        Some(Spot::Channel(server.bookmark.id, server.text_channel?))
    }

    /// The message box of the open conversation.
    pub fn dm_spot(&self) -> Option<Spot> {
        self.dms.current().map(|c| Spot::Dm(c.contact.uid.clone()))
    }

    pub(crate) fn spot_on_screen(&self) -> Option<Spot> {
        match self.page {
            Page::Server => self.channel_spot(),
            Page::Dms => self.dm_spot(),
            _ => None,
        }
    }

    /// The largest file you may attach there, or why you can't.
    pub fn attach_limit(&self, spot: &Spot) -> Result<u64, &'static str> {
        const NO_FILES: &str = "This server doesn't take files.";
        match spot {
            Spot::Channel(server, channel) => {
                let server = self.servers.iter().find(|s| s.bookmark.id == *server);
                let Some(server) = server.filter(|s| s.status == Status::Online && s.channel(*channel).is_some())
                else {
                    return Err("You're not connected to that channel.");
                };
                let Some(limits) = server.takes_files() else { return Err(NO_FILES) };
                if !server.can_in(*channel, Permissions::SEND_MESSAGES | Permissions::ATTACH_FILES) {
                    return Err("You don't have permission to attach files in this channel.");
                }
                Ok(limits)
            }
            Spot::Dm(peer) => {
                let most = self.dm_servers(peer).filter_map(|s| s.takes_files()).max();
                most.ok_or("No server you share with them that you're connected to takes files.")
            }
        }
    }

    /// The paperclip: asks for files and attaches them to the message box on screen.
    pub fn pick_attachments(&mut self, tx: &mut Tx) {
        let Some(spot) = self.spot_on_screen() else { return };
        if let Err(why) = self.attach_limit(&spot) {
            self.attach.problems.insert(spot, why.into());
            return;
        }
        // Nothing here should turn up in Recent files because it was sent privately.
        let options = FileDialogOptions { title: "Attach files".into(), add_to_recent: false, ..Default::default() };
        let identity = self.attach.identity;
        tx.pick_files(options, move |s: &mut State, result, _| match result {
            _ if s.attach.identity != identity => {}
            Ok(Some(handles)) => s.attach_files(spot, handles.into_iter().map(Incoming::Handle).collect()),
            Ok(None) => {}
            Err(e) => s.picker_failed(e),
        });
    }

    /// Files dropped on the chat.
    pub fn drop_attachments(&mut self, handles: &[FileHandle]) {
        self.attach.drop_over = false;
        if let Some(spot) = self.spot_on_screen() {
            self.attach_files(spot, handles.iter().cloned().map(Incoming::Handle).collect());
        }
    }

    /// A paste into the message box. Takes files, and a copied picture (a screenshot) that came
    /// without text. True when there was one, so nothing else is pasted.
    pub fn paste_attachments(&mut self, content: &ClipboardContent) -> bool {
        let files = content.files().iter().map(|path| Incoming::Handle(FileHandle::from_path(path.clone())));
        let mut incoming: Vec<Incoming> = files.collect();
        if incoming.is_empty() {
            incoming = content.web_files().iter().cloned().map(Incoming::Web).collect();
        }
        // Copied text can bring a picture of itself (from a spreadsheet, say): the text wins.
        if incoming.is_empty()
            && content.text().trim().is_empty()
            && let Some(image) = content.image()
        {
            incoming.push(Incoming::Bytes { name: "image.png".into(), bytes: image.png().to_vec() });
        }
        if incoming.is_empty() {
            return false;
        }
        if let Some(spot) = self.spot_on_screen() {
            self.attach_files(spot, incoming);
        }
        true
    }

    /// Reads files and puts them in a message box, if they're allowed there.
    pub fn attach_files(&mut self, spot: Spot, mut incoming: Vec<Incoming>) {
        self.attach.problems.remove(&spot);
        let max = match self.attach_limit(&spot) {
            Ok(max) => max.min(MAX_FILE_BYTES),
            Err(why) => {
                self.attach.problems.insert(spot, why.into());
                return;
            }
        };
        let room = MAX_PER_MESSAGE.saturating_sub(self.attach.drafts(&spot).len() + self.attach.reading(&spot));
        if incoming.len() > room {
            self.attach.problems.insert(spot.clone(), too_many());
            incoming.truncate(room);
        }
        if incoming.is_empty() {
            return;
        }
        *self.attach.reading.entry(spot.clone()).or_default() += incoming.len();
        let identity = self.attach.identity;
        self.read_incoming(incoming, max, move |s, read| s.attach_read(identity, spot, max, read));
    }

    /// Files read for the message box of `identity`, which may not be in use any more.
    fn attach_read(&mut self, identity: u64, spot: Spot, max: u64, read: Vec<Result<Read, String>>) {
        if self.attach.identity != identity {
            return;
        }
        if let Some(n) = self.attach.reading.get_mut(&spot) {
            *n = n.saturating_sub(read.len());
            if *n == 0 {
                self.attach.reading.remove(&spot);
            }
        }
        // The channel may have gone while they were read.
        if let Err(why) = self.attach_limit(&spot) {
            if self.spot_on_screen().as_ref() == Some(&spot) {
                self.attach.problems.insert(spot, why.into());
            }
            return;
        }
        let mut previews = Vec::new();
        for file in read {
            match file.and_then(|f| self.add_draft(&spot, max, f)) {
                Ok(preview) => previews.extend(preview),
                Err(why) => {
                    self.attach.problems.insert(spot.clone(), why);
                }
            }
        }
        photo_previews::make(previews);
    }

    /// Puts a file in a message box. Returns what makes its preview, if it should have one.
    fn add_draft(&mut self, spot: &Spot, max: u64, read: Read) -> Result<Option<photo_previews::Job>, String> {
        let Read { name, mime, bytes } = read;
        let name = clean_name(&name);
        let size = bytes.len() as u64;
        if size > max {
            return Err(too_big(&name, size, max));
        }
        if self.attach.held() + size > MAX_HELD_BYTES {
            let most = size_label(MAX_HELD_BYTES);
            return Err(format!("{name} wasn't attached: files waiting to be sent can take {most} together."));
        }
        let drafts = self.attach.drafts(spot);
        if drafts.len() >= MAX_PER_MESSAGE {
            return Err(too_many());
        }
        let name = unique_name(name, drafts);
        let media_type = media_type(mime.as_deref(), &bytes);
        let bytes: Arc<[u8]> = bytes.into();
        let preview =
            self.image_cache.as_ref().filter(|_| is_picture(&media_type)).map(|c| embeds::decode(c, bytes.clone()));
        let (job, small) = photo_previews::wanted(&bytes).filter(|_| self.takes_previews(spot)).unzip();
        let file = OutgoingFile { id: files::new_id()?, name, media_type, bytes, preview: small };
        self.attach.drafts.entry(spot.clone()).or_default().push(Draft { file, preview });
        Ok(job)
    }

    /// Whether a preview could go there. A direct message's is a file like any other to servers.
    fn takes_previews(&self, spot: &Spot) -> bool {
        match spot {
            Spot::Channel(server, _) => {
                let server = self.servers.iter().find(|s| s.bookmark.id == *server);
                server.is_some_and(|s| s.supports(attachment::PREVIEWS_SINCE))
            }
            Spot::Dm(_) => true,
        }
    }

    /// The X on a file waiting in a message box.
    pub fn remove_draft(&mut self, spot: &Spot, id: fireside_proto::AttachmentId) {
        if let Some(list) = self.attach.drafts.get_mut(spot) {
            list.retain(|d| d.file.id != id);
            if list.is_empty() {
                self.attach.drafts.remove(spot);
            }
        }
        self.attach.problems.remove(spot);
    }

    pub fn dismiss_attach_problem(&mut self, spot: &Spot) {
        self.attach.problems.remove(spot);
    }

    /// Whether a message box has files that can go out now. With files still being read, or that
    /// may not be sent there any more, `Err`: the message waits (and says why if it's the latter).
    pub fn files_ready(&mut self, spot: &Spot) -> Result<bool, ()> {
        if self.attach.reading(spot) > 0 {
            return Err(());
        }
        if self.attach.drafts(spot).is_empty() {
            return Ok(false);
        }
        self.attach_limit(spot).map(|_| true).map_err(|why| {
            self.attach.problems.insert(spot.clone(), why.into());
        })
    }

    // -----------------------------------------------------------------------------------------
    // Sending

    /// Uploads the files in a channel's message box and posts a message with them. `reply` is what
    /// the message box was answering.
    pub fn post_with_files(&mut self, server: u64, post: Post, reply: Option<ReplyDraft>) {
        let Post { channel, body, pings, role_pings, .. } = post;
        let chosen = self.chosen_pings.clone();
        self.start_job(Spot::Channel(server, channel), body, What::Post { pings, role_pings, reply, chosen });
    }

    /// Encrypts and uploads the files in a conversation's message box, and sends a message with
    /// them.
    pub fn send_dm_with_files(&mut self, peer: String, body: String, reply: Option<DmId>) {
        self.start_job(Spot::Dm(peer), body, What::Dm { reply });
    }

    fn start_job(&mut self, spot: Spot, body: String, what: What) {
        let files = self.attach.take(&spot);
        self.send_files(spot, files, false, body, what);
    }

    fn send_files(&mut self, spot: Spot, files: Vec<Draft>, voice: bool, body: String, what: What) {
        self.attach.last_job += 1;
        let job = self.attach.last_job;
        self.attach.outgoing.push(Outgoing { job, spot, files, body, stage: Stage::Posting, voice, what });
        self.run_job(job);
    }

    /// Sends a voice message from the message box on screen, answering what that answers. The
    /// rest of what's in it stays.
    pub(crate) fn post_voice(&mut self, spot: &Spot, file: Draft) {
        let what = match spot {
            Spot::Channel(..) => {
                let reply = self.current_reply().cloned();
                let (_, answered) = self.take_reply();
                What::Post { pings: answered.into_iter().collect(), role_pings: Vec::new(), reply, chosen: Vec::new() }
            }
            Spot::Dm(_) => {
                let reply = self.current_dm_reply();
                self.cancel_dm_reply();
                What::Dm { reply }
            }
        };
        self.send_files(spot.clone(), vec![file], true, String::new(), what);
        if matches!(spot, Spot::Channel(..)) {
            // Sent from further back: go to where it lands.
            self.show_latest();
        }
    }

    fn run_job(&mut self, job: JobId) {
        let Some(o) = self.attach.outgoing.iter_mut().find(|o| o.job == job) else { return };
        o.stage = Stage::Sending { sent: 0, total: o.files.iter().map(|d| d.file.bytes.len() as u64).sum() };
        let files = o.files.iter().map(|d| d.file.clone()).collect();
        let body = o.body.clone();
        let command = match (&o.spot, &o.what) {
            (Spot::Channel(server, channel), What::Post { pings, role_pings, reply, .. }) => FileCommand::Post {
                job,
                server: *server,
                post: Post {
                    channel: *channel,
                    body,
                    pings: pings.clone(),
                    role_pings: role_pings.clone(),
                    reply_to: reply.as_ref().map(|r| r.message),
                },
                files,
            },
            (Spot::Dm(peer), What::Dm { reply }) => {
                FileCommand::Dm { job, peer: peer.clone(), body, reply: *reply, files }
            }
            _ => return,
        };
        self.command(Command::File(command));
    }

    /// Tries a message whose files didn't make it again. As when it was first sent, a channel that
    /// shows older messages goes back to its latest, where this one will be.
    pub fn retry_job(&mut self, job: JobId) {
        let failed = |o: &&Outgoing| o.job == job && matches!(o.stage, Stage::Failed(_));
        let Some(spot) = self.attach.outgoing.iter().find(failed).map(|o| o.spot.clone()) else { return };
        self.run_job(job);
        if matches!(spot, Spot::Channel(..)) && self.spot_on_screen() == Some(spot) {
            self.show_latest();
        }
    }

    /// Asks to stop sending a message, to put it back in its message box. It may be going out
    /// just now, so nothing is put back until the core says it isn't ([`Self::put_back`]).
    pub fn take_back_job(&mut self, job: JobId) {
        let sending = |o: &&mut Outgoing| o.job == job && matches!(o.stage, Stage::Sending { .. });
        let Some(o) = self.attach.outgoing.iter_mut().find(sending) else { return };
        o.stage = Stage::Stopping;
        self.command(Command::File(FileCommand::Stop(job)));
    }

    /// Puts a message that was stopped back in its message box, before anything already there and
    /// answering what it answered. One that doesn't go together with what's there now is kept as
    /// it was, to try again or discard.
    fn put_back(&mut self, job: JobId) {
        let stopping = |o: &Outgoing| o.job == job && o.stage == Stage::Stopping;
        let Some(i) = self.attach.outgoing.iter().position(stopping) else { return };
        let mut o = self.attach.outgoing.remove(i);
        for d in &mut o.files {
            // Servers are still forgetting them under the old ones.
            if let Ok(id) = files::new_id() {
                d.file.id = id;
            }
        }
        let why = self.cant_go_back(&o).or_else(|| {
            let kept = !o.voice || o.files.first().is_some_and(|d| self.keep_again(&o.spot, &d.file));
            (!kept).then(|| "you stopped it, and there's another voice message here now.".to_owned())
        });
        if let Some(why) = why {
            o.stage = Stage::Failed(why);
            // A new job, so nothing still to come about the stopped one is taken for its.
            self.attach.last_job += 1;
            o.job = self.attach.last_job;
            self.attach.outgoing.push(o);
            return;
        }
        // Links to channels stay links, in what's there now too.
        let links = self.current().map(|s| s.links()).filter(|_| matches!(o.spot, Spot::Channel(..)));
        let field = if matches!(o.spot, Spot::Dm(_)) { &self.dms.draft } else { &self.draft };
        if !o.body.is_empty() {
            let typed = links.map_or_else(|| field.text.clone(), |l| l.typed(field));
            let text = if typed.trim().is_empty() { o.body } else { format!("{}\n{typed}", o.body) };
            let text = links.map_or_else(|| TextEdit::new(&text), |l| l.field(&text));
            *(if matches!(o.spot, Spot::Dm(_)) { &mut self.dms.draft } else { &mut self.draft }) = text;
        }
        match (&o.spot, o.what) {
            (_, What::Post { reply, chosen, .. }) => {
                self.replies.to = reply.or(self.replies.to.take());
                self.chosen_pings.extend(chosen);
            }
            (Spot::Dm(peer), What::Dm { reply: Some(id) }) => self.replies.dm = Some((peer.clone(), id)),
            _ => {}
        }
        if !o.voice {
            self.attach.drafts.entry(o.spot).or_default().splice(0..0, o.files);
        }
    }

    /// Why a message can't go back in its message box without losing something of one of them.
    fn cant_go_back(&self, o: &Outgoing) -> Option<String> {
        if self.spot_on_screen().as_ref() != Some(&o.spot) {
            return Some("you stopped it.".into());
        }
        if !o.voice
            && o.files.len() + self.attach.drafts(&o.spot).len() + self.attach.reading(&o.spot) > MAX_PER_MESSAGE
        {
            return Some(format!(
                "you stopped it, and with the files in the message box now it would have more than {MAX_PER_MESSAGE}."
            ));
        }
        if let (Spot::Channel(_, channel), What::Post { reply: Some(was), .. }) = (&o.spot, &o.what)
            && self.current().is_none_or(|s| s.message(*channel, was.message).is_none())
        {
            // The message box only answers what's loaded, so it would go out as no reply at all.
            return Some("you stopped it, and the message it replies to isn't loaded here now.".into());
        }
        let other_reply = match (&o.spot, &o.what) {
            (_, What::Post { reply: Some(was), .. }) => {
                let now = self.replies.to.as_ref();
                now.is_some_and(|now| (now.server, now.channel) == (was.server, was.channel) && now != was)
            }
            (Spot::Dm(peer), What::Dm { reply: Some(was) }) => {
                self.replies.dm.as_ref().is_some_and(|(to, now)| to == peer && now != was)
            }
            _ => false,
        };
        other_reply.then(|| "you stopped it, and the message box has another reply in it now.".into())
    }

    /// Forgets a message that couldn't be sent.
    pub fn discard_job(&mut self, job: JobId) {
        let Some(i) = self.attach.outgoing.iter().position(|o| o.job == job) else { return };
        self.command(Command::File(FileCommand::Cancel(job)));
        self.slow_mode.forget_job(job);
        self.attach.outgoing.remove(i);
    }

    pub(crate) fn fail_job(&mut self, job: JobId, why: String) {
        if let Some(o) = self.attach.outgoing.iter_mut().find(|o| o.job == job) {
            o.stage = Stage::Failed(why);
        }
        self.slow_mode.forget_job(job);
    }

    /// Fails every message on `server` that's waiting to be posted.
    fn fail_posting(&mut self, server: u64, why: &str) {
        let posting = |o: &&Outgoing| o.stage == Stage::Posting && matches!(o.spot, Spot::Channel(s, _) if s == server);
        let jobs: Vec<JobId> = self.attach.outgoing.iter().filter(posting).map(|o| o.job).collect();
        jobs.into_iter().for_each(|job| self.fail_job(job, why.to_owned()));
    }

    // -----------------------------------------------------------------------------------------
    // What the core and servers say

    pub fn apply_file(&mut self, event: FileEvent) {
        match event {
            FileEvent::Sending { job, sent, total } => {
                if let Some(o) = self.attach.outgoing.iter_mut().find(|o| o.job == job)
                    && matches!(o.stage, Stage::Sending { .. })
                {
                    o.stage = Stage::Sending { sent, total };
                }
            }
            FileEvent::Sent(job) => {
                let Some(i) = self.attach.outgoing.iter().position(|o| o.job == job) else { return };
                match self.attach.outgoing[i].spot {
                    // Shown until the server says it's posted, in case it refuses.
                    Spot::Channel(server, channel) => {
                        self.attach.outgoing[i].stage = Stage::Posting;
                        self.slow_mode.sent_files((server, channel), job, crate::slow_mode::now_ms());
                    }
                    // It's in the conversation now, queued or not.
                    Spot::Dm(_) => {
                        self.attach.outgoing.remove(i);
                    }
                }
            }
            FileEvent::Stopped(job) => self.put_back(job),
            FileEvent::Failed { job, why } => {
                if self.attach.outgoing.iter().any(|o| o.job == job && o.stage == Stage::Stopping) {
                    // Nothing went out, which is what stopping it was for.
                    self.put_back(job);
                } else {
                    self.fail_job(job, sentence(&why));
                }
            }
            FileEvent::Fetching { key, received, .. } => {
                if let Some(v) = self.attach.viewer.as_mut().filter(|v| v.source.key() == key) {
                    v.received = received;
                }
                if let Some(saving) = self.attach.saving.get_mut(&key) {
                    saving.received = received;
                }
            }
            FileEvent::Fetched { key, result } => self.fetched(key, result),
        }
    }

    /// Before a server's event is applied: messages of yours it has posted or refused.
    pub(crate) fn attach_event(&mut self, index: usize, event: &ServerEvent) {
        let server = self.servers[index].bookmark.id;
        let messages: &[TextMessage] = match event {
            ServerEvent::Message(ServerMsg::Text(m)) => std::slice::from_ref(m),
            // Taken, though not everyone sees it yet.
            ServerEvent::Message(ServerMsg::MessageHeld(held)) => std::slice::from_ref(&held.message),
            ServerEvent::Message(
                ServerMsg::History { messages, .. }
                | ServerMsg::HistoryBefore { messages, .. }
                | ServerMsg::HistoryAround { messages, .. },
            ) => messages,
            // Errors don't say what they're about. If it's about something else, the message
            // turning up settles it.
            ServerEvent::Message(ServerMsg::Error { message }) => {
                return self.fail_posting(server, &sentence(message));
            }
            // Direct messages were turned off there.
            ServerEvent::Message(ServerMsg::ServerUpdated(info)) if !info.direct_messages => {
                return self.attach.drop_originals(server);
            }
            ServerEvent::Disconnected { .. } => {
                self.attach.drop_originals(server);
                return self.fail_posting(server, "The connection was lost before the server answered.");
            }
            _ => return,
        };
        for m in messages.iter().filter(|m| m.author_uid == self.me.uid) {
            if let Some(job) = self.attach.job_of(server, m) {
                self.attach.outgoing.retain(|o| o.job != job);
                self.command(Command::File(FileCommand::Posted(job)));
            }
        }
    }

    /// After a server's event: lets go of what belongs to channels and messages that are gone,
    /// and tries failed pictures again once there's a new connection.
    pub(crate) fn attach_after(&mut self, server: u64, connected: bool) {
        self.forget_spots(server);
        if !connected {
            return self.forget_files(server);
        }
        // What you may see there can have changed.
        self.attach.drop_originals(server);
        let mut again = Vec::new();
        let view = self.attach.view.get();
        self.attach.pictures.retain(|key, p| {
            let on_screen = p.seen && p.drawn.get() == view;
            let place = matches!(&key.place, Place::Server(s) if *s == server) || matches!(key.place, Place::Dm(_));
            if place && matches!(p.shown, Shown::Failed(_)) {
                if on_screen {
                    again.push((p.source.clone(), p.preview.clone(), p.asked));
                }
                return on_screen;
            }
            true
        });
        again.iter().for_each(|(source, preview, asked)| self.load_picture(source, preview.as_ref(), *asked));
    }

    /// Whether to run [`Self::attach_after`] after an event, and whether it's a new connection.
    pub(crate) fn attach_scan(event: &ServerEvent) -> Option<bool> {
        match event {
            ServerEvent::Connected { .. } => Some(true),
            ServerEvent::Message(
                ServerMsg::MessageDeleted { .. }
                | ServerMsg::ChannelsUpdated(_)
                | ServerMsg::History { .. }
                | ServerMsg::HistoryAround { .. }
                | ServerMsg::HeldMessages(_)
                // One that was approved is a message next, with the same files.
                | ServerMsg::HeldReviewed(HeldReview { outcome: HeldOutcome::Declined | HeldOutcome::Removed, .. }),
            ) => Some(false),
            _ => None,
        }
    }

    /// Drops the files waiting in, and on their way to, channels that are gone.
    fn forget_spots(&mut self, server: u64) {
        let s = self.servers.iter().find(|s| s.bookmark.id == server);
        // While it's offline its channels aren't gone, only out of reach.
        let gone = |spot: &Spot| {
            matches!(spot, Spot::Channel(id, channel)
                if *id == server && s.is_none_or(|s| s.lost_chat(*channel)))
        };
        let jobs: Vec<JobId> = self.attach.outgoing.iter().filter(|o| gone(&o.spot)).map(|o| o.job).collect();
        let voice: Vec<Spot> = self.voice_messages.spots().filter(|spot| gone(spot)).cloned().collect();
        let a = &mut self.attach;
        a.drafts.retain(|spot, _| !gone(spot));
        a.problems.retain(|spot, _| !gone(spot));
        a.reading.retain(|spot, _| !gone(spot));
        jobs.into_iter().for_each(|job| self.discard_job(job));
        voice.iter().for_each(|spot| self.discard_voice(spot));
    }

    /// Drops the pictures of messages that are gone, or not loaded any more. A file being saved
    /// goes on unless the whole server went: you may just have moved to another part of the
    /// history, and if it was deleted its server says so.
    fn forget_files(&mut self, server: u64) {
        let s = self.servers.iter().find(|s| s.bookmark.id == server);
        let a = &mut self.attach;
        let on_messages: HashSet<_> = s
            .into_iter()
            .flat_map(|s| s.messages.values().chain(s.pins.values()).flatten().chain(s.automod.messages()))
            .flat_map(|m| &m.attachments)
            .map(|a| a.id)
            .collect();
        let kept = |key: &FileKey| key.place != Place::Server(server) || on_messages.contains(&key.id);
        let mut stop: Vec<FileKey> = Vec::new();
        a.pictures.retain(|key, p| {
            if !kept(key) && matches!(p.shown, Shown::Loading) {
                stop.push(p.loads().key());
            }
            kept(key)
        });
        if s.is_none() {
            stop.extend(a.saving.extract_if(|key, _| !kept(key)).map(|(key, _)| key));
        }
        if let Some(v) = a.viewer.take_if(|v| !kept(&v.source.key()))
            && matches!(v.shown, Shown::Loading)
        {
            stop.push(v.source.key());
        }
        // One that's still being saved isn't stopped along with its picture.
        stop.retain(|key| !a.saving.contains_key(key) && !a.pictures.values().any(|p| p.awaits(key)));
        a.saved.retain(kept);
        stop.into_iter().for_each(|key| self.command(Command::File(FileCommand::CancelFetch(key))));
        self.forget_voice_files(kept);
    }

    /// Drops everything about a server that was removed from the rail.
    pub(crate) fn forget_server_files(&mut self, server: u64) {
        self.forget_spots(server);
        self.forget_files(server);
        self.attach.drop_originals(server);
    }

    /// Drops everything, for another identity: files and conversations were the old one's.
    pub(crate) fn reset_files(&mut self) {
        // The core stopped every transfer. Job numbers go on, so its last events mean nothing.
        let Attach { last_job, identity, .. } = self.attach;
        self.attach = Attach { last_job, identity: identity + 1, ..Default::default() };
    }

    // -----------------------------------------------------------------------------------------
    // Files on messages

    pub(crate) fn wanted(&self, key: &FileKey) -> bool {
        self.voice_messages.wants(key)
            || self.attach.pictures.values().any(|p| p.awaits(key))
            || self.attach.saving.contains_key(key)
            || self.attach.viewer.as_ref().is_some_and(|v| matches!(v.shown, Shown::Loading) && v.source.key() == *key)
    }

    /// A picture came on screen, or left it.
    pub fn picture_seen(&mut self, source: &Source, preview: Option<&Source>, on_screen: bool) {
        self.attach.clock += 1;
        let (key, used) = (source.key(), self.attach.clock);
        if let Some(p) = self.attach.pictures.get_mut(&key) {
            (p.seen, p.used) = (on_screen, used);
            // Scrolled past before it got here: don't fetch what nobody's looking at.
            if !on_screen && matches!(p.shown, Shown::Loading) {
                let loading = p.loads().key();
                self.attach.pictures.remove(&key);
                if !self.wanted(&loading) {
                    self.command(Command::File(FileCommand::CancelFetch(loading)));
                }
            }
        } else if on_screen && (preview.is_some() || source.size() <= AUTO_LOAD_BYTES) {
            self.load_picture(source, preview, false);
        }
    }

    /// Loads a picture, by its preview if it has one. `asked` for one that's too big to load by
    /// itself, or that failed.
    pub fn load_picture(&mut self, source: &Source, preview: Option<&Source>, asked: bool) {
        self.attach.clock += 1;
        let picture = Picture {
            source: source.clone(),
            preview: preview.cloned(),
            by_preview: preview.is_some(),
            asked,
            shown: Shown::Loading,
            original: None,
            keep: !self.wanted(&source.key()),
            seen: true,
            drawn: self.attach.view.clone(),
            used: self.attach.clock,
        };
        let load = picture.loads().clone();
        self.attach.pictures.insert(source.key(), picture);
        self.command(Command::File(FileCommand::Fetch(load)));
    }

    /// A picture's preview didn't come, or isn't one: loads the file itself, as if it had none.
    pub fn preview_failed(&mut self, key: &FileKey, why: &str) {
        let Some(p) = self.attach.pictures.get_mut(key).filter(|p| p.by_preview) else { return };
        p.by_preview = false;
        if p.asked || p.source.size() <= AUTO_LOAD_BYTES {
            p.shown = Shown::Loading;
            let source = p.source.clone();
            self.command(Command::File(FileCommand::Fetch(source)));
        } else {
            p.shown = Shown::Failed(why.to_owned());
        }
    }

    /// The file of a picture in chat, if it's still held and could be downloaded again now: not
    /// while its server, or every one you share with the person, is out of reach.
    fn original(&mut self, source: &Source) -> Option<Arc<[u8]>> {
        let reachable = match source {
            Source::Channel { server, .. } => {
                self.servers.iter().any(|s| s.bookmark.id == *server && s.status == Status::Online)
            }
            Source::Dm { peer, .. } => self.dm_servers(peer).any(|s| s.supports(attachment::SINCE)),
        };
        // The same id with another key or size is another file.
        let p = self.attach.pictures.get_mut(&source.key()).filter(|p| reachable && p.source == *source)?;
        let bytes = p.original.clone()?;
        self.attach.clock += 1;
        p.used = self.attach.clock;
        Some(bytes)
    }

    /// Opens a picture as large as fits.
    pub fn open_picture(&mut self, item: &Item) {
        let held = self.original(&item.source);
        let shown = held.as_ref().map_or(Shown::Loading, |bytes| self.decode(bytes, VIEWER_SIZE, VIEWER_SCALE));
        let key = item.source.key();
        if !self.wanted(&key)
            && let Some(p) = self.attach.pictures.get_mut(&key)
        {
            p.keep = true;
        }
        let meanwhile = match self.attach.picture(&key) {
            Some(Shown::Ready(image)) if held.is_none() => Some(image.clone()),
            _ => None,
        };
        let (source, name) = (item.source.clone(), item.name.clone());
        self.attach.viewer = Some(Viewer { source, name, shown, meanwhile, received: 0 });
        if held.is_none() {
            self.command(Command::File(FileCommand::Fetch(item.source.clone())));
        }
    }

    pub fn close_picture(&mut self) {
        let Some(key) = self.attach.viewer.take().map(|v| v.source.key()) else { return };
        if !self.wanted(&key) {
            self.command(Command::File(FileCommand::CancelFetch(key)));
        }
    }

    /// Asks where to save a file, then downloads it there unless it's here already. Nothing is
    /// written until all of it is here and checked.
    pub fn save_attachment(&mut self, item: &Item, tx: &mut Tx) {
        let source = item.source.clone();
        let options = FileDialogOptions {
            title: "Save file".into(),
            file_name: Some(item.name.clone()),
            add_to_recent: false,
            ..Default::default()
        };
        let identity = self.attach.identity;
        tx.pick_save_file(options, move |s: &mut State, result, _| match result {
            _ if s.attach.identity != identity => {}
            Ok(Some(to)) => {
                let key = source.key();
                s.attach.saved.remove(&key);
                if let Some(bytes) = s.original(&source) {
                    return s.write_saved(key, to, &bytes);
                }
                s.attach.saving.insert(key, Saving { to, received: 0 });
                s.command(Command::File(FileCommand::Fetch(source)));
            }
            Ok(None) => {}
            Err(e) => s.picker_failed(e),
        });
    }

    pub fn cancel_save(&mut self, key: &FileKey) {
        self.attach.saving.remove(key);
        if !self.wanted(key) {
            self.command(Command::File(FileCommand::CancelFetch(key.clone())));
        }
    }

    fn write_saved(&mut self, key: FileKey, to: FileHandle, bytes: &[u8]) {
        let identity = self.attach.identity;
        self.write_download(to, bytes.to_vec(), move |s, written| s.saved(identity, key, written));
    }

    /// How writing a file went that `identity` saved, which may not be in use any more.
    fn saved(&mut self, identity: u64, key: FileKey, written: Result<String, String>) {
        match written {
            _ if self.attach.identity != identity => {}
            Ok(_) => {
                self.attach.saved.insert(key);
            }
            Err(e) => self.error = Some(format!("Couldn't save the file: {e}")),
        }
    }

    fn decode(&self, bytes: &Arc<[u8]>, size: [f32; 2], scale: f32) -> Shown {
        match &self.image_cache {
            Some(cache) if sniff(bytes).is_some() => Shown::Ready(cache.load_resized_with_limits(
                bytes.clone(),
                size,
                scale,
                SurfaceFit::Fit,
                embeds::DECODE_LIMITS,
            )),
            Some(_) => Shown::Failed("it isn't a picture".into()),
            None => Shown::Failed("pictures aren't available yet".into()),
        }
    }

    /// The preview of the picture `of` came, or didn't.
    fn preview_fetched(&mut self, of: &FileKey, result: &Result<Arc<[u8]>, String>) {
        let bytes = match result {
            Ok(bytes) if attachment::is_preview(bytes) => bytes,
            Ok(_) => return self.preview_failed(of, "its preview is damaged"),
            Err(why) => return self.preview_failed(of, why),
        };
        let shown = match &self.image_cache {
            Some(cache) => Shown::Ready(cache.load_resized_with_limits(
                bytes.clone(),
                [embeds::MAX_W, embeds::MAX_H],
                embeds::DECODE_SCALE,
                SurfaceFit::Fit,
                PREVIEW_LIMITS,
            )),
            None => Shown::Failed("pictures aren't available yet".into()),
        };
        if let Some(p) = self.attach.pictures.get_mut(of) {
            p.shown = shown;
        }
        self.attach.trim();
    }

    fn fetched(&mut self, key: FileKey, result: Result<Arc<[u8]>, String>) {
        self.voice_fetched(&key, &result);
        // Nobody's app names one preview for two pictures, but nothing stops a made-up one.
        let previewed = self.attach.pictures.iter().filter(|(_, p)| p.by_preview && p.awaits(&key));
        for of in previewed.map(|(of, _)| of.clone()).collect::<Vec<_>>() {
            self.preview_fetched(&of, &result);
        }
        if let Some(saving) = self.attach.saving.remove(&key) {
            match &result {
                Ok(bytes) => self.write_saved(key.clone(), saving.to, bytes),
                Err(why) => self.error = Some(format!("Couldn't download the file: {why}.")),
            }
        }
        let decode = |size: [f32; 2], scale: f32| match &result {
            Ok(bytes) => self.decode(bytes, size, scale),
            Err(why) => Shown::Failed(why.clone()),
        };
        let small = self
            .attach
            .pictures
            .get(&key)
            .filter(|p| p.awaits(&key))
            .map(|_| decode([embeds::MAX_W, embeds::MAX_H], embeds::DECODE_SCALE));
        let large = self
            .attach
            .viewer
            .as_ref()
            .filter(|v| v.source.key() == key && matches!(v.shown, Shown::Loading))
            .map(|_| decode(VIEWER_SIZE, VIEWER_SCALE));
        // Asked for by the picture in chat, or by opening it once its file had been let go of.
        let theirs = |p: &Picture| {
            small.is_some() || large.is_some() && self.attach.viewer.as_ref().is_some_and(|v| v.source == p.source)
        };
        if let Ok(bytes) = &result
            && sniff(bytes).is_some()
            && self.attach.pictures.get(&key).is_some_and(theirs)
        {
            self.attach.keep_original(&key, bytes);
        }
        if let (Some(shown), Some(p)) = (small, self.attach.pictures.get_mut(&key)) {
            p.shown = shown;
        }
        if let (Some(shown), Some(v)) = (large, &mut self.attach.viewer) {
            v.shown = shown;
        }
        self.attach.trim();
    }
}

pub(crate) fn too_big(name: &str, size: u64, max: u64) -> String {
    format!("{name} is {}. Files here can be at most {}.", size_label(size), size_label(max))
}

fn too_many() -> String {
    format!("A message can have at most {} files.", attachment::MAX_PER_MESSAGE)
}

/// A reason from the core or a server, to follow "Not sent:". It may start with a file's name, so
/// the case of its first letter is left alone.
fn sentence(why: &str) -> String {
    let end = if why.ends_with(['.', '!', '?']) { "" } else { "." };
    format!("{why}{end}")
}

#[cfg(test)]
mod tests {
    use fireside_core::Event;
    use fireside_proto::TextLimit;
    use rune::{ClipboardImage, Env, Key, KeyEvent, Mods, Runtime};

    use super::*;
    use crate::test_support::Scratch;
    use crate::ui::emoji_picker::COMPOSER;

    const HERE: Spot = Spot::Channel(1, 1);
    const PEER: &str = "Juniper-uid-0000000000000000000";

    fn app(scene: fn(&mut State)) -> Runtime<State> {
        let mut s = crate::offline_state();
        crate::ensure_image_cache(&mut s);
        scene(&mut s);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn chat(s: &mut State) {
        crate::demo(s);
        s.select_text_channel(1);
    }

    fn apply(s: &mut State, msg: ServerMsg) {
        s.apply(Event::Server { server: 1, event: ServerEvent::Message(msg) });
    }

    fn bytes(name: &str, len: usize) -> Incoming {
        Incoming::Bytes { name: name.into(), bytes: vec![b'x'; len] }
    }

    /// Draws what the state is now, however it got that way.
    fn draw(rt: &mut Runtime<State>, at: f64) {
        rt.invalidate();
        rt.frame(at);
    }

    fn press(rt: &mut Runtime<State>, key: Key) {
        rt.key(KeyEvent { key, mods: Mods::default() });
    }

    fn names(s: &State, spot: &Spot) -> Vec<String> {
        s.attach.drafts(spot).iter().map(|d| d.file.name.clone()).collect()
    }

    fn screenshot() -> ClipboardContent {
        ClipboardContent::new("").with_image(ClipboardImage::from_rgba(2, 1, &[255; 8]).unwrap())
    }

    /// The message `job` is posted as, from the server.
    fn posted(s: &State, job: JobId) -> TextMessage {
        let o = s.attach.outgoing.iter().find(|o| o.job == job).unwrap();
        let mut m = crate::chat_message(90, "ember", 0, &o.body, None);
        m.author_uid = s.me.uid.clone();
        m.attachments = o
            .files
            .iter()
            .map(|d| fireside_proto::Attachment {
                id: d.file.id,
                name: d.file.name.clone(),
                media_type: d.file.media_type.clone(),
                size: d.file.bytes.len() as u64,
                preview: None,
            })
            .collect();
        m
    }

    #[test]
    fn a_pasted_screenshot_waits_until_enter_and_shows_until_posted() {
        let mut rt = app(chat);
        rt.click(COMPOSER);
        draw(&mut rt, 0.0);
        rt.paste_content(screenshot());
        draw(&mut rt, 0.0);
        assert_eq!(names(&rt.state, &HERE), ["image.png"]);
        assert_eq!(rt.state.attach.drafts(&HERE)[0].file.media_type, "image/png");
        assert!(rt.state.attach.outgoing.is_empty(), "nothing goes out before it's sent");
        assert!(rt.state.draft.text.is_empty());

        // A second one gets a name of its own; its X takes it off.
        rt.paste_content(screenshot());
        draw(&mut rt, 0.0);
        assert_eq!(names(&rt.state, &HERE), ["image.png", "image-2.png"]);
        let id = rt.state.attach.drafts(&HERE)[1].file.id.to_hex();
        rt.click(&format!("attach/draft-{id}/remove"));
        draw(&mut rt, 0.0);
        assert_eq!(names(&rt.state, &HERE), ["image.png"]);

        // No text needed.
        rt.click(COMPOSER);
        press(&mut rt, Key::Enter);
        draw(&mut rt, 0.0);
        assert!(rt.state.attach.drafts(&HERE).is_empty());
        let job = rt.state.attach.outgoing[0].job;
        assert!(matches!(rt.state.attach.outgoing[0].stage, Stage::Sending { sent: 0, .. }));
        assert!(rt.find(&format!("attach/job-{job}/cancel")).is_some());

        let s = &mut rt.state;
        s.apply(Event::File(FileEvent::Sent(job)));
        assert_eq!(s.attach.outgoing[0].stage, Stage::Posting);
        let message = posted(s, job);
        // Someone else's message doesn't settle it.
        apply(s, ServerMsg::Text(TextMessage { author_uid: "them".into(), ..message.clone() }));
        assert_eq!(s.attach.outgoing.len(), 1);
        apply(s, ServerMsg::Text(message));
        assert!(s.attach.outgoing.is_empty());
        draw(&mut rt, 0.0);
        assert!(rt.find("msg-90/file-0/seen").is_some());
    }

    #[test]
    fn text_still_pastes_as_text() {
        let mut rt = app(chat);
        rt.click(COMPOSER);
        draw(&mut rt, 0.0);
        rt.paste("hello");
        // A spreadsheet copies its cells as text and as a picture of them.
        let cells = ClipboardContent::new(" cells").with_image(ClipboardImage::from_rgba(1, 1, &[0; 4]).unwrap());
        rt.paste_content(cells);
        draw(&mut rt, 0.0);
        assert_eq!(rt.state.draft.text, "hello cells");
        assert!(rt.state.attach.drafts(&HERE).is_empty());
    }

    #[test]
    fn files_can_be_dropped_and_picked() {
        let dir = Scratch::new("attach-drop");
        let (notes, photo) = (dir.file("notes.txt", b"hi"), dir.file("photo.txt", &crate::sunset_png(8, 8)));
        let mut rt = app(chat);
        rt.drag_files(vec![notes.clone()], Some((600.0, 400.0)));
        draw(&mut rt, 0.0);
        draw(&mut rt, 0.0);
        assert!(rt.find("attach/drop").is_some(), "says where they'd go");
        rt.drop_files(vec![notes, photo, dir.0.clone()], Some((600.0, 400.0)));
        draw(&mut rt, 0.0);
        draw(&mut rt, 0.1);
        assert!(rt.find("attach/drop").is_none());
        assert_eq!(names(&rt.state, &HERE), ["notes.txt", "photo.txt"]);
        let problem = rt.state.attach.problem(&HERE).unwrap();
        assert!(problem.contains("isn't a file"), "a folder: {problem}");
        // What it is comes from its bytes, not its name.
        assert_eq!(rt.state.attach.drafts(&HERE)[1].file.media_type, "image/png");

        rt.click("attach/button");
        draw(&mut rt, 0.0);
        rt.resolve_file_dialog_handles(Some(vec![FileHandle::from_bytes("more.bin", vec![1, 2, 3])])).unwrap();
        draw(&mut rt, 0.0);
        assert_eq!(names(&rt.state, &HERE), ["notes.txt", "photo.txt", "more.bin"]);
        assert_eq!(rt.state.attach.problem(&HERE), None, "the old problem is out of date");
    }

    #[test]
    fn limits_hold_before_anything_is_sent() {
        let mut rt = app(chat);
        let s = &mut rt.state;
        s.servers[0].info.as_mut().unwrap().attachments = Some(fireside_proto::AttachmentLimits { max_bytes: 100 });
        s.attach_files(HERE, vec![bytes("big.bin", 101), bytes("ok.bin", 100)]);
        assert_eq!(names(s, &HERE), ["ok.bin"]);
        assert!(s.attach.problem(&HERE).unwrap().contains("big.bin is 101 B"));
        // From disk too, where a big one isn't even read.
        let dir = Scratch::new("attach-limits");
        let big = dir.file("huge.bin", &[0; 500]);
        s.attach_files(HERE, vec![Incoming::Handle(FileHandle::from_path(big))]);
        assert!(s.attach.problem(&HERE).unwrap().contains("huge.bin is 500 B"));
        s.attach_files(HERE, (0..12).map(|n| bytes(&format!("{n}"), 1)).collect());
        assert_eq!(s.attach.drafts(&HERE).len(), MAX_PER_MESSAGE);
        assert!(s.attach.problem(&HERE).unwrap().contains("at most 10 files"));
        // Names that would do harm on someone's disk.
        s.attach.drafts.clear();
        s.attach_files(HERE, vec![bytes("../../evil\u{202e}gpj.exe", 1), bytes("CON", 1)]);
        assert_eq!(names(s, &HERE), ["evilgpj.exe", "_CON"]);
    }

    #[test]
    fn files_need_permission_and_a_server_that_takes_them() {
        let mut rt = app(crate::attachments_denied);
        assert!(rt.state.attach.problem(&HERE).unwrap().contains("permission"));
        rt.click("attach/button");
        assert!(rt.file_dialog().is_none());
        rt.state.attach_files(HERE, vec![bytes("a", 1)]);
        assert!(rt.state.attach.drafts(&HERE).is_empty());

        // Older servers, and ones that turned files off, don't offer it at all.
        for old in [true, false] {
            let mut rt = app(chat);
            if old {
                rt.state.servers[0].protocol = attachment::SINCE - 1;
            } else {
                rt.state.servers[0].info.as_mut().unwrap().attachments = None;
            }
            draw(&mut rt, 0.1);
            assert!(rt.find("attach/button").is_none() && rt.find("chat/search").is_some());
            rt.state.attach_files(HERE, vec![bytes("a", 1)]);
            assert!(rt.state.attach.drafts(&HERE).is_empty());
        }

        // Taken away between attaching and sending: the message stays in the box.
        let mut rt = app(chat);
        let s = &mut rt.state;
        s.attach_files(HERE, vec![bytes("a", 1)]);
        s.draft = TextEdit::new("hi");
        s.servers[0].info.as_mut().unwrap().attachments = None;
        s.send_draft();
        assert!(s.attach.outgoing.is_empty());
        assert_eq!((s.draft.text.as_str(), s.attach.drafts(&HERE).len()), ("hi", 1));
        assert!(s.attach.problem(&HERE).is_some());
    }

    #[test]
    fn files_stay_with_their_channel() {
        let mut rt = app(chat);
        let s = &mut rt.state;
        let other = s.servers[0].channels.iter().find(|c| c.kind == fireside_proto::ChannelKind::Text && c.id != 1);
        let other = other.expect("a second text channel").id;
        s.attach_files(HERE, vec![bytes("secret.txt", 3)]);
        s.select_text_channel(other);
        s.draft = TextEdit::new("hello all");
        s.send_draft();
        assert!(s.attach.outgoing.is_empty(), "the file wasn't for this channel");
        assert_eq!(names(s, &HERE), ["secret.txt"]);
        // The channel goes, and what was waiting there with it.
        s.select_text_channel(1);
        s.send_draft();
        s.attach_files(HERE, vec![bytes("another.txt", 3)]);
        assert_eq!(s.attach.outgoing.len(), 1);
        let channels = s.servers[0].channels.iter().filter(|c| c.id != 1).cloned().collect();
        apply(s, ServerMsg::ChannelsUpdated(channels));
        assert!(s.attach.drafts.is_empty() && s.attach.outgoing.is_empty());
        assert!(s.servers[0].notice.as_ref().unwrap().contains("was cleared"));
    }

    #[test]
    fn a_message_that_isnt_posted_can_be_tried_again() {
        let mut rt = app(chat);
        let s = &mut rt.state;
        let send = |s: &mut State| {
            s.attach_files(HERE, vec![bytes("a.txt", 3)]);
            s.draft = TextEdit::new("look");
            s.send_draft();
            s.attach.outgoing.last().unwrap().job
        };
        let job = send(s);
        let id = s.attach.outgoing[0].files[0].file.id;
        let why = |s: &State| match &s.attach.outgoing[0].stage {
            Stage::Failed(why) => why.clone(),
            other => panic!("{other:?}"),
        };
        let sent = |s: &mut State| s.apply(Event::File(FileEvent::Sent(job)));

        // An error while it uploads is about something else.
        apply(s, ServerMsg::Error { message: "no such role".into() });
        assert!(matches!(s.attach.outgoing[0].stage, Stage::Sending { .. }));
        s.apply(Event::File(FileEvent::Failed { job, why: "a.txt: the server is full".into() }));
        assert_eq!(why(s), "a.txt: the server is full.", "the name is left as it is");
        s.retry_job(job);
        sent(s);
        apply(s, ServerMsg::TextTooSoon { channel: 1, retry_after_ms: 2_500, reason: TextLimit::Flood });
        assert!(why(s).contains("3 s"));
        assert_eq!(s.draft.text, "", "its text stays with its files");
        s.retry_job(job);
        sent(s);
        apply(s, ServerMsg::Error { message: "some of its files are gone".into() });
        assert!(why(s).contains("files are gone"));
        s.retry_job(job);
        sent(s);
        let session = s.servers[0].session;
        s.apply(Event::Server { server: 1, event: ServerEvent::Disconnected { reason: "lost".into() } });
        assert!(why(s).contains("connection was lost"));
        assert_eq!(s.attach.outgoing[0].files[0].file.id, id, "so it can't be posted twice with new ones");
        // It had been posted after all: the history says so once you're back.
        s.servers[0].session = session;
        let message = posted(s, job);
        apply(s, ServerMsg::History { channel: 1, messages: vec![message] });
        assert!(s.attach.outgoing.is_empty());
    }

    #[test]
    fn cancelling_puts_the_message_back() {
        let mut rt = app(chat);
        rt.state.attach_files(HERE, vec![bytes("a.txt", 3)]);
        rt.state.draft = TextEdit::new("look");
        rt.state.send_draft();
        assert!(rt.state.draft.text.is_empty());
        rt.state.draft = TextEdit::new("and this");
        rt.state.attach_files(HERE, vec![bytes("b.txt", 3)]);
        draw(&mut rt, 0.1);
        let job = rt.state.attach.outgoing[0].job;
        rt.click(&format!("attach/job-{job}/cancel"));
        // Not before it's certain that it isn't going out.
        draw(&mut rt, 0.2);
        assert!(rt.find(&format!("attach/job-{job}")).is_some());
        assert!(rt.find(&format!("attach/job-{job}/cancel")).is_none());
        assert_eq!((names(&rt.state, &HERE).len(), rt.state.draft.text.as_str()), (1, "and this"));
        rt.state.apply(Event::File(FileEvent::Stopped(job)));
        assert_eq!(names(&rt.state, &HERE), ["a.txt", "b.txt"]);
        assert_eq!(rt.state.draft.text, "look\nand this");
        assert!(rt.state.attach.outgoing.is_empty());
        // Files don't go out on a schedule yet.
        rt.state.submit_draft(Some(crate::state::unix_now() + 3600));
        assert!(rt.state.servers[0].notice.as_ref().unwrap().contains("can't be scheduled"));
        assert_eq!(rt.state.attach.drafts(&HERE).len(), 2);
    }

    /// Sends "look" with `n` files in a channel or conversation, and returns its job.
    fn send_look(s: &mut State, spot: &Spot, n: usize) -> JobId {
        s.attach_files(spot.clone(), (0..n).map(|n| bytes(&format!("old-{n}"), 3)).collect());
        if matches!(spot, Spot::Dm(_)) {
            s.dms.draft = TextEdit::new("look");
            s.send_dm();
        } else {
            s.draft = TextEdit::new("look");
            s.send_draft();
        }
        s.attach.outgoing.last().unwrap().job
    }

    /// Stops a message in time.
    fn stop(s: &mut State, job: JobId) {
        s.take_back_job(job);
        s.apply(Event::File(FileEvent::Stopped(job)));
    }

    #[test]
    fn a_message_that_went_out_isnt_put_back() {
        for spot in [HERE, Spot::Dm(PEER.into())] {
            let mut rt = app(if spot == HERE { chat } else { crate::dms });
            let s = &mut rt.state;
            let mut asked = commands(s);
            let job = send_look(s, &spot, 1);
            asked();
            s.take_back_job(job);
            s.take_back_job(job);
            assert!(matches!(asked()[..], [Command::File(FileCommand::Stop(j))] if j == job), "asked once");
            // Going out just then.
            s.apply(Event::File(FileEvent::Sent(job)));
            s.apply(Event::File(FileEvent::Stopped(job)));
            assert!(s.attach.drafts(&spot).is_empty() && s.draft.text.is_empty() && s.dms.draft.text.is_empty());
            assert!(asked().is_empty(), "nothing takes its files back");
            if spot != HERE {
                assert!(s.attach.outgoing.is_empty(), "it's in the conversation");
                continue;
            }
            // The server can still refuse it, and then it can be tried again or discarded.
            assert_eq!(s.attach.outgoing[0].stage, Stage::Posting);
            apply(s, ServerMsg::Error { message: "no".into() });
            assert!(matches!(s.attach.outgoing[0].stage, Stage::Failed(_)));
            s.retry_job(job);
            s.apply(Event::File(FileEvent::Sent(job)));
            asked();
            apply(s, ServerMsg::Error { message: "no".into() });
            s.discard_job(job);
            assert!(matches!(asked()[..], [Command::File(FileCommand::Cancel(j))] if j == job));
            assert!(s.attach.outgoing.is_empty());
        }
    }

    #[test]
    fn a_stopped_message_is_put_back_once() {
        let failed = |job| FileEvent::Failed { job, why: "the server is full".into() };
        // It may have failed just before it was stopped.
        for failed_first in [false, true] {
            // Back in the box, or kept because the box is full.
            for full in [false, true] {
                let mut rt = app(chat);
                let s = &mut rt.state;
                let job = send_look(s, &HERE, 1);
                if full {
                    s.attach_files(HERE, (0..MAX_PER_MESSAGE).map(|n| bytes(&format!("new-{n}"), 3)).collect());
                }
                s.take_back_job(job);
                if failed_first {
                    s.apply(Event::File(failed(job)));
                }
                s.apply(Event::File(FileEvent::Stopped(job)));
                if !full {
                    assert_eq!((names(s, &HERE).len(), s.draft.text.as_str()), (1, "look"));
                    assert!(s.attach.outgoing.is_empty());
                    continue;
                }
                assert_eq!((names(s, &HERE).len(), s.attach.outgoing.len()), (MAX_PER_MESSAGE, 1));
                // Tried again, and stopped again: what's still to come about the first try isn't
                // about this one.
                let next = s.attach.outgoing[0].job;
                for stopping in [false, true] {
                    if stopping {
                        s.take_back_job(next);
                    } else {
                        s.retry_job(next);
                    }
                    let stage = s.attach.outgoing[0].stage.clone();
                    for late in [failed, FileEvent::Stopped, FileEvent::Sent] {
                        s.apply(Event::File(late(job)));
                    }
                    assert_eq!((s.attach.outgoing.len(), &s.attach.outgoing[0].stage), (1, &stage));
                    assert_eq!(names(s, &HERE).len(), MAX_PER_MESSAGE);
                }
            }
        }
    }

    #[test]
    fn cancelling_loses_neither_message_when_they_dont_fit_together() {
        let mut rt = app(chat);
        let s = &mut rt.state;
        let job = send_look(s, &HERE, 6);
        let old = s.attach.outgoing[0].files[0].file.id;
        s.attach_files(HERE, (0..5).map(|n| bytes(&format!("new-{n}"), 3)).collect());
        s.draft = TextEdit::new("newer");
        stop(s, job);
        assert_eq!((s.attach.drafts(&HERE).len(), s.draft.text.as_str()), (5, "newer"), "as it was");
        let kept = &s.attach.outgoing[0];
        assert_eq!((kept.files.len(), kept.body.as_str()), (6, "look"));
        assert!(matches!(&kept.stage, Stage::Failed(why) if why.contains("more than 10")), "{:?}", kept.stage);
        assert_ne!(kept.files[0].file.id, old, "the server is forgetting that one");
        // It can still go out.
        let job = kept.job;
        draw(&mut rt, 0.1);
        rt.click(&format!("attach/job-{job}/retry"));
        assert!(matches!(rt.state.attach.outgoing[0].stage, Stage::Sending { .. }));

        // Files still being read count too.
        let s = &mut rt.state;
        s.attach.drafts.clear();
        s.attach.reading.insert(HERE, 5);
        stop(s, job);
        assert_eq!(s.attach.outgoing.len(), 1);
        let job = s.attach.outgoing[0].job;
        // Once there's room, it goes back.
        s.attach.reading.clear();
        s.retry_job(job);
        stop(s, job);
        assert_eq!((s.attach.outgoing.len(), s.attach.drafts(&HERE).len()), (0, 6));
        assert_eq!(s.draft.text, "look\nnewer");
    }

    #[test]
    fn cancelling_brings_back_the_reply_and_its_pings() {
        let mut rt = app(chat);
        let s = &mut rt.state;
        let message = s.servers[0].messages[&1][0].id;
        let reply = |ping| ReplyDraft { server: 1, channel: 1, message, ping };
        for (ping, body) in [(true, "look"), (false, "look"), (false, "")] {
            let chosen = vec![("Alex".to_owned(), Target::Person("alex2".into()))];
            s.replies.to = Some(reply(ping));
            s.chosen_pings = chosen.clone();
            s.attach_files(HERE, vec![bytes("a.txt", 3)]);
            s.draft = TextEdit::new(body);
            s.send_draft();
            assert!(s.replies.to.is_none() && s.chosen_pings.is_empty());
            stop(s, s.attach.outgoing[0].job);
            assert_eq!(s.replies.to, Some(reply(ping)), "{body:?}");
            assert_eq!((s.chosen_pings.clone(), s.draft.text.as_str()), (chosen, body));
            // And it's sent again as that reply.
            s.send_draft();
            let What::Post { pings, reply: sent, .. } = &s.attach.outgoing[0].what else { panic!() };
            assert_eq!((sent.as_ref(), pings.len()), (Some(&reply(ping)), usize::from(ping)));
            s.discard_job(s.attach.outgoing[0].job);
        }

        // The message box answers something else now: both replies are kept.
        s.replies.to = Some(reply(true));
        let job = send_look(s, &HERE, 1);
        let other = ReplyDraft { message: message + 1, ..reply(false) };
        s.replies.to = Some(other.clone());
        stop(s, job);
        assert_eq!(s.replies.to, Some(other));
        let What::Post { reply: kept, .. } = &s.attach.outgoing[0].what else { panic!() };
        assert_eq!(*kept, Some(reply(true)));

        // Direct messages too, with nothing but a file.
        let mut rt = app(crate::dms);
        let s = &mut rt.state;
        let peer = PEER.to_owned();
        let spot = Spot::Dm(peer.clone());
        for body in ["", "look"] {
            s.replies.dm = Some((peer.clone(), [7; 16]));
            s.attach_files(spot.clone(), vec![bytes("a", 1)]);
            s.dms.draft = TextEdit::new(body);
            s.send_dm();
            assert!(s.replies.dm.is_none());
            let job = s.attach.outgoing[0].job;
            stop(s, job);
            assert_eq!(s.replies.dm, Some((peer.clone(), [7; 16])), "{body:?}");
            assert_eq!(s.attach.drafts.remove(&spot).unwrap().len(), 1);
        }
        s.replies.dm = Some((peer.clone(), [7; 16]));
        let job = send_look(s, &spot, 1);
        s.replies.dm = Some((peer.clone(), [8; 16]));
        stop(s, job);
        assert_eq!(s.replies.dm, Some((peer, [8; 16])));
        assert!(matches!(s.attach.outgoing[0].what, What::Dm { reply: Some([7, ..]) }));
    }

    /// What the core is asked to do, from here on.
    fn commands(s: &mut State) -> impl FnMut() -> Vec<Command> + use<> {
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        move || std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn files_sent_from_further_back_show_the_latest() {
        let mut rt = app(chat);
        let s = &mut rt.state;
        let message = s.servers[0].messages[&1][0].id;
        s.servers[0].detached.insert(1, 0);
        s.attach_files(HERE, vec![bytes("a.txt", 3)]);
        s.draft = TextEdit::new("look");
        s.replies.to = Some(ReplyDraft { server: 1, channel: 1, message, ping: true });
        let mut asked = commands(s);
        s.send_draft();
        assert!(!s.detached());
        let sent = asked();
        assert!(
            matches!(&sent[..], [
                Command::File(FileCommand::Post { post: Post { reply_to: Some(to), .. }, .. }),
                Command::Send { msg: fireside_proto::ClientMsg::FetchHistory { channel: 1 }, .. },
            ] if *to == message),
            "{sent:?}"
        );
        // Its original is further back now. Cancelled, it stays a reply to it.
        let job = s.attach.outgoing[0].job;
        stop(s, job);
        assert!(matches!(&s.attach.outgoing[0].stage, Stage::Failed(why) if why.contains("isn't loaded")));
        let job = s.attach.outgoing[0].job;
        asked();
        s.retry_job(job);
        let sent = asked();
        assert!(
            matches!(&sent[..], [Command::File(FileCommand::Post { post, .. })] if post.reply_to == Some(message)),
            "{sent:?}"
        );
    }

    #[test]
    fn trying_again_shows_the_latest_of_that_channel_only() {
        // Each failed message, and whether trying it again leaves the older messages on screen.
        for (spot, page, stays) in [
            (HERE, Page::Server, false),
            (HERE, Page::Dms, true),
            (Spot::Channel(1, 2), Page::Server, true),
            (Spot::Channel(2, 1), Page::Server, true),
            (Spot::Dm("bo".into()), Page::Server, true),
        ] {
            let mut rt = app(chat);
            let s = &mut rt.state;
            let what = match spot {
                Spot::Channel(..) => {
                    What::Post { pings: vec![], role_pings: vec![], reply: None, chosen: Default::default() }
                }
                Spot::Dm(_) => What::Dm { reply: None },
            };
            let stage = Stage::Failed("no".into());
            s.attach.outgoing.push(Outgoing {
                job: 9,
                spot: spot.clone(),
                files: vec![],
                body: "look".into(),
                stage,
                voice: false,
                what,
            });
            s.servers[0].detached.insert(1, 0);
            s.page = page;
            let mut asked = commands(s);
            s.retry_job(9);
            assert_eq!(s.servers[0].detached.contains_key(&1), stays, "{spot:?}");
            let sent = asked();
            assert!(matches!(sent[0], Command::File(FileCommand::Post { .. } | FileCommand::Dm { .. })), "{sent:?}");
            assert_eq!(sent.len() == 1, stays, "{sent:?}");
            // Once it's on its way there's nothing to try again.
            s.servers[0].detached.insert(1, 0);
            s.retry_job(9);
            assert!(asked().is_empty() && s.servers[0].detached.contains_key(&1));
        }
    }

    #[test]
    fn the_core_hears_when_a_message_is_posted() {
        let mut rt = app(chat);
        let s = &mut rt.state;
        let mut asked = commands(s);
        let job = send_look(s, &HERE, 1);
        s.apply(Event::File(FileEvent::Sent(job)));
        asked();
        // Found while looking somewhere in the history.
        let messages = vec![posted(s, job)];
        apply(s, ServerMsg::HistoryAround { channel: 1, message: 90, messages, start: true, end: true });
        assert!(matches!(asked()[..], [Command::File(FileCommand::Posted(j))] if j == job));
        assert!(s.attach.outgoing.is_empty());
    }

    #[test]
    fn moving_through_the_history_lets_go_of_pictures_and_not_of_downloads() {
        for jump in [false, true] {
            let mut rt = app(crate::attachments);
            let s = &mut rt.state;
            let key = |n: u8| FileKey { place: Place::Server(1), id: fireside_proto::AttachmentId([n; 16]) };
            let to = FileHandle::from_path(std::env::temp_dir().join("fireside-never-written"));
            for n in [1, 3] {
                s.attach.saving.insert(key(n), Saving { to: to.clone(), received: 0 });
            }
            s.attach.pictures.get_mut(&key(1)).unwrap().shown = Shown::Loading;
            assert!(s.attach.picture(&key(5)).is_some());
            let mut asked = commands(s);
            if jump {
                let messages = vec![crate::chat_message(-9, "Moss", 0, "hi", None)];
                s.jump_to(1, -9, &mut Tx::default());
                asked();
                apply(s, ServerMsg::HistoryAround { channel: 1, message: -9, messages, start: false, end: false });
                assert!(s.detached());
            } else {
                let messages = vec![crate::chat_message(95, "Moss", 0, "hi", None)];
                s.servers[0].detached.insert(1, 0);
                s.show_latest();
                asked();
                apply(s, ServerMsg::History { channel: 1, messages });
            }
            assert!(s.attach.pictures.is_empty());
            assert_eq!(s.attach.saving.len(), 2);
            let sent = asked();
            assert!(!sent.iter().any(|c| matches!(c, Command::File(FileCommand::CancelFetch(_)))), "{sent:?}");
            // The server going takes them along.
            s.remove_server(1);
            assert!(s.attach.saving.is_empty());
        }
    }

    #[test]
    fn long_names_get_numbers_too() {
        let extension = format!("{}.{}", "a".repeat(5), "x".repeat(MAX_NAME - 6));
        for name in [
            format!("{}.png", "a".repeat(MAX_NAME - 4)),
            "a".repeat(MAX_NAME),
            format!("{}.png", "\u{e9}".repeat((MAX_NAME - 4) / 2)),
            extension,
        ] {
            let mut s = crate::offline_state();
            chat(&mut s);
            s.attach_files(HERE, (0..MAX_PER_MESSAGE).map(|_| bytes(&name, 1)).collect());
            let got = names(&s, &HERE);
            assert_eq!(got.iter().collect::<HashSet<_>>().len(), MAX_PER_MESSAGE, "{got:?}");
            for n in &got {
                assert!(n.len() <= MAX_NAME && clean_name(n) == *n, "{n}");
                assert_eq!(n.ends_with(".png"), name.ends_with(".png"), "{n}");
            }
        }
    }

    #[test]
    fn files_asked_for_as_someone_else_dont_turn_up() {
        let dir = Scratch::new("attach-identity");
        let to = dir.0.join("maps.zip");
        let mut rt = app(crate::attachments);
        let switch = |rt: &mut Runtime<State>| {
            let bookmark = rt.state.servers[0].bookmark.clone();
            let server = std::mem::replace(&mut rt.state.servers[0], crate::state::Server::new(bookmark));
            rt.state.apply(Event::IdentitySwitched);
            // The new identity gets into the same channel.
            rt.state.servers[0] = server;
            assert!(rt.state.attach_limit(&HERE).is_ok());
        };
        // The dialog was open during the switch.
        rt.click("attach/button");
        draw(&mut rt, 0.1);
        switch(&mut rt);
        rt.resolve_file_dialog_handles(Some(vec![FileHandle::from_bytes("mine.txt", vec![1])])).unwrap();
        draw(&mut rt, 0.2);
        assert!(names(&rt.state, &HERE).is_empty());

        // Or the file was being read, while the new one has files of its own on the way.
        let before = rt.state.attach.identity;
        switch(&mut rt);
        rt.state.attach.reading.insert(HERE, 2);
        let read = || vec![Ok(Read { name: "mine.txt".into(), mime: None, bytes: vec![1] })];
        rt.state.attach_read(before, HERE, 100, read());
        assert_eq!((names(&rt.state, &HERE).len(), rt.state.attach.reading(&HERE)), (0, 2));
        rt.state.attach_read(before + 1, HERE, 100, read());
        assert_eq!((names(&rt.state, &HERE).len(), rt.state.attach.reading(&HERE)), (1, 1));

        // Nor is a file saved that the other one was choosing a place for.
        let mut rt = app(crate::attachments);
        rt.click("msg-2/file-1/save");
        draw(&mut rt, 0.1);
        switch(&mut rt);
        rt.resolve_file_dialog(Some(to)).unwrap();
        draw(&mut rt, 0.2);
        assert!(rt.state.attach.saving.is_empty());

        // Nor does one hear how the other's file was written, whichever way it went.
        let before = rt.state.attach.identity;
        switch(&mut rt);
        let key = FileKey { place: Place::Server(1), id: fireside_proto::AttachmentId([3; 16]) };
        for (identity, theirs) in [(before, false), (before + 1, true)] {
            rt.state.saved(identity, key.clone(), Err("the disk is full".into()));
            assert_eq!(rt.state.error.take().is_some(), theirs);
            rt.state.saved(identity, key.clone(), Ok("maps.zip".into()));
            assert_eq!(rt.state.attach.is_saved(&key), theirs);
        }
    }

    #[test]
    fn direct_messages_take_files() {
        let mut rt = app(crate::dms);
        let spot = Spot::Dm(PEER.into());
        rt.click("dms/composer");
        draw(&mut rt, 0.0);
        rt.paste_content(screenshot());
        draw(&mut rt, 0.0);
        assert_eq!(names(&rt.state, &spot), ["image.png"]);
        press(&mut rt, Key::Enter);
        draw(&mut rt, 0.0);
        let job = rt.state.attach.outgoing[0].job;
        assert!(rt.find(&format!("attach/job-{job}")).is_some());
        rt.state.apply(Event::File(FileEvent::Sent(job)));
        assert!(rt.state.attach.outgoing.is_empty(), "it's in the conversation now");

        // Nobody to leave files with.
        rt.state.servers[0].info.as_mut().unwrap().attachments = None;
        draw(&mut rt, 0.1);
        assert!(rt.find("attach/button").is_none());
        rt.state.attach_files(spot.clone(), vec![bytes("a", 1)]);
        assert!(rt.state.attach.drafts(&spot).is_empty());
    }

    #[test]
    fn pictures_load_when_seen_and_only_real_ones_show() {
        let mut rt = app(chat);
        let picture = |n| crate::demo_attachment(n, "a.png", "image/png", 40);
        let mut history: Vec<TextMessage> =
            (1..60).map(|i| crate::chat_message(i, "Moss", i * 1000, "a line of chat", None)).collect();
        history[0].attachments = vec![picture(1)];
        history[58].attachments = vec![picture(2), crate::demo_attachment(3, "huge.png", "image/png", 1 << 30)];
        apply(&mut rt.state, ServerMsg::History { channel: 1, messages: history });
        draw(&mut rt, 0.1);
        draw(&mut rt, 0.2);
        let key = |n: u8| FileKey { place: Place::Server(1), id: fireside_proto::AttachmentId([n; 16]) };
        assert!(matches!(rt.state.attach.picture(&key(2)), Some(Shown::Loading)));
        assert!(rt.state.attach.picture(&key(1)).is_none(), "far above what's on screen");
        assert!(rt.state.attach.picture(&key(3)).is_none(), "too big to load by itself");
        assert!(rt.find("msg-59/file-1/show").is_some());

        // It says it's a picture and isn't: no decoder sees it.
        let result = Ok(Arc::from(&b"<svg onload=...>"[..]));
        rt.state.apply(Event::File(FileEvent::Fetched { key: key(2), result }));
        assert!(matches!(rt.state.attach.picture(&key(2)), Some(Shown::Failed(_))));
        // Trying again works, with a real one.
        draw(&mut rt, 0.3);
        rt.click("msg-59/file-0/show");
        let png = crate::sunset_png(16, 9);
        rt.state.apply(Event::File(FileEvent::Fetched { key: key(2), result: Ok(png.into()) }));
        assert!(matches!(rt.state.attach.picture(&key(2)), Some(Shown::Ready(_))));

        // Leaving the channel says it's off screen, so it can be let go of.
        rt.state.open_add();
        draw(&mut rt, 0.4);
        draw(&mut rt, 0.5);
        assert!(!rt.state.attach.on_screen(&rt.state.attach.pictures[&key(2)]));
        // Its message is deleted: gone from memory too.
        apply(&mut rt.state, ServerMsg::MessageDeleted { channel: 1, message: 59 });
        assert!(rt.state.attach.pictures.is_empty());
    }

    #[test]
    fn pictures_open_and_close() {
        let mut rt = app(crate::attachments);
        rt.click("msg-1/file-0");
        draw(&mut rt, 0.1);
        assert!(rt.find("viewer").is_some());
        press(&mut rt, Key::Escape);
        draw(&mut rt, 0.2);
        assert!(rt.state.attach.viewer.is_none());
        // One that's deleted closes on everyone looking at it.
        rt.click("msg-1/file-0");
        apply(&mut rt.state, ServerMsg::MessageDeleted { channel: 1, message: 1 });
        assert!(rt.state.attach.viewer.is_none());
    }

    #[test]
    fn saving_writes_the_whole_file_or_nothing() {
        let dir = Scratch::new("attach-save");
        let to = dir.0.join("maps.zip");
        let mut rt = app(crate::attachments);
        let key = FileKey { place: Place::Server(1), id: fireside_proto::AttachmentId([3; 16]) };
        let save = |rt: &mut Runtime<State>| {
            rt.click("msg-2/file-1/save");
            draw(rt, 0.1);
            assert_eq!(rt.file_dialog().unwrap().1.file_name.as_deref(), Some("maps.zip"));
            rt.resolve_file_dialog(Some(to.clone())).unwrap();
            draw(rt, 0.2);
        };
        save(&mut rt);
        rt.state.apply(Event::File(FileEvent::Fetching { key: key.clone(), received: 65_536, total: 21_400_000 }));
        draw(&mut rt, 0.3);
        assert_eq!(rt.state.attach.saving(&key), Some(65_536));
        rt.click("msg-2/file-1/stop");
        rt.state.apply(Event::File(FileEvent::Fetched { key: key.clone(), result: Ok(b"late"[..].into()) }));
        assert!(!to.exists(), "stopped");

        draw(&mut rt, 0.4);
        save(&mut rt);
        rt.state.apply(Event::File(FileEvent::Fetched { key: key.clone(), result: Err("it's gone".into()) }));
        assert!(!to.exists());
        assert!(rt.state.error.take().unwrap().contains("it's gone"));

        draw(&mut rt, 0.5);
        save(&mut rt);
        rt.state.apply(Event::File(FileEvent::Fetched { key: key.clone(), result: Ok(b"zip"[..].into()) }));
        assert_eq!(std::fs::read(&to).unwrap(), b"zip");
        assert!(rt.state.attach.is_saved(&key));
        #[cfg(windows)]
        {
            let mut mark = to.into_os_string();
            mark.push(":Zone.Identifier");
            assert!(std::fs::read_to_string(mark).unwrap().contains("ZoneId=3"));
        }
    }

    fn picture_of(server: u64, n: u8) -> Item {
        let source = Source::Channel { server, id: fireside_proto::AttachmentId([n; 16]), size: 40 };
        Item { source, name: "a.png".into(), media_type: "image/png".into(), preview: None }
    }

    fn dm_picture(key: u8) -> Item {
        let (id, name) = (fireside_proto::AttachmentId([1; 16]), "a.png".to_owned());
        let media_type = "image/png".to_owned();
        let file = fireside_proto::dm::DmAttachment { id, key: [key; 32], name, media_type, size: 40, preview: None };
        Item { source: Source::Dm { peer: PEER.into(), file }, ..picture_of(1, 1) }
    }

    /// A picture with something after its end, which only the file as it was sent still has.
    fn original_png() -> Vec<u8> {
        let mut png = crate::sunset_png(16, 9);
        png.extend(b"the rest of the file");
        png
    }

    /// A channel with picture 1 on message 1, loaded, and what's asked of the core after that.
    fn loaded_picture() -> (Runtime<State>, Item, impl FnMut() -> Vec<Command>) {
        let mut rt = app(chat);
        let s = &mut rt.state;
        let mut m = crate::chat_message(1, "Moss", 0, "look", None);
        m.attachments = vec![crate::demo_attachment(1, "a.png", "image/png", 40)];
        apply(s, ServerMsg::History { channel: 1, messages: vec![m] });
        let item = picture_of(1, 1);
        crate::load_demo_picture(s, item.source.clone(), Ok(original_png()));
        let mut asked = commands(s);
        asked();
        (rt, item, asked)
    }

    /// Whether opening `item` downloads it. Closes it again.
    fn open_downloads(s: &mut State, item: &Item, asked: &mut impl FnMut() -> Vec<Command>) -> bool {
        asked();
        s.open_picture(item);
        let fetch = asked().iter().any(|c| matches!(c, Command::File(FileCommand::Fetch(f)) if *f == item.source));
        match s.attach.viewer.as_ref().unwrap().shown {
            Shown::Loading => assert!(fetch, "it's on its way"),
            Shown::Ready(_) => assert!(!fetch, "it's shown at once"),
            Shown::Failed(ref why) => panic!("{why}"),
        }
        s.close_picture();
        fetch
    }

    /// Picture 1, with 2 as its preview.
    fn previewed(size: u64) -> fireside_proto::Attachment {
        let preview = attachment::Preview { id: fireside_proto::AttachmentId([2; 16]), size: 900 };
        fireside_proto::Attachment { preview: Some(preview), ..crate::demo_attachment(1, "a.jpg", "image/jpeg", size) }
    }

    /// Shows a channel with that on its only message. Returns its item, and what's asked of the core.
    fn preview_on_screen(size: u64) -> (Runtime<State>, Item, impl FnMut() -> Vec<Command>) {
        let mut rt = app(chat);
        let mut asked = commands(&mut rt.state);
        let mut m = crate::chat_message(1, "Moss", 0, "look", None);
        m.attachments = vec![previewed(size)];
        let item = Item::of_channel(1, &m).remove(0);
        apply(&mut rt.state, ServerMsg::History { channel: 1, messages: vec![m] });
        asked();
        draw(&mut rt, 0.1);
        draw(&mut rt, 0.2);
        (rt, item, asked)
    }

    /// The files the core was told to fetch.
    fn fetches(asked: Vec<Command>) -> Vec<u8> {
        let of = |c| match c {
            Command::File(FileCommand::Fetch(source)) => Some(source.key().id.0[0]),
            _ => None,
        };
        asked.into_iter().filter_map(of).collect()
    }

    fn ready(s: &State, key: &FileKey) -> Option<rune::Image> {
        match s.attach.picture(key) {
            Some(Shown::Ready(image)) => Some(image.clone()),
            _ => None,
        }
    }

    fn arrives(rt: &mut Runtime<State>, id: u8, result: Result<Vec<u8>, &str>) {
        let key = FileKey { place: Place::Server(1), id: fireside_proto::AttachmentId([id; 16]) };
        let result = result.map(Into::into).map_err(str::to_owned);
        rt.state.apply(Event::File(FileEvent::Fetched { key, result }));
    }

    #[test]
    fn a_picture_loads_by_its_preview_and_whole_when_opened_or_saved() {
        let dir = Scratch::new("attach-preview");
        // However large the file is.
        for size in [5_000_000, 50_000_000] {
            let (mut rt, item, mut asked) = preview_on_screen(size);
            let key = item.source.key();
            assert_eq!(fetches(asked()), [2]);
            assert!(rt.find("msg-1/file-0/show").is_none());
            arrives(&mut rt, 2, Ok(crate::sunset_png(160, 90)));
            ready(&rt.state, &key).expect("it's shown").wait().unwrap();
            draw(&mut rt, 0.3);
            assert!(rt.find("msg-1/file-0").is_some() && rt.state.attach.by_preview(&key));
            assert_eq!(fetches(asked()), [0u8; 0], "that's all it takes");

            // Opened, it's there at once, and then all of it.
            rt.click("msg-1/file-0");
            draw(&mut rt, 0.4);
            assert_eq!(fetches(asked()), [1]);
            assert!(rt.find("viewer/loading").is_some());
            rt.state.apply(Event::File(FileEvent::Fetching { key: key.clone(), received: 9_000, total: size }));
            assert_eq!(rt.state.attach.viewer.as_ref().unwrap().received, 9_000);
            arrives(&mut rt, 1, Ok(crate::sunset_png(320, 180)));
            let viewer = rt.state.attach.viewer.as_ref().unwrap();
            let Shown::Ready(whole) = &viewer.shown else { panic!("not the whole one") };
            whole.wait().unwrap();
            draw(&mut rt, 0.5);
            assert!(rt.find("viewer/loading").is_none());
            rt.state.close_picture();
            assert!(rt.state.attach.by_preview(&key), "the chat still shows the small one");
            // Which was worth keeping: opening it again is free, and so is saving it.
            assert!(!open_downloads(&mut rt.state, &item, &mut asked));
        }

        // Saved without opening, the file is what's saved.
        let (mut rt, _, mut asked) = preview_on_screen(5_000_000);
        arrives(&mut rt, 2, Ok(crate::sunset_png(160, 90)));
        asked();
        draw(&mut rt, 0.3);
        rt.click("msg-1/file-0/save");
        draw(&mut rt, 0.4);
        let to = dir.0.join("a.jpg");
        rt.resolve_file_dialog(Some(to.clone())).unwrap();
        draw(&mut rt, 0.5);
        assert_eq!(fetches(asked()), [1]);
        arrives(&mut rt, 1, Ok(original_png()));
        assert_eq!(std::fs::read(&to).unwrap(), original_png());
    }

    #[test]
    fn a_bad_preview_gives_way_to_the_file() {
        let moves = {
            let frame = b"\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0";
            [&b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff"[..], frame, frame, b";"].concat()
        };
        let mut cut = crate::sunset_png(160, 90);
        cut.truncate(cut.len() / 2);
        // It says it's tiny, or enormous, and it isn't.
        let mut lies = crate::sunset_png(160, 90);
        lies[16..24].copy_from_slice(&[0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff]);
        let bad: [(&str, Result<Vec<u8>, &str>); 6] = [
            ("gone", Err("this file isn't on the server any more")),
            ("no picture", Ok(b"<svg onload=...>".to_vec())),
            ("larger than a preview may be", Ok(crate::sunset_png(1100, 20))),
            ("moves", Ok(moves)),
            ("cut short", Ok(cut)),
            ("lies about its size", Ok(lies)),
        ];
        for (why, result) in bad {
            for size in [5_000_000, 50_000_000] {
                let (mut rt, item, mut asked) = preview_on_screen(size);
                let key = item.source.key();
                assert_eq!(fetches(asked()), [2]);
                arrives(&mut rt, 2, result.clone());
                if let Some(image) = ready(&rt.state, &key) {
                    assert_eq!(why, "cut short", "caught before it's decoded");
                    assert!(image.wait().is_err());
                    draw(&mut rt, 0.3);
                    draw(&mut rt, 0.4);
                }
                draw(&mut rt, 0.5);
                if size > AUTO_LOAD_BYTES {
                    // As without a preview, a click has to ask for it.
                    assert_eq!(fetches(asked()), [0u8; 0], "{why}");
                    rt.click("msg-1/file-0/show");
                    assert_eq!(fetches(asked()), [2], "{why}");
                    arrives(&mut rt, 2, Err("gone"));
                }
                assert_eq!(fetches(asked()), [1], "{why}");
                assert!(!rt.state.attach.by_preview(&key));
                arrives(&mut rt, 1, Ok(crate::sunset_png(16, 9)));
                assert!(matches!(rt.state.attach.picture(&key), Some(Shown::Ready(_))), "{why}");
                draw(&mut rt, 0.6);
                assert_eq!(fetches(asked()), [0u8; 0]);
            }
        }
        // One that can't be a preview by what's said of it isn't asked for.
        let (_rt, item, mut asked) = preview_on_screen(900);
        assert_eq!((item.preview, fetches(asked())), (None, vec![1]));
    }

    #[test]
    fn two_pictures_with_one_preview_both_settle() {
        for result in [Ok(crate::sunset_png(160, 90)), Err("gone")] {
            let mut rt = app(chat);
            let mut m = crate::chat_message(1, "Moss", 0, "look", None);
            let id = fireside_proto::AttachmentId([3; 16]);
            m.attachments = vec![previewed(5_000_000), fireside_proto::Attachment { id, ..previewed(5_000_000) }];
            apply(&mut rt.state, ServerMsg::History { channel: 1, messages: vec![m] });
            draw(&mut rt, 0.1);
            draw(&mut rt, 0.2);
            let mut asked = commands(&mut rt.state);
            let found = result.is_ok();
            arrives(&mut rt, 2, result);
            let mut files = fetches(asked());
            files.sort();
            assert_eq!(files, if found { vec![] } else { vec![1, 3] });
            let shown = rt.state.attach.pictures.values().filter(|p| matches!(p.shown, Shown::Ready(_))).count();
            assert_eq!(shown, if found { 2 } else { 0 });
        }
    }

    #[test]
    fn a_preview_nobody_looks_at_is_let_go() {
        let (mut rt, item, mut asked) = preview_on_screen(5_000_000);
        asked();
        rt.state.picture_seen(&item.source, item.preview.as_ref(), false);
        let small = item.preview.as_ref().unwrap().key();
        assert!(asked().iter().any(|c| matches!(c, Command::File(FileCommand::CancelFetch(k)) if *k == small)));
        assert!(rt.state.attach.pictures.is_empty());
        // Its message is deleted before it's here.
        rt.state.picture_seen(&item.source, item.preview.as_ref(), true);
        asked();
        apply(&mut rt.state, ServerMsg::MessageDeleted { channel: 1, message: 1 });
        assert!(asked().iter().any(|c| matches!(c, Command::File(FileCommand::CancelFetch(k)) if *k == small)));
        arrives(&mut rt, 2, Ok(crate::sunset_png(160, 90)));
        assert!(rt.state.attach.pictures.is_empty());

        // Or while the whole one is on its way to fill the window.
        let (mut rt, item, mut asked) = preview_on_screen(5_000_000);
        arrives(&mut rt, 2, Ok(crate::sunset_png(160, 90)));
        rt.state.open_picture(&item);
        asked();
        apply(&mut rt.state, ServerMsg::MessageDeleted { channel: 1, message: 1 });
        let whole = item.source.key();
        assert!(asked().iter().any(|c| matches!(c, Command::File(FileCommand::CancelFetch(k)) if *k == whole)));
    }

    #[test]
    fn photos_go_out_with_a_preview_where_thats_known() {
        let mut rt = app(chat);
        let s = &mut rt.state;
        let photo = crate::photo_previews::tests::photo();
        let attach = |s: &mut State, spot: &Spot| {
            let photo = Incoming::Bytes { name: "a.jpg".into(), bytes: photo.clone() };
            s.attach_files(spot.clone(), vec![photo, bytes("b.txt", 200_000)]);
            s.attach.drafts(spot).iter().map(|d| d.file.preview.is_some()).collect::<Vec<_>>()
        };
        assert_eq!(attach(s, &HERE), [true, false]);
        s.attach.drafts.clear();
        s.servers[0].protocol = attachment::PREVIEWS_SINCE - 1;
        assert_eq!(attach(s, &HERE), [false, false], "a server from before them has no use for it");
    }

    #[test]
    fn a_loaded_picture_opens_and_saves_without_downloading_it_again() {
        let dir = Scratch::new("attach-held");
        let (mut rt, item, mut asked) = loaded_picture();
        assert!(!open_downloads(&mut rt.state, &item, &mut asked));

        let to = dir.0.join("a.png");
        draw(&mut rt, 0.1);
        rt.click("msg-1/file-0/save");
        draw(&mut rt, 0.2);
        rt.resolve_file_dialog(Some(to.clone())).unwrap();
        draw(&mut rt, 0.3);
        assert!(!asked().iter().any(|c| matches!(c, Command::File(FileCommand::Fetch(_)))));
        assert_eq!(std::fs::read(&to).unwrap(), original_png(), "the file itself, not the picture made of it");
        assert!(rt.state.attach.is_saved(&item.source.key()) && rt.state.attach.saving.is_empty());

        // Deleted while the dialog was open: its server is asked, and says it's gone.
        let late = dir.0.join("late.png");
        rt.click("msg-1/file-0/save");
        draw(&mut rt, 0.4);
        apply(&mut rt.state, ServerMsg::MessageDeleted { channel: 1, message: 1 });
        rt.resolve_file_dialog(Some(late.clone())).unwrap();
        draw(&mut rt, 0.5);
        assert!(asked().iter().any(|c| matches!(c, Command::File(FileCommand::Fetch(_)))));
        assert!(!late.exists());
    }

    #[test]
    fn a_picture_you_may_not_have_any_more_isnt_opened_from_memory() {
        let event = |s: &mut State, event| s.apply(Event::Server { server: 1, event });
        type Lose = fn(&mut State);
        let lost: [(&str, Lose); 4] = [
            ("deleted", |s| apply(s, ServerMsg::MessageDeleted { channel: 1, message: 1 })),
            ("hidden channel", |s| apply(s, ServerMsg::ChannelsUpdated(Vec::new()))),
            ("left server", |s| s.remove_server(1)),
            ("other identity", |s| s.apply(Event::IdentitySwitched)),
        ];
        for (why, lose) in lost {
            let (mut rt, item, mut asked) = loaded_picture();
            lose(&mut rt.state);
            assert!(rt.state.attach.pictures.is_empty(), "{why}");
            assert!(open_downloads(&mut rt.state, &item, &mut asked), "{why}");
            // One that was on its way all the same isn't kept.
            let result = Ok(original_png().into());
            rt.state.apply(Event::File(FileEvent::Fetched { key: item.source.key(), result }));
            assert!(open_downloads(&mut rt.state, &item, &mut asked), "{why}");
        }

        // Out of reach it can't be downloaded, so it isn't opened either; and what you may see can
        // be different once you're back.
        let (mut rt, item, mut asked) = loaded_picture();
        let s = &mut rt.state;
        let (info, channels) = (s.servers[0].info.clone().unwrap(), s.servers[0].channels.clone());
        event(s, ServerEvent::Disconnected { reason: "lost".into() });
        assert!(open_downloads(s, &item, &mut asked));
        let (roles, users, categories) = Default::default();
        let version = fireside_proto::PROTOCOL_VERSION;
        event(s, ServerEvent::Connected { version, session: 1, info, roles, channels, users, categories });
        assert_eq!(s.servers[0].status, Status::Online);
        assert!(open_downloads(s, &item, &mut asked));
    }

    #[test]
    fn a_held_picture_is_only_ever_the_file_asked_for() {
        // Another server's with the same id.
        let (mut rt, item, mut asked) = loaded_picture();
        let s = &mut rt.state;
        s.servers[1].status = Status::Online;
        assert_eq!(s.servers[1].bookmark.id, 2);
        assert!(open_downloads(s, &picture_of(2, 1), &mut asked));
        assert!(!open_downloads(s, &item, &mut asked));

        // Or a direct message's, or another one from the same person.
        let mut rt = app(crate::dms);
        let s = &mut rt.state;
        let mut asked = commands(s);
        crate::load_demo_picture(s, dm_picture(1).source, Ok(original_png()));
        assert!(!open_downloads(s, &dm_picture(1), &mut asked));
        assert!(open_downloads(s, &dm_picture(2), &mut asked));
        assert!(open_downloads(s, &item, &mut asked));
        // No server you share is connected.
        s.servers.iter_mut().for_each(|s| s.status = Status::Offline);
        assert!(open_downloads(s, &dm_picture(1), &mut asked));
    }

    #[test]
    fn a_direct_messages_picture_isnt_held_once_a_server_that_may_have_had_it_is_gone() {
        type Lose = fn(&mut State);
        let lost: [(&str, Lose); 4] = [
            ("reconnecting", |s| s.connect(0)),
            ("disconnected", |s| {
                let event = ServerEvent::Disconnected { reason: "lost".into() };
                s.apply(Event::Server { server: 1, event });
            }),
            ("removed", |s| s.remove_server(1)),
            ("direct messages off", |s| {
                let info = s.servers[0].info.clone().unwrap();
                apply(s, ServerMsg::ServerUpdated(fireside_proto::ServerInfo { direct_messages: false, ..info }));
            }),
        ];
        // Another server you share stays connected, and might not have been given the file.
        let shared = |s: &mut State| {
            let (info, protocol) = (s.servers[0].info.clone(), s.servers[0].protocol);
            let other = &mut s.servers[1];
            (other.status, other.info, other.protocol) = (Status::Online, info, protocol);
            let id = other.bookmark.id;
            s.dms.conversations.get_mut(PEER).unwrap().contact.seen_on.extend([1, id]);
            let item = dm_picture(1);
            crate::load_demo_picture(s, item.source.clone(), Ok(original_png()));
            let asked = commands(s);
            (item, asked)
        };
        for (why, lose) in lost {
            let mut rt = app(crate::dms);
            let (item, mut asked) = shared(&mut rt.state);
            let s = &mut rt.state;
            assert!(!open_downloads(s, &item, &mut asked), "{why}");
            lose(s);
            assert!(s.dm_servers(PEER).any(|s| s.supports(attachment::SINCE)), "{why}: the other one is still there");
            assert!(open_downloads(s, &item, &mut asked), "{why}");
            // Downloaded since, from the other one, it's held again.
            let fetched = |s: &mut State| {
                let (key, result) = (item.source.key(), Ok(original_png().into()));
                s.apply(Event::File(FileEvent::Fetched { key, result }));
            };
            s.open_picture(&item);
            fetched(s);
            assert!(!open_downloads(s, &item, &mut asked), "{why}");
        }
        // One that was on its way when that happened is shown, but not held.
        for (why, lose) in lost {
            let mut rt = app(crate::dms);
            let (item, mut asked) = shared(&mut rt.state);
            let s = &mut rt.state;
            s.load_picture(&item.source, None, false);
            lose(s);
            let (key, result) = (item.source.key(), Ok(original_png().into()));
            s.apply(Event::File(FileEvent::Fetched { key: key.clone(), result }));
            assert!(matches!(s.attach.picture(&key), Some(Shown::Ready(_))), "{why}");
            assert!(open_downloads(s, &item, &mut asked), "{why}");
        }
        // Nor is one that was being saved then, though the picture was asked for since.
        let dir = Scratch::new("attach-overlap");
        for ((why, lose), open) in lost.into_iter().flat_map(|l| [(l, false), (l, true)]) {
            let mut rt = app(crate::dms);
            let (item, mut asked) = shared(&mut rt.state);
            let s = &mut rt.state;
            let key = item.source.key();
            let to = FileHandle::from_path(dir.0.join("a.png"));
            s.attach.saving.insert(key.clone(), Saving { to, received: 0 });
            lose(s);
            if open {
                s.open_picture(&item);
            } else {
                s.load_picture(&item.source, None, false);
            }
            s.apply(Event::File(FileEvent::Fetched { key: key.clone(), result: Ok(original_png().into()) }));
            assert!(s.attach.is_saved(&key), "{why}");
            assert!(open_downloads(s, &item, &mut asked), "{why}, opened: {open}");
        }
    }

    #[test]
    fn a_picture_that_isnt_held_is_downloaded_and_then_is() {
        let (mut rt, item, mut asked) = loaded_picture();
        let s = &mut rt.state;
        let key = item.source.key();
        let fetched = |s: &mut State, result| s.apply(Event::File(FileEvent::Fetched { key: key.clone(), result }));
        s.attach.pictures.get_mut(&key).unwrap().original = None;
        assert!(open_downloads(s, &item, &mut asked));
        // It fails, or it's closed before it's here.
        s.open_picture(&item);
        fetched(s, Err("the connection to the server was lost".into()));
        assert!(matches!(s.attach.viewer.as_ref().unwrap().shown, Shown::Failed(_)));
        assert!(open_downloads(s, &item, &mut asked));
        fetched(s, Ok(original_png().into()));
        assert!(open_downloads(s, &item, &mut asked), "closed: nobody asked for it any more");
        s.open_picture(&item);
        fetched(s, Ok(original_png().into()));
        assert!(!open_downloads(s, &item, &mut asked), "saving it from there doesn't download it either");
        // Loading it in chat again starts over.
        s.load_picture(&item.source, None, false);
        assert!(open_downloads(s, &item, &mut asked));
        fetched(s, Ok(b"not a picture"[..].into()));
        assert!(s.attach.pictures[&key].original.is_none());
    }

    #[test]
    fn original_files_stay_within_their_limit() {
        let mut s = crate::offline_state();
        let mut keys = Vec::new();
        for n in 0..5 {
            let source = picture_of(1, n).source;
            keys.push(source.key());
            s.load_picture(&source, None, false);
        }
        // Only the first is on screen.
        keys[1..].iter().for_each(|key| s.attach.pictures.get_mut(key).unwrap().seen = false);
        let held = |s: &State| -> Vec<bool> { keys.iter().map(|k| s.attach.pictures[k].original.is_some()).collect() };
        let quarter: Arc<[u8]> = vec![0; MAX_ORIGINAL_BYTES / 4].into();
        keys[..4].iter().for_each(|key| s.attach.keep_original(key, &quarter));
        assert_eq!(held(&s), [true, true, true, true, false], "exactly the limit fits");
        s.attach.keep_original(&keys[4], &quarter);
        assert_eq!(held(&s), [true, false, true, true, true], "the oldest off screen goes");
        // One that would never fit pushes nothing out.
        s.attach.keep_original(&keys[1], &vec![0; MAX_ORIGINAL_BYTES + 1].into());
        assert_eq!(held(&s), [true, false, true, true, true]);
        s.attach.keep_original(&keys[1], &vec![0; MAX_ORIGINAL_BYTES].into());
        assert_eq!(held(&s), [false, true, false, false, false]);
    }

    #[test]
    fn only_so_many_pictures_are_kept() {
        let mut s = crate::offline_state();
        crate::ensure_image_cache(&mut s);
        for n in 0..MAX_PICTURES as u32 + 5 {
            let mut id = [0; 16];
            id[..4].copy_from_slice(&n.to_le_bytes());
            let source = Source::Channel { server: 1, id: fireside_proto::AttachmentId(id), size: 1 };
            s.picture_seen(&source, None, true);
            let result = Err("no".into());
            s.apply(Event::File(FileEvent::Fetched { key: source.key(), result }));
            // The first few stay on screen.
            if n > 2 {
                s.picture_seen(&source, None, false);
            }
        }
        assert_eq!(s.attach.pictures.len(), MAX_PICTURES);
        assert_eq!(s.attach.pictures.values().filter(|p| s.attach.on_screen(p)).count(), 3);
    }

    #[test]
    fn another_identity_starts_with_nothing() {
        let mut rt = app(chat);
        let s = &mut rt.state;
        s.attach_files(HERE, vec![bytes("a", 1)]);
        s.send_draft();
        s.attach_files(HERE, vec![bytes("b", 1)]);
        let old = s.attach.outgoing[0].job;
        s.apply(Event::IdentitySwitched);
        assert!(s.attach.drafts.is_empty() && s.attach.outgoing.is_empty());
        s.attach.last_job += 1;
        assert!(s.attach.last_job > old);
    }
}
