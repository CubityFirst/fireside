//! Video in voice channels (screen shares and cameras): control types and the per-frame stream
//! layout.
//!
//! Someone in a voice channel starts a video stream (a screen, a window or a camera) with
//! [`crate::ClientMsg::StartVideo`]. Everyone else in that channel can watch it with
//! [`crate::ClientMsg::WatchVideo`]. The server never decodes video: it forwards encoded frames to
//! viewers who asked for them.
//!
//! # Several streams per person
//!
//! A person can send more than one stream at once, say a screen share and two cameras. Each has a
//! [`StreamId`] the sender picks; streams are addressed as `(session, stream)`. The server allows
//! at most one screen or window stream and [`Limits::max_cameras`] camera streams per person.
//! Clients use [`SCREEN_STREAM`] for the screen share and higher ids for cameras, but that's only
//! a convention.
//!
//! # Two codecs
//!
//! Every stream comes in H.264, which everyone can play. Since [`AV1_SINCE`] it may come in AV1 too,
//! which looks better at the same bitrate. The sharer then encodes the same pictures twice, for as
//! long as there are viewers for both:
//!
//! 1. A sharer that has an encoder for it offers AV1, with [`ShareRequest::av1`].
//! 2. Viewers see that in [`VideoStream::av1`]. One that can play it gets its decoder ready, and
//!    says so by asking to watch again with `av1` set in [`crate::ClientMsg::WatchVideo`].
//! 3. The sharer finds it among the [`VideoStream::av1_viewers`], gets its encoder ready, and sends
//!    AV1 frames too (see [`FrameHeader::codec`]). The server sends each viewer one or the other,
//!    and changes viewers over at a keyframe.
//! 4. Once every viewer gets AV1, the sharer stops sending H.264. When it has to go back to that (its
//!    AV1 encoder failed, or has to be made again for another size), the first keyframe is marked
//!    [`FrameHeader::only`], and goes to everyone.
//!
//! Each codec counts its own frames, so whoever changes over goes by when they were captured.
//!
//! Older viewers never say they can play AV1, and older servers never tell the sharer that anyone
//! can, so neither ever gets any.
//!
//! # Frames travel on QUIC unidirectional streams, one stream per frame
//!
//! A frame is an H.264 access unit (Annex B) or an AV1 temporal unit (low-overhead format), often
//! tens of kilobytes and sometimes a few hundred (keyframes). Splitting that into datagrams means
//! any lost fragment ruins the frame and every frame after it until the next keyframe, so a lossy
//! link turns into a keyframe storm. A stream per frame lets QUIC retransmit the missing piece
//! instead, while frames still never wait behind each other (no head-of-line blocking across
//! streams). Stale frames are abandoned with a stream reset, so nothing queues without bound. Voice
//! keeps using datagrams.
//!
//! ```text
//! client -> server:  [STREAM_VIDEO_FRAME][FrameHeader (20 bytes)][encoded frame ...] FIN
//! server -> client:  [STREAM_VIDEO_FRAME][sender: u32 LE][FrameHeader][encoded frame ...] FIN
//! ```
//!
//! The first byte names the stream type so other features can use unidirectional streams later.
//! A frame is at most [`MAX_VIDEO_FRAME`] bytes of payload.

use serde::{Deserialize, Serialize};

use crate::{ChannelId, SessionId};

/// First byte of a unidirectional stream that carries one video frame.
pub const STREAM_VIDEO_FRAME: u8 = 0x56;
/// First version with AV1 (see the module docs).
pub const AV1_SINCE: u32 = 55;
/// Largest encoded frame either side accepts in one frame.
pub const MAX_VIDEO_FRAME: usize = 4 << 20;
/// Size of [`FrameHeader`] on the wire.
pub const FRAME_HEADER_LEN: usize = 20;
/// Smallest width or height a share may use.
pub const MIN_DIMENSION: u32 = 16;

/// Which of a sender's streams a message or frame is about.
pub type StreamId = u8;
/// The stream clients use for their screen share. Cameras use the ids after it.
pub const SCREEN_STREAM: StreamId = 0;

/// What a frame is encoded with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Codec {
    #[default]
    H264,
    Av1,
}

impl Codec {
    pub const ALL: [Self; 2] = [Self::H264, Self::Av1];
}

