//! End-to-end checks that drive real FFmpeg.
//!
//! The unit tests assert on the commands that get built; these assert on the
//! files that come out. That distinction matters because an argument list can be
//! perfectly well formed and still produce a video of the wrong length, or a
//! hole that is not actually black.
//!
//! A fixture is generated once per run rather than committed, so the suite has
//! no binary dependency and stays honest about what FFmpeg on this machine does.

use std::path::{Path, PathBuf};

use snipjoin_lib::application::{export_plan, media_library};
use snipjoin_lib::domain::edl::{Clip, EditList};
use snipjoin_lib::domain::export::{
    ExportMode, ExportSpec, QualityTarget, Restoration, RestorationLevel, ScaleTarget,
    UpscaleAlgorithm,
};
use snipjoin_lib::domain::media::MediaSource;
use snipjoin_lib::domain::time::{Instant, TimeRange};
use snipjoin_lib::infrastructure::executor;
use snipjoin_lib::infrastructure::ffmpeg::{
    capabilities, keyframes, locator, probe, runner, transcoder,
};

const FIXTURE_SECONDS: f64 = 30.0;

/// Holds one fixture while it is being produced.
///
/// The tests run in parallel and several share a fixture. Without this, one
/// test found a file another was still writing, took `exists()` for finished,
/// and failed to probe it — only ever on a cold run, which is every CI run.
/// One lock per file rather than one for all of them, because a fixture can
/// be built from another and would otherwise wait on itself.
async fn fixture_lock(path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    type Locks = std::sync::Mutex<
        std::collections::HashMap<PathBuf, std::sync::Arc<tokio::sync::Mutex<()>>>,
    >;
    static LOCKS: std::sync::OnceLock<Locks> = std::sync::OnceLock::new();

    let lock = LOCKS
        .get_or_init(Default::default)
        .lock()
        .expect("fixture locks")
        .entry(path.to_path_buf())
        .or_default()
        .clone();
    lock.lock_owned().await
}

fn workspace() -> PathBuf {
    let dir = std::env::temp_dir().join("snipjoin-e2e");
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}

/// Builds a thirty second clip with a distinct colour every ten seconds.
///
/// The colour bands are what make the assertions meaningful: after a cut, the
/// colour at a given timestamp says which part of the source survived, which a
/// duration check alone cannot.
async fn fixture() -> PathBuf {
    let path = workspace().join("source.mp4");
    let _guard = fixture_lock(&path).await;
    if path.exists() {
        return path;
    }

    let tools = locator::tools().expect("FFmpeg must be installed to run these tests");
    let filter = "color=c=red:s=320x180:r=30:d=10[a];\
                  color=c=green:s=320x180:r=30:d=10[b];\
                  color=c=blue:s=320x180:r=30:d=10[c];\
                  [a][b][c]concat=n=3:v=1:a=0[v]";

    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=48000:cl=stereo",
        "-filter_complex",
        filter,
        "-map",
        "[v]",
        "-map",
        "0:a",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-t",
        "30",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffmpeg, &args)
        .await
        .expect("the fixture could not be produced");

    path
}

/// A second clip, in colours the first fixture never shows.
///
/// Yellow and magenta are what make the assertions meaningful: a frame taken
/// from this file cannot be mistaken for one of the red, green or blue bands
/// of the first, so the output proves both inputs were read.
async fn second_fixture() -> PathBuf {
    let path = workspace().join("second.mp4");
    let _guard = fixture_lock(&path).await;
    if path.exists() {
        return path;
    }

    let tools = locator::tools().expect("FFmpeg must be installed to run these tests");
    let filter = "color=c=yellow:s=320x180:r=30:d=6[a];                  color=c=magenta:s=320x180:r=30:d=6[b];                  [a][b]concat=n=2:v=1:a=0[v]";

    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=48000:cl=stereo",
        "-filter_complex",
        filter,
        "-map",
        "[v]",
        "-map",
        "0:a",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-t",
        "12",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffmpeg, &args)
        .await
        .expect("the second fixture could not be produced");

    path
}

/// A single green picture, as a real PNG on disk.
///
/// Green rather than one of the fixture's own bands would be ambiguous, so this
/// is deliberately the same green: what the assertions turn on is the *length*
/// the still is stretched to, which no video in this suite could produce by
/// accident.
async fn still_fixture() -> PathBuf {
    let path = workspace().join("card.png");
    let _guard = fixture_lock(&path).await;
    if path.exists() {
        return path;
    }

    let tools = locator::tools().expect("FFmpeg must be installed to run these tests");
    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "color=c=green:s=320x180",
        "-frames:v",
        "1",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffmpeg, &args)
        .await
        .expect("the still fixture could not be produced");

    path
}

/// Inspects a file the way the application does when it opens one.
///
/// `probe` alone leaves `idr_keyframes` false, because settling it costs a
/// second process and probing stays one call; `media_library::open` is what
/// asks. A test that skips that question exercises a source the editor never
/// builds, and would have every copy refused for the wrong reason.
async fn opened(path: &Path) -> MediaSource {
    let mut source = probe::probe(path).await.expect("the file must probe");
    source.idr_keyframes = match source.video.as_ref() {
        Some(video) if !source.is_still() => {
            keyframes::keyframes_are_idr(path, &video.codec, source.duration.seconds())
                .await
                .unwrap_or(false)
        }
        _ => false,
    };
    source
}

