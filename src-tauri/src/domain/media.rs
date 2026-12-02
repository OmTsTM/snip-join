use serde::{Deserialize, Serialize};

use super::time::Instant;

/// A decoded description of one video stream inside a source file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoStream {
    pub index: u32,
    pub codec: String,
    /// Codec name as stored, e.g. `h264`, before any friendly relabelling.
    pub codec_long: String,
    pub width: u32,
    pub height: u32,
    /// Rotation in degrees from container side data, normalised to 0/90/180/270.
    pub rotation: i32,
    pub frame_rate: f64,
    pub pixel_format: String,
    pub bit_rate: Option<u64>,
    /// Nominal colour primaries/transfer, used to decide whether an export needs
    /// explicit tone-mapping rather than a silent colour shift.
    pub color_primaries: Option<String>,
    pub color_transfer: Option<String>,
    pub color_space: Option<String>,
    /// The codec profile as the prober names it (`High`, `Main 10`), so a piece
    /// re-encoded to sit beside copied packets can be asked for the same one.
    #[serde(default)]
    pub profile: Option<String>,
}

impl VideoStream {
    /// Dimensions after container rotation is applied, which is what the viewer
    /// actually sees and therefore what the export must target.
    pub fn display_size(&self) -> (u32, u32) {
        if self.rotation == 90 || self.rotation == 270 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    /// True for transfer functions that need tone-mapping when the export target
    /// is standard dynamic range.
    pub fn is_high_dynamic_range(&self) -> bool {
        matches!(self.color_transfer.as_deref(), Some("smpte2084") | Some("arib-std-b67"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioStream {
    pub index: u32,
    pub codec: String,
    pub codec_long: String,
    pub sample_rate: u32,
    pub channels: u32,
    pub channel_layout: Option<String>,
    pub bit_rate: Option<u64>,
}

/// What kind of material a source holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MediaKind {
    /// Moving pictures. Its length is the file's own and cannot be exceeded.
    Motion,
    /// A single frame.
    ///
    /// A still has no length of its own — a container reports a fortieth of a
    /// second for a PNG, which is why one used to land on the timeline two
    /// pixels wide. The editor gives it a length instead, the export loops the
    /// frame to fill it, and the only real limit is how far the preview copy
    /// was built.
    Still,
}

/// How long a still is when it first lands on the timeline.
pub const STILL_DEFAULT_SECONDS: f64 = 5.0;

/// How far a still may be stretched.
///
/// Also the length its preview copy is encoded at, so scrubbing can never run
/// past the end of the picture. A minute is far longer than anyone holds a
/// title card, and encoding a minute of one unchanging frame costs about a
/// second because almost every macroblock is skipped.
pub const STILL_MAX_SECONDS: f64 = 60.0;

/// Whether the embedded web view can decode a source directly, or whether the
/// editor has to build a proxy before it can be scrubbed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Playability {
    /// The web view decodes the original file; no proxy needed.
    Native,
    /// The container or a codec is unsupported; a proxy is required for preview.
    NeedsProxy,
}

/// Everything the application knows about a source file after probing it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaSource {
    pub path: String,
    pub file_name: String,
    pub size_bytes: u64,
    /// Comma-separated container short names exactly as reported by the prober.
    pub container: String,
    /// How long a block of this medium is when it first lands on the timeline.
    pub duration: Instant,
    /// The longest a block of this medium may be trimmed to.
    ///
    /// The same as `duration` for moving pictures — a file cannot show more
    /// than it holds. For a still it is how far the frame may be stretched, and
    /// the length its preview copy was built at, so the two can never disagree
    /// about where scrubbing runs out.
    pub max_duration: Instant,
    pub kind: MediaKind,
    pub video: Option<VideoStream>,
    pub audio: Option<AudioStream>,
    pub playability: Playability,
    /// Whether a stream copy may begin at any of this file's keyframes.
    ///
    /// False for an open-GOP or intra-refresh recording, where the prober
    /// flags plain I-frames as keyframes and a copy started on one decodes
    /// against pictures the piece does not carry.
    #[serde(default)]
    pub idr_keyframes: bool,
}

impl MediaSource {
    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    pub fn is_still(&self) -> bool {
        self.kind == MediaKind::Still
    }

    /// Whether an export can copy this file's packets and re-encode only the
    /// frames beside each cut.
    ///
    /// Two codecs, because the pieces are joined as an MPEG transport stream
    /// with the parameter sets carried in-band before every keyframe, which is
    /// what lets a re-encoded stretch sit beside copied packets it shares no
    /// header with. And only from a container with an index, so a seek lands on
    /// the keyframe it was asked for rather than somewhere near it.
    pub fn supports_smart_cut(&self) -> bool {
        if self.is_still() {
            return false;
        }
        let Some(video) = self.video.as_ref() else {
            return false;
        };
        // A piece is copied from a keyframe, so the keyframes have to be the
        // kind a copy may begin at.
        if !self.idr_keyframes {
            return false;
        }
        let codec_ok = matches!(video.codec.as_str(), "h264" | "hevc");
        let container_ok =
            self.container.split(',').map(str::trim).any(|name| INDEXED_CONTAINERS.contains(&name));
        codec_ok && container_ok
    }

    /// Whether the preview copy can carry this file's pictures over untouched.
    ///
    /// A transport stream or a Matroska file of plain H.264 is refused by the
    /// web view for its container, not its pictures. Moving those packets into
    /// an MP4 is a pass over the disk, where re-encoding them is a pass over
    /// every frame: a feature-length recording took minutes to open, and a
    /// five hour one looked as if it never would. The copy keeps the source's
    /// full size, which the web view plays as readily as any native file.
    pub fn preview_copies_video(&self) -> bool {
        if self.is_still() {
            return false;
        }
        self.video.as_ref().is_some_and(|video| {
            MP4_VIDEO_COPY.contains(&video.codec.as_str())
                && video_is_web_decodable(video)
                // 4:2:2 and 4:4:4 H.264 are valid streams Chromium will not
                // decode, and a copy cannot change the chroma layout.
                && matches!(video.pixel_format.as_str(), "yuv420p" | "yuvj420p")
        })
    }

    /// Whether the preview copy can carry this file's sound over untouched.
    pub fn preview_copies_audio(&self) -> bool {
        self.audio.as_ref().is_some_and(|audio| MP4_AUDIO_COPY.contains(&audio.codec.as_str()))
    }
}

/// Video codecs that are both decoded by the web view and accepted by FFmpeg's
/// MP4 muxer. VP8 and Theora play but have no place in an MP4.
const MP4_VIDEO_COPY: &[&str] = &["h264", "vp9", "av1"];

/// The same for sound. Vorbis and PCM are left out for the same reason; a
/// broadcast recording's AC-3 or MP2 is not decoded at all, and is encoded.
const MP4_AUDIO_COPY: &[&str] = &["aac", "mp3", "opus", "flac"];

/// Containers whose index lets a seek land on exactly the keyframe asked for.
///
/// A transport stream has no index: FFmpeg guesses a byte offset from the bit
/// rate and reads forward, which can overshoot the keyframe wanted and start a
/// copy one group of pictures late.
const INDEXED_CONTAINERS: &[&str] = &["mp4", "mov", "m4v", "3gp", "matroska", "webm"];

/// Containers the embedded Chromium media stack can demux.
const WEB_CONTAINERS: &[&str] = &["mp4", "mov", "m4v", "webm", "ogg", "matroska"];

/// Video codecs Chromium decodes without relying on an optional OS component.
/// HEVC is deliberately excluded: playback depends on a hardware decoder plus an
/// OS codec pack, so treating it as native produces a silent black preview on
/// machines that lack either. Theora is excluded for the same symptom: Chromium
/// removed its decoder, and an `.ogv` loaded, seeked and drew nothing but black.
const WEB_VIDEO_CODECS: &[&str] = &["h264", "vp8", "vp9", "av1"];

const WEB_AUDIO_CODECS: &[&str] = &["aac", "mp3", "opus", "vorbis", "flac", "pcm_s16le"];

/// Decides whether a probed source can be previewed directly.
///
/// The rule is intentionally conservative. A false `Native` means the user sees
/// a black frame with no explanation; a false `NeedsProxy` only costs one
/// background transcode, so the cheap failure is the one we bias toward.
pub fn classify_playability(
    container: &str,
    video: Option<&VideoStream>,
    audio: Option<&AudioStream>,
) -> Playability {
    let container_ok =
        container.split(',').map(str::trim).any(|name| WEB_CONTAINERS.contains(&name));
    if !container_ok {
        return Playability::NeedsProxy;
    }

    // Matroska carries almost anything; Chromium only accepts the WebM subset.
    let is_matroska = container.split(',').map(str::trim).any(|n| n == "matroska");

    if let Some(v) = video {
        if !video_is_web_decodable(v) {
            return Playability::NeedsProxy;
        }
        if is_matroska && !matches!(v.codec.as_str(), "vp8" | "vp9" | "av1") {
            return Playability::NeedsProxy;
        }
    }

    if let Some(a) = audio {
        if !WEB_AUDIO_CODECS.contains(&a.codec.as_str()) {
            return Playability::NeedsProxy;
        }
    }

    Playability::Native
}

/// Whether the web view can decode a video stream, whatever it is packed in.
fn video_is_web_decodable(video: &VideoStream) -> bool {
    if !WEB_VIDEO_CODECS.contains(&video.codec.as_str()) {
        return false;
    }
    // 10-bit and higher pixel formats have no software fallback in the web view.
    let deep = video.pixel_format.contains("10le")
        || video.pixel_format.contains("12le")
        || video.pixel_format.contains("p010");
    !deep && !video.is_high_dynamic_range()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(codec: &str, pix: &str) -> VideoStream {
        VideoStream {
            index: 0,
            codec: codec.to_string(),
            codec_long: codec.to_string(),
            width: 1920,
            height: 1080,
            rotation: 0,
            frame_rate: 30.0,
            pixel_format: pix.to_string(),
            bit_rate: Some(8_000_000),
            color_primaries: None,
            color_transfer: None,
            color_space: None,
            profile: None,
        }
    }

    #[test]
    fn plain_h264_mp4_plays_natively() {
        assert_eq!(
            classify_playability("mov,mp4,m4a,3gp,3g2,mj2", Some(&video("h264", "yuv420p")), None),
            Playability::Native
        );
    }

    #[test]
    fn hevc_and_exotic_containers_need_a_proxy() {
        assert_eq!(
            classify_playability("mov,mp4", Some(&video("hevc", "yuv420p")), None),
            Playability::NeedsProxy
        );
        assert_eq!(
            classify_playability("avi", Some(&video("h264", "yuv420p")), None),
            Playability::NeedsProxy
        );
    }

    #[test]
    fn h264_inside_matroska_needs_a_proxy() {
        assert_eq!(
            classify_playability("matroska,webm", Some(&video("h264", "yuv420p")), None),
            Playability::NeedsProxy,
            "Chromium demuxes Matroska only for the WebM codec subset"
        );
    }

    #[test]
    fn ten_bit_needs_a_proxy() {
        assert_eq!(
            classify_playability("mov,mp4", Some(&video("h264", "yuv420p10le")), None),
            Playability::NeedsProxy
        );
    }

    #[test]
    fn rotation_swaps_display_dimensions() {
        let mut v = video("h264", "yuv420p");
        v.rotation = 90;
        assert_eq!(v.display_size(), (1080, 1920));
    }

    fn transport_stream(video: VideoStream, audio_codec: &str) -> MediaSource {
        MediaSource {
            path: "C:/rec/live.ts".into(),
            file_name: "live.ts".into(),
            size_bytes: 1000,
            container: "mpegts".into(),
            duration: Instant::new(60.0).unwrap(),
            max_duration: Instant::new(60.0).unwrap(),
            kind: MediaKind::Motion,
            video: Some(video),
            audio: Some(AudioStream {
                index: 1,
                codec: audio_codec.into(),
                codec_long: audio_codec.into(),
                sample_rate: 48_000,
                channels: 2,
                channel_layout: None,
                bit_rate: None,
            }),
            playability: Playability::NeedsProxy,
            idr_keyframes: true,
        }
    }

    /// A transport stream of plain H.264 and AAC is refused for its container
    /// alone, so its preview is a move into an MP4, not a re-encode.
    #[test]
    fn a_transport_stream_of_web_codecs_is_previewed_by_copying() {
        let ts = transport_stream(video("h264", "yuv420p"), "aac");
        assert_eq!(
            classify_playability(&ts.container, ts.video.as_ref(), ts.audio.as_ref()),
            Playability::NeedsProxy
        );
        assert!(ts.preview_copies_video());
        assert!(ts.preview_copies_audio());
    }

    #[test]
    fn broadcast_sound_is_encoded_while_the_pictures_are_copied() {
        let ts = transport_stream(video("h264", "yuv420p"), "ac3");
        assert!(ts.preview_copies_video());
        assert!(!ts.preview_copies_audio());
    }

    #[test]
    fn theora_is_previewed_through_a_copy_because_chromium_dropped_it() {
        let theora = video("theora", "yuv420p");
        assert_eq!(classify_playability("ogg", Some(&theora), None), Playability::NeedsProxy);
        assert_eq!(
            classify_playability("ogg", Some(&video("vp8", "yuv420p")), None),
            Playability::Native
        );
    }

    #[test]
    fn pictures_the_web_view_cannot_decode_are_never_copied() {
        for (codec, pix) in [
            ("hevc", "yuv420p"),
            ("mpeg2video", "yuv420p"),
            ("h264", "yuv420p10le"),
            ("h264", "yuv422p"),
            ("vp8", "yuv420p"),
        ] {
            let ts = transport_stream(video(codec, pix), "aac");
            assert!(!ts.preview_copies_video(), "{codec} {pix}");
        }
    }

    #[test]
    fn a_still_is_never_copied() {
        let mut still = transport_stream(video("h264", "yuv420p"), "aac");
        still.kind = MediaKind::Still;
        assert!(!still.preview_copies_video());
    }
}