/// What a stream shows. Decides which of the server's [`Limits`] apply.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShareSource {
    #[default]
    Screen,
    Window,
    Camera,
}

impl ShareSource {
    pub fn is_camera(self) -> bool {
        self == Self::Camera
    }
}

/// What a sharer intends to send: encoded size and frame rate.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareRequest {
    pub source: ShareSource,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Its sound comes too, in datagrams (see [`crate::stream_sound`]). Never for cameras. Set it only
    /// where [`Limits::max_sound_bitrate`] allows some; what the server accepted says if it's on.
    #[serde(default)]
    pub sound: bool,
    /// It can come in AV1 too, for viewers that can play it.
    #[serde(default)]
    pub av1: bool,
}

/// The server's limits for one stream. Sent back with [`crate::ServerMsg::VideoAccepted`].
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoLimits {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    /// Bits per second. The server drops frames from a sharer that goes well over it.
    pub max_bitrate: u32,
}

impl VideoLimits {
    /// Fits `(width, height)` inside the limits, keeping the aspect ratio, never upscaling, and
    /// rounding down to even numbers (H.264 4:2:0 wants even sizes).
    pub fn fit(&self, width: u32, height: u32) -> (u32, u32) {
        fit_within(width, height, self.max_width, self.max_height)
    }

    /// Clamps a request to these limits.
    pub fn clamp(&self, request: ShareRequest) -> ShareRequest {
        let (width, height) = self.fit(request.width, request.height);
        ShareRequest { width, height, fps: request.fps.clamp(1, self.max_fps.max(1)), ..request }
    }
}

/// Everything a server allows, sent right after [`crate::ServerMsg::Welcome`] as
/// [`crate::ServerMsg::VideoLimits`] so a client can offer only what it will accept.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// For screen and window shares.
    pub screen: VideoLimits,
    /// For each camera.
    pub camera: VideoLimits,
    /// Cameras one person may send at once.
    pub max_cameras: u8,
    /// Bits per second for a screen share's sound, on top of the picture's. 0 for none: also what
    /// servers that don't know about it send, by leaving it out.
    #[serde(default)]
    pub max_sound_bitrate: u32,
    /// The server can send video to browsers. Older ones leave this out and never do.
    #[serde(default)]
    pub browsers: bool,
}

impl Limits {
    /// The limits for a stream showing `source`.
    pub fn for_source(&self, source: ShareSource) -> VideoLimits {
        if source.is_camera() { self.camera } else { self.screen }
    }
}

impl Default for Limits {
    /// What a client plans with before a server has said anything (and a server's defaults, other
    /// than for sound, which mustn't be sent unless a server says so).
    fn default() -> Self {
        Self {
            screen: VideoLimits { max_width: 1920, max_height: 1080, max_fps: 60, max_bitrate: 8_000_000 },
            camera: VideoLimits { max_width: 1280, max_height: 720, max_fps: 30, max_bitrate: 2_500_000 },
            max_cameras: 4,
            max_sound_bitrate: 0,
            browsers: false,
        }
    }
}

/// Scales `(width, height)` down to fit a `max_w` x `max_h` box, keeping the aspect ratio. Never
/// upscales. Results are even and at least [`MIN_DIMENSION`].
pub fn fit_within(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let (width, height) = (width.max(1) as u64, height.max(1) as u64);
    let (max_w, max_h) = (max_w.max(MIN_DIMENSION) as u64, max_h.max(MIN_DIMENSION) as u64);
    // Scale factor = min(1, max_w / width, max_h / height), applied in integers.
    let (w, h) = if width * max_h > height * max_w {
        if width > max_w { (max_w, height * max_w / width) } else { (width, height) }
    } else if height > max_h {
        (width * max_h / height, max_h)
    } else {
        (width, height)
    };
    let even = |v: u64| ((v as u32) & !1).max(MIN_DIMENSION);
    (even(w), even(h))
}

/// One live stream, as everyone on the server sees it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct VideoStream {
    /// The sender.
    pub session: SessionId,
    /// Which of the sender's streams this is.
    pub stream: StreamId,
    /// Voice channel it's in. Only people in this channel can watch.
    pub channel: ChannelId,
    pub source: ShareSource,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The sharer sends the shared application's sound with it.
    #[serde(default)]
    pub sound: bool,
    /// Sessions watching right now, if it's yours. Empty for everyone else's (older servers list
    /// theirs too).
    pub viewers: Vec<SessionId>,
    /// It can come in AV1 too.
    #[serde(default)]
    pub av1: bool,
    /// Those of `viewers` that get AV1 as soon as there is some. Empty unless `av1` is set.
    #[serde(default)]
    pub av1_viewers: Vec<SessionId>,
}