/// Container duration of a produced file, in seconds.
async fn duration_of(path: &Path) -> f64 {
    let tools = locator::tools().unwrap();
    let args: Vec<String> = [
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=nw=1:nk=1",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffprobe, &args)
        .await
        .expect("duration")
        .trim()
        .parse()
        .expect("a numeric duration")
}

/// Average luma of the frame at `at` seconds, from 0 (black) to 255.
async fn luma_at(path: &Path, at: f64) -> f64 {
    let tools = locator::tools().unwrap();
    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-ss",
        &format!("{at:.3}"),
        "-i",
        &path.to_string_lossy(),
        "-frames:v",
        "1",
        "-vf",
        "scale=8:8,format=gray",
        "-f",
        "rawvideo",
        "pipe:1",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    let bytes = runner::run_capturing_bytes(&tools.ffmpeg, &args).await.expect("a decodable frame");
    assert!(!bytes.is_empty(), "no frame was returned at {at}s");

    bytes.iter().map(|b| *b as f64).sum::<f64>() / bytes.len() as f64
}

/// Dominant colour channel of the frame at `at` seconds.
async fn colour_at(path: &Path, at: f64) -> (u8, u8, u8) {
    let tools = locator::tools().unwrap();
    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-ss",
        &format!("{at:.3}"),
        "-i",
        &path.to_string_lossy(),
        "-frames:v",
        "1",
        "-vf",
        "scale=1:1,format=rgb24",
        "-f",
        "rawvideo",
        "pipe:1",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    let bytes = runner::run_capturing_bytes(&tools.ffmpeg, &args).await.expect("a decodable frame");
    assert!(bytes.len() >= 3, "no pixel was returned at {at}s");
    (bytes[0], bytes[1], bytes[2])
}

fn dominant(colour: (u8, u8, u8)) -> &'static str {
    let (r, g, b) = colour;
    if r > g + 40 && r > b + 40 {
        "red"
    } else if g > r + 40 && g > b + 40 {
        "green"
    } else if b > r + 40 && b > g + 40 {
        "blue"
    } else if r < 40 && g < 40 && b < 40 {
        "black"
    } else {
        "other"
    }
}

async fn probe_fixture() -> MediaSource {
    let path = fixture().await;
    opened(&path).await
}

/// Plans and runs an export, returning the destination.
async fn export(source: &MediaSource, edit: &EditList, spec: ExportSpec, name: &str) -> PathBuf {
    export_media(std::slice::from_ref(source), edit, spec, name).await
}

/// The same, for a timeline that draws on more than one file.
async fn export_media(
    media: &[MediaSource],
    edit: &EditList,
    spec: ExportSpec,
    name: &str,
) -> PathBuf {
    let (output, _) = export_media_planned(media, edit, spec, name).await;
    output
}

/// Plans with each file's keyframe index, as the application does, and answers
/// with the plan as well so a test can assert on what was copied.
async fn export_media_planned(
    media: &[MediaSource],
    edit: &EditList,
    spec: ExportSpec,
    name: &str,
) -> (PathBuf, export_plan::ExportPlan) {
    let output = workspace().join(name);
    let _ = std::fs::remove_file(&output);

    let mut cut_points = Vec::with_capacity(media.len());
    for source in media {
        cut_points.push(if source.is_still() {
            None
        } else {
            keyframes::probe(Path::new(&source.path)).await.ok()
        });
    }

    let caps = capabilities::capabilities().await.expect("capabilities");
    let plan = export_plan::plan(
        media,
        edit,
        &spec,
        caps,
        &output,
        &workspace(),
        &format!("test-{name}"),
        &cut_points,
    )
    .expect("the export must plan");
    let (_tx, rx) = tokio::sync::watch::channel(false);
    executor::run_plan(&plan, rx, |_| {})
        .await
        .unwrap_or_else(|e| panic!("export {name} failed: {e}"));

    assert!(output.exists(), "{name} produced no file");
    (output, plan)
}

/// Decoded frame count of a produced file.
async fn frames_of(path: &Path) -> u64 {
    let tools = locator::tools().unwrap();
    let args: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-count_frames",
        "-show_entries",
        "stream=nb_read_frames",
        "-of",
        "csv=p=0",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffprobe, &args)
        .await
        .expect("frame count")
        .trim()
        .trim_end_matches(',')
        .parse()
        .expect("a numeric frame count")
}

/// Everything the decoder complains about while reading the whole file.
///
/// A seam between a copied piece and a re-encoded one is where a decoder
/// finds a reference it does not have, and it says so here rather than in the
/// exit code, so this is the only check that sees it.
fn decode_errors(path: &Path) -> String {
    let tools = locator::tools().unwrap();
    let output = std::process::Command::new(&tools.ffmpeg)
        .args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("FFmpeg runs");
    String::from_utf8_lossy(&output.stderr).trim().to_string()
}

/// The frame index at which each colour band begins, frame by frame.
///
/// Every frame is reduced to one pixel and classified, with the timestamps
/// passed through so nothing is duplicated to fill a gap. This is what makes
/// "the cut landed on the frame" a statement about a frame number rather than
/// about a timestamp with a tolerance.
async fn band_changes(path: &Path) -> Vec<(usize, &'static str)> {
    let tools = locator::tools().unwrap();
    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-i",
        &path.to_string_lossy(),
        "-vf",
        "scale=1:1,format=rgb24",
        "-fps_mode",
        "passthrough",
        "-f",
        "rawvideo",
        "pipe:1",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    let bytes = runner::run_capturing_bytes(&tools.ffmpeg, &args).await.expect("frames");
    let mut changes = Vec::new();
    let mut previous = "";
    for (index, pixel) in bytes.chunks_exact(3).enumerate() {
        let colour = dominant((pixel[0], pixel[1], pixel[2]));
        if colour != previous {
            changes.push((index, colour));
            previous = colour;
        }
    }
    changes
}

/// Thirty seconds with a keyframe every three seconds and three B-frames
/// between references, in the same colour bands as the main fixture.
///
/// This is the shape of ordinary footage, and it is what the main fixture is
/// not: `ultrafast` writes no B-frames, so a cut bounded by decode timestamps
/// happens to come out right on it and wrong on everything a phone records.
async fn bframes_fixture() -> PathBuf {
    let path = workspace().join("bframes.mp4");
    let _guard = fixture_lock(&path).await;
    if path.exists() {
        return path;
    }

    let tools = locator::tools().expect("FFmpeg must be installed to run these tests");
    let filter = "color=c=red:s=320x180:r=30:d=10[a];\
                  color=c=green:s=320x180:r=30:d=10[b];\
                  color=c=blue:s=320x180:r=30:d=10[c];\
                  [a][b][c]concat=n=3:v=1:a=0[v]";

    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=48000:cl=stereo",
        "-filter_complex",
        filter,
        "-map",
        "[v]",
        "-map",
        "0:a",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-g",
        "90",
        "-bf",
        "3",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-t",
        "30",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffmpeg, &args)
        .await
        .expect("the B-frame fixture could not be produced");

    path
}

