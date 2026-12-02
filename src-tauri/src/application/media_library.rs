use std::path::{Path, PathBuf};

use crate::application::error::AppResult;
use crate::domain::media::{MediaSource, Playability};
use crate::infrastructure::ffmpeg::{keyframes, probe};
use crate::infrastructure::paths;

/// Validates a path and inspects the media behind it.
pub async fn open(raw_path: &str) -> AppResult<MediaSource> {
    let path = paths::validate_input(raw_path)?;
    let mut source = probe::probe(&path).await?;

    // Asked once, here, because it is a property of how the file was encoded
    // and the answer decides whether an export may copy it at all. A still has
    // nothing to seek into and no keyframes to judge.
    source.idr_keyframes = match source.video.as_ref() {
        Some(video) if !source.is_still() => {
            keyframes::keyframes_are_idr(&path, &video.codec, source.duration.seconds())
                .await
                .unwrap_or(false)
        }
        _ => false,
    };

    Ok(source)
}

/// Where a scrubbing proxy for this source should live.
///
/// The name is derived from the file's identity rather than its title, so two
/// different clips that happen to share a name cannot collide, and reopening the
/// same clip reuses the proxy instead of transcoding it again.
pub fn proxy_path(source: &MediaSource) -> PathBuf {
    let fingerprint = fingerprint(source);
    // Not the `proxy-` names earlier versions wrote. Those were written under
    // their final name, so one interrupted by a closed window or a restart is
    // indistinguishable from a finished one; a new name means none of them is
    // ever trusted, and the startup sweep removes them with the folder once it
    // has gone unused.
    proxy_dir().join(format!("preview-{fingerprint:016x}.mp4"))
}

pub fn proxy_dir() -> PathBuf {
    paths::scratch_root().join("proxies")
}

/// Where a proxy is written while it is being built.
///
/// Only a finished proxy is given its real name, so `proxy_is_cached` can
/// never mistake a build that was interrupted for one that completed.
pub fn partial_proxy_path(proxy: &Path) -> PathBuf {
    let mut name = proxy.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// True when a usable proxy already exists on disk.
pub fn proxy_is_cached(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
}

pub fn needs_proxy(source: &MediaSource) -> bool {
    source.playability == Playability::NeedsProxy && source.has_video()
}

/// Identity of a source file, combining path, size and modification time.
///
/// Size and time are included so that replacing a file with different content
/// under the same name invalidates the cached proxy. Using content hashing would
/// be stronger but would mean reading gigabytes before the editor can open.
fn fingerprint(source: &MediaSource) -> u64 {
    let modified = std::fs::metadata(&source.path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut hash = FNV_OFFSET;
    for byte in source.path.to_lowercase().as_bytes() {
        hash = fnv_step(hash, *byte);
    }
    for byte in source.size_bytes.to_le_bytes() {
        hash = fnv_step(hash, byte);
    }
    for byte in modified.to_le_bytes() {
        hash = fnv_step(hash, byte);
    }
    hash
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn fnv_step(hash: u64, byte: u8) -> u64 {
    (hash ^ byte as u64).wrapping_mul(FNV_PRIME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::media::{MediaKind, MediaSource, VideoStream};
    use crate::domain::time::Instant;

    fn source(path: &str, playability: Playability, with_video: bool) -> MediaSource {
        MediaSource {
            path: path.into(),
            file_name: "x".into(),
            size_bytes: 100,
            container: "matroska".into(),
            duration: Instant::new(10.0).unwrap(),
            max_duration: Instant::new(10.0).unwrap(),
            kind: MediaKind::Motion,
            video: with_video.then(|| VideoStream {
                index: 0,
                codec: "hevc".into(),
                codec_long: "HEVC".into(),
                width: 1920,
                height: 1080,
                rotation: 0,
                frame_rate: 30.0,
                pixel_format: "yuv420p".into(),
                bit_rate: None,
                color_primaries: None,
                color_transfer: None,
                color_space: None,
                profile: None,
            }),
            audio: None,
            playability,
            idr_keyframes: true,
        }
    }

    #[test]
    fn only_unplayable_video_sources_need_a_proxy() {
        assert!(needs_proxy(&source("a.mkv", Playability::NeedsProxy, true)));
        assert!(!needs_proxy(&source("a.mp4", Playability::Native, true)));
        assert!(
            !needs_proxy(&source("a.flac", Playability::NeedsProxy, false)),
            "an audio-only source has nothing to preview"
        );
    }

    #[test]
    fn different_files_get_different_proxies() {
        let a = proxy_path(&source("C:/a.mkv", Playability::NeedsProxy, true));
        let b = proxy_path(&source("C:/b.mkv", Playability::NeedsProxy, true));
        assert_ne!(a, b);
    }

    #[test]
    fn the_same_file_maps_to_a_stable_proxy_name() {
        let a = proxy_path(&source("C:/a.mkv", Playability::NeedsProxy, true));
        let b = proxy_path(&source("C:/a.mkv", Playability::NeedsProxy, true));
        assert_eq!(a, b, "reopening a clip must reuse its proxy");
    }

    #[test]
    fn a_changed_size_invalidates_the_proxy() {
        let mut grown = source("C:/a.mkv", Playability::NeedsProxy, true);
        grown.size_bytes = 999;
        assert_ne!(
            proxy_path(&source("C:/a.mkv", Playability::NeedsProxy, true)),
            proxy_path(&grown)
        );
    }

    /// The name a finished proxy is looked up by is never the one it is
    /// written under, so an interrupted build is never read back as whole.
    #[test]
    fn a_proxy_is_built_under_a_name_it_is_never_looked_up_by() {
        let proxy = proxy_path(&source("C:/a.ts", Playability::NeedsProxy, true));
        let partial = partial_proxy_path(&proxy);
        assert_ne!(partial, proxy);
        assert_eq!(partial.parent(), proxy.parent());
        assert!(partial.to_string_lossy().ends_with(".mp4.part"));
    }
}