/// Per-frame metadata at the start of every video stream (after the stream type byte, and after
/// the sender on relayed streams).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub codec: Codec,
    /// For an H.264 keyframe: there's no AV1 (any more), so it's for everyone.
    pub only: bool,
    /// An IDR or AV1 key frame: decodable without anything before it.
    pub keyframe: bool,
    /// Which of the sender's streams the frame belongs to.
    pub stream: StreamId,
    /// Increments by one per frame of this stream in this codec, wrapping. Gaps mean frames were dropped on the way.
    pub seq: u32,
    /// Sharer's wall clock when the frame was captured, microseconds since the Unix epoch. Only
    /// meaningful for latency if both clocks agree (e.g. tests on one machine).
    pub captured_us: u64,
    pub width: u16,
    pub height: u16,
}

const FLAG_KEYFRAME: u8 = 1;
const FLAG_ONLY: u8 = 2;

impl FrameHeader {
    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[0] = if self.keyframe { FLAG_KEYFRAME } else { 0 } | if self.only { FLAG_ONLY } else { 0 };
        out[1] = self.stream;
        out[2] = self.codec as u8;
        // out[3] reserved.
        out[4..8].copy_from_slice(&self.seq.to_le_bytes());
        out[8..16].copy_from_slice(&self.captured_us.to_le_bytes());
        out[16..18].copy_from_slice(&self.width.to_le_bytes());
        out[18..20].copy_from_slice(&self.height.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8; FRAME_HEADER_LEN]) -> Self {
        Self {
            // Before AV1 this was reserved, and always 0.
            codec: if bytes[2] == Codec::Av1 as u8 { Codec::Av1 } else { Codec::H264 },
            only: bytes[0] & FLAG_ONLY != 0,
            keyframe: bytes[0] & FLAG_KEYFRAME != 0,
            stream: bytes[1],
            seq: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            captured_us: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            width: u16::from_le_bytes(bytes[16..18].try_into().unwrap()),
            height: u16::from_le_bytes(bytes[18..20].try_into().unwrap()),
        }
    }
}

/// The bytes a sharer writes at the start of a frame stream, before the payload.
pub fn outgoing_prefix(header: &FrameHeader) -> [u8; 1 + FRAME_HEADER_LEN] {
    let mut out = [0u8; 1 + FRAME_HEADER_LEN];
    out[0] = STREAM_VIDEO_FRAME;
    out[1..].copy_from_slice(&header.encode());
    out
}

/// The bytes the server writes at the start of a relayed frame stream, before the payload.
pub fn relayed_prefix(sender: SessionId, header: &FrameHeader) -> [u8; 5 + FRAME_HEADER_LEN] {
    let mut out = [0u8; 5 + FRAME_HEADER_LEN];
    out[0] = STREAM_VIDEO_FRAME;
    out[1..5].copy_from_slice(&sender.to_le_bytes());
    out[5..].copy_from_slice(&header.encode());
    out
}

/// A whole frame read off a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReadFrameError {
    #[error("not a video stream")]
    WrongStreamType,
    #[error("frame is larger than {MAX_VIDEO_FRAME} bytes")]
    TooLarge,
    #[error("stream ended inside the frame header")]
    Truncated,
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// Reads the rest of a sharer's frame stream, after the caller has read the
/// [`STREAM_VIDEO_FRAME`] byte. The payload runs to the end of the stream.
pub async fn read_outgoing<R>(r: &mut R) -> Result<Frame, ReadFrameError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut header = [0u8; FRAME_HEADER_LEN];
    r.read_exact(&mut header).await.map_err(truncated)?;
    let header = FrameHeader::decode(&header);
    let payload = read_payload(r).await?;
    Ok(Frame { header, payload })
}