/// Twelve seconds of HEVC with open groups of pictures every second: every
/// keyframe but the first is followed in the file by pictures shown before it.
async fn open_gop_fixture() -> PathBuf {
    let path = workspace().join("open-gop.mp4");
    let _guard = fixture_lock(&path).await;
    if path.exists() {
        return path;
    }

    let tools = locator::tools().expect("FFmpeg must be installed to run these tests");
    let filter = "color=c=red:s=320x180:r=30:d=4[a];\
                  color=c=green:s=320x180:r=30:d=4[b];\
                  color=c=blue:s=320x180:r=30:d=4[c];\
                  [a][b][c]concat=n=3:v=1:a=0[v]";

    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=48000:cl=stereo",
        "-filter_complex",
        filter,
        "-map",
        "[v]",
        "-map",
        "0:a",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        "keyint=30:min-keyint=30:open-gop=1:bframes=2:scenecut=0:log-level=error",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-t",
        "12",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffmpeg, &args)
        .await
        .expect("the open-GOP fixture could not be produced");

    path
}

/// The B-frame fixture again, carrying the display matrix a phone writes for
/// a portrait recording: stored sideways, shown upright.
async fn rotated_fixture() -> PathBuf {
    let path = workspace().join("rotated.mp4");
    let _guard = fixture_lock(&path).await;
    if path.exists() {
        return path;
    }

    let source = bframes_fixture().await;
    let tools = locator::tools().expect("FFmpeg must be installed to run these tests");
    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-display_rotation",
        "-90",
        "-i",
        &source.to_string_lossy(),
        "-c",
        "copy",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffmpeg, &args)
        .await
        .expect("the rotated fixture could not be produced");

    path
}

#[tokio::test]
async fn removing_the_middle_and_joining_shortens_the_video() {
    let source = probe_fixture().await;
    assert_eq!(source.duration.seconds().round(), FIXTURE_SECONDS);

    // Remove the green band (10s to 20s) and close the hole.
    let edit = EditList::contiguous(vec![
        TimeRange::from_seconds(0.0, 10.0).unwrap(),
        TimeRange::from_seconds(20.0, 30.0).unwrap(),
    ])
    .unwrap();

    let spec = ExportSpec {
        mode: ExportMode::Precise,
        quality: QualityTarget::Balanced,
        ..ExportSpec::fast()
    };

    let output = export(&source, &edit, spec, "joined.mp4").await;

    let duration = duration_of(&output).await;
    assert!((duration - 20.0).abs() < 0.4, "expected a 20 second result, got {duration}");

    // Red still leads, and blue now starts where green used to be.
    assert_eq!(dominant(colour_at(&output, 5.0).await), "red");
    assert_eq!(
        dominant(colour_at(&output, 15.0).await),
        "blue",
        "the piece after the cut must move up to meet the piece before it"
    );
}

#[tokio::test]
async fn removing_the_middle_without_joining_leaves_a_black_silent_hole() {
    let source = probe_fixture().await;

    // The same removal, but the surviving pieces keep their original positions.
    let edit = EditList::new(vec![
        Clip::new(0, TimeRange::from_seconds(0.0, 10.0).unwrap(), Instant::ZERO),
        Clip::new(0, TimeRange::from_seconds(20.0, 30.0).unwrap(), Instant::new(20.0).unwrap()),
    ])
    .unwrap();

    let spec = ExportSpec {
        mode: ExportMode::Precise,
        quality: QualityTarget::Balanced,
        ..ExportSpec::fast()
    };

    let output = export(&source, &edit, spec, "gapped.mp4").await;

    let duration = duration_of(&output).await;
    assert!(
        (duration - 30.0).abs() < 0.4,
        "a hole must preserve the original length, got {duration}"
    );

    assert_eq!(dominant(colour_at(&output, 5.0).await), "red");
    assert!(
        luma_at(&output, 15.0).await < 4.0,
        "the hole must be black, not a frozen or repeated frame"
    );
    assert_eq!(
        dominant(colour_at(&output, 25.0).await),
        "blue",
        "material after the hole must stay where it was"
    );
}

#[tokio::test]
async fn blocks_can_be_reordered_and_the_export_follows() {
    let source = probe_fixture().await;

    // Blue first, then red, with green dropped entirely.
    let edit = EditList::contiguous(vec![
        TimeRange::from_seconds(20.0, 30.0).unwrap(),
        TimeRange::from_seconds(0.0, 10.0).unwrap(),
    ])
    .unwrap();

    let spec = ExportSpec {
        mode: ExportMode::Precise,
        quality: QualityTarget::Balanced,
        ..ExportSpec::fast()
    };

    let output = export(&source, &edit, spec, "reordered.mp4").await;

    assert_eq!(dominant(colour_at(&output, 5.0).await), "blue");
    assert_eq!(dominant(colour_at(&output, 15.0).await), "red");
}

#[tokio::test]
async fn a_stream_copy_produces_a_file_without_re_encoding() {
    let source = probe_fixture().await;

    let edit = EditList::contiguous(vec![
        TimeRange::from_seconds(0.0, 10.0).unwrap(),
        TimeRange::from_seconds(20.0, 30.0).unwrap(),
    ])
    .unwrap();

    let output = export(&source, &edit, ExportSpec::fast(), "copied.mp4").await;

    // A copy snaps to keyframes, so the length is approximate by design. The
    // check is that it landed in the right neighbourhood, not on the frame.
    let duration = duration_of(&output).await;
    assert!(
        (15.0..=25.0).contains(&duration),
        "a keyframe-snapped copy should be near 20 seconds, got {duration}"
    );
}

#[tokio::test]
async fn an_upscaled_export_comes_out_at_the_requested_size() {
    let source = probe_fixture().await;
    let caps = capabilities::capabilities().await.expect("capabilities");

    // Exercise whichever GPU kernel this machine actually offers, falling back
    // to the CPU one so the test is meaningful everywhere.
    let upscale = if caps.upscalers.contains(&UpscaleAlgorithm::Detail) {
        UpscaleAlgorithm::Detail
    } else {
        UpscaleAlgorithm::Lanczos
    };

    let edit = EditList::contiguous(vec![TimeRange::from_seconds(0.0, 4.0).unwrap()]).unwrap();

    let spec = ExportSpec {
        mode: ExportMode::Enhanced,
        quality: QualityTarget::Balanced,
        upscale,
        scale: ScaleTarget::Multiplier { factor: 2.0 },
        restoration: Restoration {
            denoise: RestorationLevel::Light,
            sharpen: RestorationLevel::Light,
            deband: true,
        },
        ..ExportSpec::fast()
    };

    let output = export(&source, &edit, spec, "upscaled.mp4").await;
    let probed = probe::probe(&output).await.expect("the result must probe");
    let video = probed.video.expect("the result must have video");

    assert_eq!(
        (video.width, video.height),
        (640, 360),
        "a 2x upscale of 320x180 must land on 640x360"
    );
}

#[tokio::test]
async fn an_export_can_be_cancelled_and_leaves_no_scratch_behind() {
    let source = probe_fixture().await;

    let edit = EditList::contiguous(vec![
        TimeRange::from_seconds(0.0, 10.0).unwrap(),
        TimeRange::from_seconds(20.0, 30.0).unwrap(),
    ])
    .unwrap();

    let output = workspace().join("cancelled.mp4");
    let caps = capabilities::capabilities().await.expect("capabilities");
    let plan = export_plan::plan(
        std::slice::from_ref(&source),
        &edit,
        &ExportSpec::fast(),
        caps,
        &output,
        &workspace(),
        "cancel-test",
        &[],
    )
    .expect("plan");

    let scratch = plan.temp_dir.clone().expect("a multi-piece copy needs scratch space");

    let (tx, rx) = tokio::sync::watch::channel(false);
    // Cancel almost immediately, while the first segment is still being copied.
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let _ = tx.send(true);
    });

    let result = executor::run_plan(&plan, rx, |_| {}).await;

    assert!(result.is_err(), "a cancelled export must not report success");
    assert!(
        !scratch.exists(),
        "the scratch directory must be removed even when the export unwinds early"
    );
}

#[tokio::test]
async fn cutting_on_a_cut_point_copies_without_drifting() {
    let path = fixture().await;
    let source = probe_fixture().await;

    let found = keyframes::probe(&path).await.expect("keyframes must be readable");
    assert!(
        found.positions().len() >= 2,
        "the fixture should carry several cut points, got {:?}",
        found.positions()
    );

    // Pick a real cut point in the middle of the clip and cut exactly there.
    let cut = found
        .positions()
        .iter()
        .copied()
        .find(|&k| k > 5.0 && k < FIXTURE_SECONDS - 5.0)
        .expect("a cut point away from both ends");

    let edit = EditList::contiguous(vec![TimeRange::from_seconds(0.0, cut).unwrap()]).unwrap();

    let output = export(&source, &edit, ExportSpec::fast(), "lossless-exact.mp4").await;
    let duration = duration_of(&output).await;

    // A copy that starts and ends on a cut point lands where it was asked to,
    // which is the whole promise of cutting without re-encoding.
    assert!(
        (duration - cut).abs() < 0.5,
        "cutting at a cut point ({cut}s) should produce {cut}s, got {duration}s"
    );
}

#[tokio::test]
async fn a_copy_reports_where_it_will_really_start() {
    let path = fixture().await;
    let found = keyframes::probe(&path).await.expect("keyframes");

    let first = found.positions().first().copied().expect("at least one cut point");
    assert!(first < 0.5, "a video always opens on a cut point, got {first}");

    // Between two cut points, a copy falls back to the earlier one.
    if let Some(&second) = found.positions().get(1) {
        let between = (first + second) / 2.0;
        assert_eq!(
            found.at_or_before(between),
            Some(first),
            "a cut between cut points has to resolve backwards, never forwards"
        );
    }
}

/// Two files on one timeline, which is the whole point of the media pool: the
/// result has to contain both, in order, at the right lengths.
#[tokio::test]
async fn a_timeline_drawing_on_two_files_exports_both_of_them() {
    let first = opened(&fixture().await).await;
    let second = opened(&second_fixture().await).await;

    // Four seconds of the first file's red band, then four of the second's
    // yellow one.
    let edit = EditList::new(vec![
        Clip::new(0, TimeRange::from_seconds(1.0, 5.0).unwrap(), Instant::ZERO),
        Clip::new(1, TimeRange::from_seconds(1.0, 5.0).unwrap(), Instant::new(4.0).unwrap()),
    ])
    .unwrap();

    let spec = ExportSpec {
        mode: ExportMode::Precise,
        quality: QualityTarget::Balanced,
        ..ExportSpec::fast()
    };

    let output = export_media(&[first, second], &edit, spec, "two-files.mp4").await;

    assert!((duration_of(&output).await - 8.0).abs() < 0.5, "eight seconds out of two files");
    assert_eq!(dominant(colour_at(&output, 2.0).await), "red", "the first file's band comes first");

    // Yellow is red and green together, which `dominant` calls neither. What
    // matters is that it is not the first file's red, and that it is bright.
    let (r, g, b) = colour_at(&output, 6.0).await;
    assert!(
        r > 150 && g > 150 && b < 90,
        "the second file's yellow follows it, got ({r}, {g}, {b})"
    );
}

/// A stream copy cannot join packets from two files, whatever their encodings
/// look like. The planner has to notice and re-encode rather than produce a
/// file containing only the first one.
#[tokio::test]
async fn asking_to_copy_a_two_file_timeline_re_encodes_instead() {
    let first = opened(&fixture().await).await;
    let second = opened(&second_fixture().await).await;

    let edit = EditList::new(vec![
        Clip::new(0, TimeRange::from_seconds(0.0, 4.0).unwrap(), Instant::ZERO),
        Clip::new(1, TimeRange::from_seconds(0.0, 4.0).unwrap(), Instant::new(4.0).unwrap()),
    ])
    .unwrap();

    let caps = capabilities::capabilities().await.expect("capabilities");
    let output = workspace().join("copy-refused.mp4");
    let plan = export_plan::plan(
        &[first, second],
        &edit,
        &ExportSpec::fast(),
        caps,
        &output,
        &workspace(),
        "test-copy-refused",
        &[],
    )
    .expect("the export must plan");

    assert!(
        plan.effective_mode.re_encodes(),
        "a copy was asked for and silently producing half the timeline would be worse"
    );
}