/// Reads a whole relayed frame stream (from the [`STREAM_VIDEO_FRAME`] byte on) into
/// `(sender, frame)`.
pub async fn read_relayed<R>(r: &mut R) -> Result<(SessionId, Frame), ReadFrameError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut kind = [0u8; 1];
    r.read_exact(&mut kind).await.map_err(truncated)?;
    if kind[0] != STREAM_VIDEO_FRAME {
        return Err(ReadFrameError::WrongStreamType);
    }
    let mut sender = [0u8; 4];
    r.read_exact(&mut sender).await.map_err(truncated)?;
    let frame = read_outgoing(r).await?;
    Ok((SessionId::from_le_bytes(sender), frame))
}

fn truncated(e: std::io::Error) -> ReadFrameError {
    if e.kind() == std::io::ErrorKind::UnexpectedEof { ReadFrameError::Truncated } else { e.into() }
}

async fn read_payload<R>(r: &mut R) -> Result<Vec<u8>, ReadFrameError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut payload = Vec::new();
    // One byte past the limit tells "exactly at the limit" from "over it".
    let read = r.take(MAX_VIDEO_FRAME as u64 + 1).read_to_end(&mut payload).await?;
    if read > MAX_VIDEO_FRAME {
        return Err(ReadFrameError::TooLarge);
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, ReadBuf};

    use super::*;

    /// Hands out its bytes a few at a time, like a QUIC stream delivering packets.
    struct Trickle {
        data: Vec<u8>,
        at: usize,
        chunk: usize,
    }

    impl AsyncRead for Trickle {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let n = self.chunk.min(buf.remaining()).min(self.data.len() - self.at);
            let at = self.at;
            buf.put_slice(&self.data[at..at + n]);
            self.at += n;
            Poll::Ready(Ok(()))
        }
    }

    fn header(seq: u32) -> FrameHeader {
        FrameHeader {
            codec: if seq.is_multiple_of(3) { Codec::H264 } else { Codec::Av1 },
            only: seq.is_multiple_of(4),
            keyframe: seq.is_multiple_of(2),
            stream: (seq % 3) as u8,
            seq,
            captured_us: 1_700_000_000_000_000 + seq as u64,
            width: 1920,
            height: 1080,
        }
    }

    #[test]
    fn header_round_trips() {
        for seq in [0, 1, u32::MAX] {
            let h = header(seq);
            assert_eq!(FrameHeader::decode(&h.encode()), h);
        }
    }

    #[tokio::test]
    async fn relayed_frames_reassemble_from_small_chunks() {
        let payload: Vec<u8> = (0..70_000u32).map(|i| (i * 7) as u8).collect();
        let mut wire = relayed_prefix(42, &header(9)).to_vec();
        wire.extend_from_slice(&payload);
        for chunk in [1, 3, 1200, 65_536] {
            let mut stream = Trickle { data: wire.clone(), at: 0, chunk };
            let (sender, frame) = read_relayed(&mut stream).await.unwrap();
            assert_eq!(sender, 42);
            assert_eq!(frame.header, header(9));
            assert_eq!(frame.payload, payload);
        }
    }

    #[tokio::test]
    async fn outgoing_frames_round_trip_and_bad_streams_fail() {
        let mut wire = outgoing_prefix(&header(4)).to_vec();
        wire.extend_from_slice(b"h264");
        let mut stream = Trickle { data: wire[1..].to_vec(), at: 0, chunk: 5 };
        let frame = read_outgoing(&mut stream).await.unwrap();
        assert_eq!(frame.payload, b"h264");

        let mut cut = Trickle { data: wire[1..10].to_vec(), at: 0, chunk: 4 };
        assert!(matches!(read_outgoing(&mut cut).await, Err(ReadFrameError::Truncated)));
        let mut other = Trickle { data: vec![0x01, 0, 0, 0, 0], at: 0, chunk: 5 };
        assert!(matches!(read_relayed(&mut other).await, Err(ReadFrameError::WrongStreamType)));
    }

    #[tokio::test]
    async fn oversized_frames_are_refused() {
        let mut wire = outgoing_prefix(&header(1))[1..].to_vec();
        wire.resize(FRAME_HEADER_LEN + MAX_VIDEO_FRAME, 0);
        let mut exact = Trickle { data: wire.clone(), at: 0, chunk: 1 << 20 };
        assert_eq!(read_outgoing(&mut exact).await.unwrap().payload.len(), MAX_VIDEO_FRAME);
        wire.push(0);
        let mut over = Trickle { data: wire, at: 0, chunk: 1 << 20 };
        assert!(matches!(read_outgoing(&mut over).await, Err(ReadFrameError::TooLarge)));
    }

    #[test]
    fn sizes_fit_keeping_aspect() {
        assert_eq!(fit_within(3840, 2160, 1920, 1080), (1920, 1080));
        assert_eq!(fit_within(2560, 1440, 1280, 720), (1280, 720));
        // Never upscales.
        assert_eq!(fit_within(1280, 720, 1920, 1080), (1280, 720));
        // Ultrawide is limited by width, portrait by height.
        assert_eq!(fit_within(3440, 1440, 1920, 1080), (1920, 802));
        assert_eq!(fit_within(1080, 1920, 1920, 1080), (606, 1080));
        // Odd sizes round down to even.
        assert_eq!(fit_within(1001, 777, 4000, 4000), (1000, 776));
        let limits = VideoLimits { max_width: 1920, max_height: 1080, max_fps: 30, max_bitrate: 1 };
        let req =
            ShareRequest { source: ShareSource::Window, width: 2560, height: 1600, fps: 60, sound: true, av1: true };
        assert_eq!(limits.clamp(req), ShareRequest { width: 1728, height: 1080, fps: 30, ..req });
    }

    /// What peers from before stream sound and AV1 send, and what they make of what's new.
    #[test]
    fn sound_and_av1_are_off_with_older_peers() {
        use crate::ClientMsg;

        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct OldRequest {
            source: ShareSource,
            width: u32,
            height: u32,
            fps: u32,
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct OldLimits {
            screen: VideoLimits,
            camera: VideoLimits,
            max_cameras: u8,
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct OldStream {
            session: SessionId,
            stream: StreamId,
            channel: ChannelId,
            source: ShareSource,
            width: u32,
            height: u32,
            fps: u32,
            viewers: Vec<SessionId>,
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        enum OldMsg {
            StartVideo { stream: StreamId, request: OldRequest },
            WatchVideo { session: SessionId, stream: StreamId },
        }
        fn over<A: Serialize, B: serde::de::DeserializeOwned>(value: &A) -> B {
            let mut wire = Vec::new();
            ciborium::into_writer(value, &mut wire).unwrap();
            ciborium::from_reader(wire.as_slice()).unwrap()
        }
        let old = || OldRequest { source: ShareSource::Window, width: 64, height: 32, fps: 30 };
        let new = |on| ShareRequest { source: ShareSource::Window, width: 64, height: 32, fps: 30, sound: on, av1: on };
        let source = ShareSource::Window;
        let old_stream = || OldStream {
            session: 7,
            stream: 0,
            channel: 3,
            source,
            width: 64,
            height: 32,
            fps: 30,
            viewers: vec![8],
        };
        // From old to new: neither.
        assert_eq!(over::<_, ShareRequest>(&old()), new(false));
        let limits = Limits::default();
        let sent = OldLimits { screen: limits.screen, camera: limits.camera, max_cameras: 4 };
        let old_server = over::<_, Limits>(&sent);
        assert_eq!((old_server.max_sound_bitrate, old_server.browsers), (0, false));
        let watch = over::<_, ClientMsg>(&OldMsg::WatchVideo { session: 7, stream: 0 });
        assert_eq!(watch, ClientMsg::WatchVideo { session: 7, stream: 0, sound: false, av1: false });
        let mut stream = over::<_, VideoStream>(&old_stream());
        assert!(!stream.sound && !stream.av1 && stream.av1_viewers.is_empty());
        // From new to old: the rest is still understood.
        let start = ClientMsg::StartVideo { stream: 0, request: new(true) };
        assert_eq!(over::<_, OldMsg>(&start), OldMsg::StartVideo { stream: 0, request: old() });
        assert_eq!(over::<_, OldLimits>(&Limits { max_sound_bitrate: 9, browsers: true, ..limits }), sent);
        let watch = ClientMsg::WatchVideo { session: 7, stream: 0, sound: true, av1: true };
        assert_eq!(over::<_, OldMsg>(&watch), OldMsg::WatchVideo { session: 7, stream: 0 });
        (stream.sound, stream.av1, stream.av1_viewers) = (true, true, vec![8]);
        assert_eq!(over::<_, OldStream>(&stream), old_stream());
        // Frames from before AV1 had a zero where the codec is.
        assert_eq!(FrameHeader { codec: Codec::H264, ..header(4) }.encode()[2], 0);
    }
}