/// A still is one packet. Everything about putting it on a timeline depends on
/// that packet being looped: without it a five second title card exports as a
/// single frame, which is the shape the defect took on the timeline too — a
/// block two pixels wide because a PNG reports a fortieth of a second.
#[tokio::test]
async fn a_still_exports_for_as_long_as_its_block_asks() {
    let still = opened(&still_fixture().await).await;
    assert!(still.is_still(), "a PNG is a single frame, whatever its container reports");
    assert_eq!(still.duration.seconds(), 5.0, "and the editor gives it an editable length");

    // Six seconds, which is longer than the length it arrives with: a still has
    // no length of its own to run out of.
    let edit = EditList::new(vec![Clip::new(
        0,
        TimeRange::from_seconds(0.0, 6.0).unwrap(),
        Instant::ZERO,
    )])
    .unwrap();

    let spec = ExportSpec {
        mode: ExportMode::Precise,
        quality: QualityTarget::Balanced,
        ..ExportSpec::fast()
    };

    let output = export_media(&[still], &edit, spec, "still.mp4").await;

    let duration = duration_of(&output).await;
    assert!((duration - 6.0).abs() < 0.4, "expected a six second result, got {duration}");
    assert_eq!(dominant(colour_at(&output, 5.5).await), "green", "the picture lasts the whole way");
}

/// The mixed case is the one that actually happens: a title card in front of
/// the footage. It also proves the still is normalised onto the first medium's
/// size and rate, which is what `concat` silently corrupts without.
#[tokio::test]
async fn a_still_can_sit_on_a_timeline_beside_a_video() {
    let video = opened(&fixture().await).await;
    let still = opened(&still_fixture().await).await;

    // Three seconds of the card, then three of the video's blue band.
    let edit = EditList::new(vec![
        Clip::new(1, TimeRange::from_seconds(0.0, 3.0).unwrap(), Instant::ZERO),
        Clip::new(0, TimeRange::from_seconds(22.0, 25.0).unwrap(), Instant::new(3.0).unwrap()),
    ])
    .unwrap();

    let spec = ExportSpec {
        mode: ExportMode::Precise,
        quality: QualityTarget::Balanced,
        ..ExportSpec::fast()
    };

    let output = export_media(&[video, still], &edit, spec, "still-and-video.mp4").await;

    assert!((duration_of(&output).await - 6.0).abs() < 0.5, "six seconds out of a card and a clip");
    assert_eq!(dominant(colour_at(&output, 1.5).await), "green", "the card leads");
    assert_eq!(dominant(colour_at(&output, 4.5).await), "blue", "the footage follows it");
}

/// A stream copy cannot loop one packet into a stretch of video, so asking for
/// one has to be promoted rather than honoured — the alternative is a title
/// card that lasts a single frame in the finished file.
#[tokio::test]
async fn asking_to_copy_a_still_re_encodes_instead() {
    let still = opened(&still_fixture().await).await;

    let edit = EditList::new(vec![Clip::new(
        0,
        TimeRange::from_seconds(0.0, 4.0).unwrap(),
        Instant::ZERO,
    )])
    .unwrap();

    let caps = capabilities::capabilities().await.expect("capabilities");
    let output = workspace().join("still-copy-refused.mp4");
    let plan = export_plan::plan(
        &[still],
        &edit,
        &ExportSpec::fast(),
        caps,
        &output,
        &workspace(),
        "test-still-copy",
        &[],
    )
    .expect("the export must plan");

    assert_ne!(plan.effective_mode, ExportMode::Fast, "a still cannot be stream copied");
}

/// The promise on the box: a cut placed between two keyframes lands on the
/// frame it was placed on, and the footage between the cuts is copied rather
/// than re-encoded.
///
/// Red runs to ten seconds, so a clip of `[4.5, 10.0)` is 165 red frames; the
/// second clip starts inside the green band at 19.2 and crosses into blue at
/// 20, so it is 24 green frames and then blue. Checked frame by frame, because
/// a duration with a tolerance would not notice one frame shown twice at a seam.
#[tokio::test]
async fn a_cut_between_keyframes_lands_on_the_frame_and_copies_the_rest() {
    let path = bframes_fixture().await;
    let source = opened(&path).await;

    let edit = EditList::contiguous(vec![
        TimeRange::from_seconds(4.5, 10.0).unwrap(),
        TimeRange::from_seconds(19.2, 25.7).unwrap(),
    ])
    .unwrap();

    let (output, plan) =
        export_media_planned(std::slice::from_ref(&source), &edit, ExportSpec::fast(), "smart.mp4")
            .await;

    assert_eq!(plan.effective_mode, ExportMode::Fast);
    assert!(plan.re_encoded > 0.0, "the frames beside the cuts are re-encoded");
    assert!(
        plan.re_encoded < 8.0,
        "but most of the twelve seconds are copied, got {}",
        plan.re_encoded
    );
    assert!(
        plan.steps.iter().any(|step| step.args.iter().any(|a| a == "-frames:v")),
        "the copied stretches are bounded by packet count"
    );

    assert_eq!(frames_of(&output).await, 360, "5.5 plus 6.5 seconds at thirty frames a second");
    assert_eq!(
        band_changes(&output).await,
        vec![(0, "red"), (165, "green"), (189, "blue")],
        "the seams sit on the exact frames the cuts were placed on"
    );
    assert_eq!(decode_errors(&output), "", "every piece decodes against its neighbours");

    let duration = duration_of(&output).await;
    assert!((duration - 12.0).abs() < 0.1, "expected twelve seconds, got {duration}");
}

/// A hole no longer forces the footage through the encoder: it is drawn as a
/// piece of its own and copied packets sit on either side of it.
#[tokio::test]
async fn a_hole_between_copied_pieces_is_black_and_the_footage_is_untouched() {
    let path = bframes_fixture().await;
    let source = opened(&path).await;

    let edit = EditList::new(vec![
        Clip::new(0, TimeRange::from_seconds(0.0, 10.0).unwrap(), Instant::ZERO),
        Clip::new(0, TimeRange::from_seconds(20.0, 30.0).unwrap(), Instant::new(20.0).unwrap()),
    ])
    .unwrap();

    let (output, plan) = export_media_planned(
        std::slice::from_ref(&source),
        &edit,
        ExportSpec::fast(),
        "smart-hole.mp4",
    )
    .await;

    assert_eq!(plan.effective_mode, ExportMode::Fast, "a hole is drawn, not a reason to re-encode");
    assert!(plan.re_encoded < 4.0, "at most the frames beside the cuts, got {}", plan.re_encoded);

    assert_eq!(frames_of(&output).await, 900, "ten seconds, ten of hole, ten more");
    assert_eq!(
        band_changes(&output).await,
        vec![(0, "red"), (300, "black"), (600, "blue")],
        "the hole starts and ends on the frame"
    );
    assert!(luma_at(&output, 15.0).await < 4.0, "the hole is black, not a held frame");
    assert_eq!(decode_errors(&output), "");
}

/// Open groups of pictures, as HEVC encoders write by default: the pictures
/// that lead a keyframe are stored after it and refer to the group before it.
/// Copied naively they decode into garbage at every cut; stripped from the
/// first copied group and re-encoded before the last, the seams are clean.
#[tokio::test]
async fn an_open_gop_hevc_source_is_cut_cleanly() {
    let path = open_gop_fixture().await;
    let source = opened(&path).await;
    let index = keyframes::probe(&path).await.expect("keyframes");
    assert!(
        index.entries.iter().skip(1).any(|k| k.leading > 0),
        "the fixture must actually carry leading pictures, got {:?}",
        index.entries
    );

    // Red to four seconds, green to eight: 75 red frames, then 24 green and
    // the blue that follows at eight.
    let edit = EditList::contiguous(vec![
        TimeRange::from_seconds(0.5, 3.0).unwrap(),
        TimeRange::from_seconds(7.2, 11.9).unwrap(),
    ])
    .unwrap();

    let (output, plan) = export_media_planned(
        std::slice::from_ref(&source),
        &edit,
        ExportSpec::fast(),
        "smart-open-gop.mp4",
    )
    .await;

    assert_eq!(plan.effective_mode, ExportMode::Fast);
    assert!(
        plan.steps.iter().any(|step| step.args.iter().any(|a| a.contains("remove_types"))),
        "the leading pictures of the first copied group are stripped"
    );
    assert_eq!(frames_of(&output).await, 216, "2.5 plus 4.7 seconds");
    assert_eq!(band_changes(&output).await, vec![(0, "red"), (75, "green"), (99, "blue")]);
    assert_eq!(decode_errors(&output), "", "no picture is left without its reference");
}

/// The same open-GOP HEVC footage in a transport stream, as a broadcast or a
/// camera writes it. A transport stream gets the plain copy, which cannot strip
/// the leading pictures from only the first group of a piece, and every seam
/// came out with a second of pictures decoded without their references.
#[tokio::test]
async fn an_open_gop_hevc_transport_stream_is_never_copied_into_rubble() {
    let path = workspace().join("open-gop.ts");
    {
        let _guard = fixture_lock(&path).await;
        if !path.exists() {
            let source = open_gop_fixture().await;
            let tools = locator::tools().unwrap();
            let args: Vec<String> = [
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-y",
                "-i",
                &source.to_string_lossy(),
                "-c",
                "copy",
                "-f",
                "mpegts",
                &path.to_string_lossy(),
            ]
            .iter()
            .map(|a| a.to_string())
            .collect();
            runner::run_capturing_stdout(&tools.ffmpeg, &args).await.expect("open-GOP TS");
        }
    }
    let source = opened(&path).await;
    assert!(!source.supports_smart_cut(), "a transport stream is copied the plain way");

    let edit = EditList::contiguous(vec![
        TimeRange::from_seconds(0.5, 3.0).unwrap(),
        TimeRange::from_seconds(7.2, 11.9).unwrap(),
    ])
    .unwrap();
    let (output, plan) = export_media_planned(
        std::slice::from_ref(&source),
        &edit,
        ExportSpec::fast(),
        "open-gop-cut.ts",
    )
    .await;

    assert_eq!(plan.effective_mode, ExportMode::Precise, "no copy may start on such a keyframe");
    assert_eq!(decode_errors(&output), "", "no picture is left without its reference");
    assert_eq!(band_changes(&output).await, vec![(0, "red"), (75, "green"), (99, "blue")]);
}

/// A portrait phone clip is stored sideways with a display matrix that turns
/// it upright. The pieces cannot carry the matrix, so the finished file has to
/// have it put back, or the export comes out lying on its side.
#[tokio::test]
async fn a_rotated_source_keeps_its_rotation_through_a_copy() {
    let path = rotated_fixture().await;
    let source = opened(&path).await;
    assert_eq!(source.video.as_ref().unwrap().rotation, 90, "the fixture is rotated");

    let edit = EditList::contiguous(vec![TimeRange::from_seconds(4.5, 10.0).unwrap()]).unwrap();
    let (output, plan) = export_media_planned(
        std::slice::from_ref(&source),
        &edit,
        ExportSpec::fast(),
        "smart-rotated.mp4",
    )
    .await;

    assert!(plan.re_encoded > 0.0, "an off-keyframe cut goes through the pieces");
    let probed = probe::probe(&output).await.expect("the result must probe");
    assert_eq!(probed.video.as_ref().unwrap().rotation, 90, "the display matrix survives");
    assert_eq!(frames_of(&output).await, 165);
    assert_eq!(decode_errors(&output), "");
}

/// Cuts snapped onto keyframes copy everything, including the sound, and with
/// the packet count known the copy stops on the frame before the next keyframe
/// instead of a frame or two past it.
#[tokio::test]
async fn a_snapped_copy_shows_no_frame_twice_at_the_seam() {
    let path = bframes_fixture().await;
    let source = opened(&path).await;
    let index = keyframes::probe(&path).await.expect("keyframes");

    // Two keyframes with red on one side and green on the other.
    let before =
        index.entries.iter().rev().find(|k| k.at < 10.0 - 1.5).expect("a keyframe before ten");
    let after = index.entries.iter().find(|k| k.at >= 20.0).expect("a keyframe from twenty");

    let edit = EditList::contiguous(vec![
        TimeRange::from_seconds(0.0, before.at).unwrap(),
        TimeRange::from_seconds(after.at, 30.0).unwrap(),
    ])
    .unwrap();

    let (output, plan) = export_media_planned(
        std::slice::from_ref(&source),
        &edit,
        ExportSpec::fast(),
        "snapped.mp4",
    )
    .await;

    assert_eq!(plan.re_encoded, 0.0, "nothing to re-encode when every cut sits on a keyframe");
    assert!(plan.steps[0].args.contains(&"0:a:0?".to_string()), "the sound is copied too");

    let expected = ((before.at + (30.0 - after.at)) * 30.0).round() as u64;
    assert_eq!(frames_of(&output).await, expected);
    assert_eq!(decode_errors(&output), "");
}

/// The red, green and blue recording remuxed into FLV, the container of old
/// web video and of many stream captures.
async fn flv_fixture() -> PathBuf {
    let path = workspace().join("recording.flv");
    let _guard = fixture_lock(&path).await;
    if path.exists() {
        return path;
    }
    let source = bframes_fixture().await;
    let tools = locator::tools().expect("FFmpeg must be installed to run these tests");
    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-i",
        &source.to_string_lossy(),
        "-c",
        "copy",
        "-f",
        "flv",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    runner::run_capturing_stdout(&tools.ffmpeg, &args).await.expect("the FLV fixture");
    path
}

/// FLV asked to seek to its very start lands past its first keyframe. A copy
/// of the first five seconds came out under four, with its picture starting
/// 0.7 seconds after its sound; a block taken from the start of a file is the
/// most ordinary edit there is.
#[tokio::test]
async fn an_flv_cut_from_its_start_keeps_its_opening_pictures() {
    let path = flv_fixture().await;
    let source = opened(&path).await;
    let index = keyframes::probe(&path).await.expect("keyframes");
    // The first block of a snapped edit: from the file's first keyframe, which
    // FLV stores a little after zero, to the one after six seconds.
    let first = index.entries[0].at;
    let end = index.entries.iter().find(|k| k.at >= 5.9).expect("a keyframe at six").at;
    let edit = EditList::contiguous(vec![TimeRange::from_seconds(first, end).unwrap()]).unwrap();

    let (output, plan) = export_media_planned(
        std::slice::from_ref(&source),
        &edit,
        ExportSpec::fast(),
        "opening.flv",
    )
    .await;

    assert_eq!(plan.effective_mode, ExportMode::Fast);
    assert!(!plan.steps[0].args.contains(&"-ss".to_string()), "{:?}", plan.steps[0].args);
    let expected = ((end - first) * 30.0).round() as u64;
    assert_eq!(frames_of(&output).await, expected, "every picture up to the keyframe");
    assert_eq!(band_changes(&output).await, vec![(0, "red")]);
}

/// Twelve seconds of detailed, moving pictures whose groups start on plain
/// I-frames rather than on IDRs, with nothing to give that away.
///
/// Intra refresh is what streaming and screen-recording encoders write, and it
/// is the shape of the defect that got past every guard here: the prober flags
/// six keyframes, only the first is an IDR, and none of them is followed by a
/// picture shown earlier — so the leading-picture rule, which is what catches
/// an open group of pictures, sees nothing wrong. Only asking what kind of
/// picture it is answers this one.
///
/// The content matters as much as the encoding. A flat colour hides a picture
/// decoded against references it does not have, which is exactly how this
/// survived a suite that only ever cut colour bands.
async fn no_idr_h264_fixture() -> PathBuf {
    let path = workspace().join("no-idr-h264.mp4");
    let _guard = fixture_lock(&path).await;
    if path.exists() {
        return path;
    }

    let tools = locator::tools().expect("FFmpeg must be installed to run these tests");
    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=30:duration=12",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "20",
        "-g",
        "60",
        "-keyint_min",
        "60",
        "-sc_threshold",
        "0",
        "-bf",
        "0",
        "-x264-params",
        "intra-refresh=1",
        "-pix_fmt",
        "yuv420p",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffmpeg, &args)
        .await
        .expect("the intra-refresh fixture could not be produced");

    path
}

/// How far a frame's brightness may sit from the frame it should be, on
/// average, before the picture is called wrong.
///
/// Measured rather than guessed: across a correct copy the mean difference
/// stays at a tenth of a level, and across one whose pieces were decoded
/// without their references it sits near six. Two is clear of both.
const FRAME_DIFFERENCE: f64 = 2.0;

/// How many frames of `produced` do not look like the matching frame of
/// `expected`.
///
/// Counted per frame rather than averaged over the file, because this defect is
/// local: a handful of ruined pictures at each seam vanishes into a mean and is
/// the whole of what the viewer sees.
///
/// The two are subtracted and the difference is measured frame by frame, with
/// the numbers coming back on standard output. `psnr` would say the same thing
/// but only into a file, and a filter option is separated by a colon — which is
/// also what a Windows path has after its drive letter, so the graph reads the
/// path as `C` and writes the log nowhere.
async fn frames_unlike(produced: &Path, expected: &Path) -> usize {
    let tools = locator::tools().unwrap();
    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-i",
        &produced.to_string_lossy(),
        "-i",
        &expected.to_string_lossy(),
        "-lavfi",
        "[0:v][1:v]blend=all_mode=difference,signalstats,\
         metadata=mode=print:key=lavfi.signalstats.YAVG:file=-",
        "-f",
        "null",
        "-",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    let printed = runner::run_capturing_stdout(&tools.ffmpeg, &args)
        .await
        .expect("the two files must be comparable");

    let differences: Vec<f64> = printed
        .lines()
        .filter_map(|line| line.rsplit_once("YAVG="))
        .filter_map(|(_, value)| value.trim().parse::<f64>().ok())
        .collect();

    assert!(!differences.is_empty(), "nothing was compared");
    differences.iter().filter(|difference| **difference > FRAME_DIFFERENCE).count()
}

/// The frames of `source` between two frame numbers, written out losslessly
/// enough to compare against.
async fn frames_between(source: &Path, first: u64, last: u64, name: &str) -> PathBuf {
    let output = workspace().join(name);
    let _ = std::fs::remove_file(&output);

    let tools = locator::tools().unwrap();
    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-i",
        &source.to_string_lossy(),
        "-vf",
        &format!("select='between(n\\,{first}\\,{last})',setpts=N/FRAME_RATE/TB"),
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "10",
        "-pix_fmt",
        "yuv420p",
        "-fps_mode",
        "passthrough",
        &output.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffmpeg, &args).await.expect("the reference frames");
    output
}

/// The defect a user found: Copy produced grey frames with a band of rubble
/// across the top, several times over.
///
/// The prober flags the start of every group as a keyframe, but only an IDR
/// resets the reference lists and carries its parameter sets. A piece copied
/// from a plain I-frame is decoded against pictures that are not in the file.
/// Such a recording is re-encoded instead, and the export is right rather than
/// fast.
#[tokio::test]
async fn an_open_gop_recording_is_never_stream_copied() {
    let path = no_idr_h264_fixture().await;
    let source = opened(&path).await;

    // What the fix turns on. The fixture is written so this is false, and the
    // assertion is as much about the fixture as about the reader.
    let idr = keyframes::keyframes_are_idr(&path, "h264", source.duration.seconds())
        .await
        .expect("the sample must be readable");
    assert!(!idr, "this fixture's groups start on plain I-frames, not IDRs");

    let source = MediaSource { idr_keyframes: idr, ..source };
    assert!(!source.supports_smart_cut(), "a copy cannot begin anywhere in this file");

    // A cut between two of its keyframes, which is where a copy would have
    // started a piece on a plain I-frame.
    let edit = EditList::contiguous(vec![TimeRange::from_seconds(1.0, 6.0).unwrap()]).unwrap();
    let (output, plan) = export_media_planned(
        std::slice::from_ref(&source),
        &edit,
        ExportSpec::fast(),
        "no-idr-copy.mp4",
    )
    .await;

    assert!(plan.effective_mode.re_encodes(), "Copy has to give way rather than produce rubble");

    // Frames 30 to 179 of the source, which is what [1.0, 6.0) is at 30 a second.
    let expected = frames_between(&path, 30, 179, "no-idr-expected.mp4").await;
    assert_eq!(frames_unlike(&output, &expected).await, 0, "every frame has to survive the cut");
    assert_eq!(decode_errors(&output), "");
}

/// The other half of the same rule: an ordinary recording, whose groups do
/// start on IDRs, still gets the fast path.
#[tokio::test]
async fn an_ordinary_recording_still_copies() {
    let path = bframes_fixture().await;
    let idr = keyframes::keyframes_are_idr(&path, "h264", 30.0)
        .await
        .expect("the sample must be readable");
    assert!(idr, "x264 closes its groups by default, and every one starts on an IDR");

    let source = opened(&path).await;
    assert!(source.supports_smart_cut());

    let edit = EditList::contiguous(vec![TimeRange::from_seconds(4.5, 10.0).unwrap()]).unwrap();
    let (_, plan) = export_media_planned(
        std::slice::from_ref(&source),
        &edit,
        ExportSpec::fast(),
        "ordinary-copy.mp4",
    )
    .await;

    // Keyframes every three seconds, so [4.5, 10.0) re-encodes 4.5 to 6.0 and
    // 9.0 to 10.0 and copies the three seconds between them.
    assert!(plan.re_encoded > 0.0, "an off-keyframe cut has frames to re-encode");
    assert!(
        plan.re_encoded < edit.duration() * 0.6,
        "most of the clip has to be copied, got {} of {}",
        plan.re_encoded,
        edit.duration()
    );
}

/// The B-frame fixture moved into an MPEG transport stream whose clock starts
/// half a minute in, which is what a broadcast capture or a recorded live
/// stream looks like: the same pictures, a container the web view refuses,
/// and timestamps that do not begin at zero.
async fn transport_stream_fixture() -> PathBuf {
    let path = workspace().join("recording.ts");
    let _guard = fixture_lock(&path).await;
    if path.exists() {
        return path;
    }
    let source = bframes_fixture().await;

    let tools = locator::tools().expect("FFmpeg must be installed to run these tests");
    let args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-i",
        &source.to_string_lossy(),
        "-c",
        "copy",
        "-output_ts_offset",
        "30",
        "-f",
        "mpegts",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();

    runner::run_capturing_stdout(&tools.ffmpeg, &args)
        .await
        .expect("the transport stream fixture could not be produced");
    path
}

/// Sizes of every video packet, in file order.
async fn video_packet_sizes(path: &Path) -> Vec<u64> {
    let tools = locator::tools().unwrap();
    let args: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "packet=size",
        "-of",
        "csv=p=0",
        &path.to_string_lossy(),
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    let output = runner::run_capturing_stdout(&tools.ffprobe, &args).await.expect("packets");
    output.lines().filter_map(|line| line.trim().trim_end_matches(',').parse().ok()).collect()
}

/// Opening a long transport stream used to mean re-encoding every frame of it
/// before the editor would let go of "preparing". Its pictures are H.264 the
/// web view decodes, so the preview is now the same packets in an MP4: every
/// one of them carried across byte for byte, and the picture at a given time
/// is the one the editor expects there.
#[tokio::test]
async fn a_transport_streams_preview_is_its_own_packets_in_an_mp4() {
    let path = transport_stream_fixture().await;
    let source = opened(&path).await;
    assert!(source.container.contains("mpegts"));
    assert!(media_library::needs_proxy(&source), "the web view does not demux MPEG-TS");
    assert!(source.preview_copies_video());

    let caps = capabilities::capabilities().await.expect("capabilities");
    let preview = workspace().join("recording-preview.mp4");
    let args = transcoder::proxy_args(&source, caps, &preview, true);
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let last = executor::run_single(&args, source.duration.seconds(), rx, |_| {})
        .await
        .expect("the preview copy must succeed");
    assert!(last.out_time > 0.0);

    // Each packet is the same picture; only its framing changes, because a
    // transport stream marks where a unit starts with a start code and an MP4
    // with its length, which moves a keyframe's size by a byte. An encode
    // would change every size, and most of them by far more than that.
    let (copied, original) = (video_packet_sizes(&preview).await, video_packet_sizes(&path).await);
    assert_eq!(copied.len(), original.len(), "every packet is carried across");
    for (index, (a, b)) in copied.iter().zip(&original).enumerate() {
        assert!(a.abs_diff(*b) <= 4, "packet {index} was rewritten: {a} against {b}");
    }
    let length = duration_of(&preview).await;
    assert!((length - 30.0).abs() < 0.2, "the preview is the whole recording, got {length}");
    for (at, colour) in [(5.0, "red"), (15.0, "green"), (25.0, "blue")] {
        assert_eq!(dominant(colour_at(&preview, at).await), colour, "at {at}s");
    }
}

/// The cut points of that recording are measured from its start, as every
/// other position in the editor is, rather than on the half-minute-late clock
/// the container carries. They have to agree with the same pictures in an MP4.
#[tokio::test]
async fn a_transport_streams_cut_points_are_measured_from_its_start() {
    let in_mp4 = keyframes::probe(&bframes_fixture().await).await.expect("keyframes");
    let in_ts = keyframes::probe(&transport_stream_fixture().await).await.expect("keyframes");

    let (a, b) = (in_mp4.positions(), in_ts.positions());
    assert_eq!(a.len(), b.len(), "{a:?} against {b:?}");
    for (x, y) in a.iter().zip(&b) {
        assert!((x - y).abs() < 0.05, "{a:?} against {b:?}");
    }
    assert!(b[0] < 0.05, "the first picture is at the start, not at {}", b[0]);
}
