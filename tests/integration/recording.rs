//! Screen recordings. Their files are checked with ffprobe and ffmpeg, which are not part
//! of the library, and their pictures through the sample frames.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use gnome_desktop_mcp::capture::record::{RecordOptions, StopReason};
use gnome_desktop_mcp::input::Button;

use crate::support::{
    Fixture, GREEN, RED, decode, is_roughly, open, open_pair, options, shot_colour,
};

fn record_to(path: &Path) -> RecordOptions {
    RecordOptions {
        path: Some(path.to_owned()),
        ..Default::default()
    }
}

/// Length of the video in seconds, as ffprobe reads it from the file.
fn probe_duration(path: &Path) -> f64 {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .expect("ffprobe is installed");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("no duration in {out:?}"))
}

/// Number of video frames ffprobe finds by reading the whole file.
fn probe_frames(path: &Path) -> u64 {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=nb_read_frames",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .expect("ffprobe is installed");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("no frame count in {out:?}"))
}

/// Decodes the whole file; any complaint of the decoder fails.
fn assert_decodable(path: &Path) {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg is installed");
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn assert_close(actual: f64, expected: f64, tolerance: f64, what: &str) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "{what}: {actual} is not {expected} +- {tolerance}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ten_seconds_of_a_still_screen_are_ten_seconds_long_and_decode() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("still.webm");

    let started = desktop.record_start(record_to(&path)).await.unwrap();
    assert_eq!(started.path, path);
    assert_eq!(started.monitor, 0);
    tokio::time::sleep(Duration::from_secs(10)).await;
    let recording = desktop.record_stop(&started.id, 6).await.unwrap();

    assert_eq!(recording.path, path);
    assert_eq!(recording.reason, StopReason::Requested);
    assert_close(
        recording.duration.as_secs_f64(),
        10.0,
        0.2,
        "reported duration",
    );
    assert_close(probe_duration(&path), 10.0, 0.2, "ffprobe duration");
    assert_decodable(&path);
    let in_file = probe_frames(&path);
    assert_close(in_file as f64, 300.0, 9.0, "frames in the file");
    assert_eq!(recording.frames, in_file);

    assert_eq!(recording.samples.len(), 6);
    assert!(recording.samples[0].time < Duration::from_millis(100));
    assert!(recording.samples.windows(2).all(|w| w[0].time < w[1].time));
    let last = recording.samples[5].time.as_secs_f64();
    assert_close(last, 10.0, 0.2, "time of the last sample");
    let indicator = fixture.rect("indicator");
    for sample in &recording.samples {
        let image = decode(&sample.png);
        assert_eq!(image.dimensions(), (1280, 800));
        assert!(is_roughly(&image, (0, 0), 1.0, indicator, RED));
    }

    // The recording is finished: its id is gone.
    let again = desktop.record_stop(&started.id, 0).await.unwrap_err();
    assert_eq!(again.code(), "unknown_recording");
    desktop.close().await.assert_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_contains_the_change_a_click_makes_and_screenshots_keep_working() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("click.webm");
    let indicator = fixture.rect("indicator");
    let (x, y) = fixture.center("button");

    let started = desktop.record_start(record_to(&path)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    desktop
        .input()
        .click(x, y, Button::Left, 1, &[])
        .await
        .unwrap();
    // Screenshots are served from the other session while the encoder runs.
    let shot = desktop.screenshot(Default::default()).await.unwrap();
    assert_eq!(shot_colour(&shot, indicator), Some(GREEN));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let recording = desktop.record_stop(&started.id, 6).await.unwrap();

    assert_close(recording.duration.as_secs_f64(), 2.3, 0.6, "duration");
    let looks_like = |i: usize, colour| {
        is_roughly(
            &decode(&recording.samples[i].png),
            (0, 0),
            1.0,
            indicator,
            colour,
        )
    };
    assert!(looks_like(0, RED), "the first frame is before the click");
    assert!(looks_like(5, GREEN), "the last frame is after the click");
    assert_decodable(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sample_count_and_the_files_are_checked() {
    let desktop = open(options()).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a/b/one.webm");

    let started = desktop.record_start(record_to(&path)).await.unwrap();
    // A second recording of the same monitor, and one over an existing file.
    let e = desktop
        .record_start(record_to(&dir.path().join("two.webm")))
        .await
        .unwrap_err();
    assert_eq!(e.code(), "recording_active");
    assert!(!dir.path().join("two.webm").exists(), "nothing was left");
    let e = desktop.record_stop(&started.id, 13).await.unwrap_err();
    assert_eq!(e.code(), "invalid_argument");
    let e = desktop.record_stop("nope", 0).await.unwrap_err();
    assert_eq!(e.code(), "unknown_recording");
    for bad in [
        RecordOptions {
            fps: 0,
            ..Default::default()
        },
        RecordOptions {
            monitor: Some(3),
            ..Default::default()
        },
    ] {
        assert_eq!(
            desktop.record_start(bad).await.unwrap_err().code(),
            "invalid_argument"
        );
    }

    tokio::time::sleep(Duration::from_millis(500)).await;
    let none = desktop.record_stop(&started.id, 0).await.unwrap();
    assert!(none.samples.is_empty());
    assert_decodable(&path);

    // The file exists now and is not overwritten, also not by a recording that fails to start.
    let before = std::fs::read(&path).unwrap();
    let e = desktop.record_start(record_to(&path)).await.unwrap_err();
    assert_eq!(e.code(), "file_exists");
    assert_eq!(std::fs::read(&path).unwrap(), before);

    // Twelve is allowed, and a new recording of the monitor is possible again.
    let second = desktop
        .record_start(record_to(&dir.path().join("two.webm")))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let many = desktop.record_stop(&second.id, 12).await.unwrap();
    assert_eq!(many.samples.len(), 12);
    desktop.close().await.assert_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_stops_by_itself_after_its_maximum_duration() {
    let desktop = open(options()).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("short.webm");

    let started = desktop
        .record_start(RecordOptions {
            max_duration: Duration::from_secs(2),
            ..record_to(&path)
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(3500)).await;
    // It has stopped already, so this only collects the result.
    let recording = desktop.record_stop(&started.id, 2).await.unwrap();

    assert_eq!(recording.reason, StopReason::MaxDuration);
    assert_close(recording.duration.as_secs_f64(), 2.0, 0.2, "duration");
    assert_close(probe_duration(&path), 2.0, 0.2, "ffprobe duration");
    assert_eq!(recording.samples.len(), 2);
    assert_decodable(&path);

    // The monitor is free again.
    let next = desktop
        .record_start(record_to(&dir.path().join("next.webm")))
        .await
        .unwrap();
    desktop.record_stop(&next.id, 0).await.unwrap();
    desktop.close().await.assert_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_is_finished_when_the_desktop_closes() {
    let desktop = open(options()).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("closed.webm");

    desktop.record_start(record_to(&path)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let footprint = desktop.close().await;

    footprint.assert_clean();
    assert_close(probe_duration(&path), 1.5, 0.4, "duration");
    assert_decodable(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_is_finished_when_the_shell_dies() {
    let desktop = open(options()).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("died.webm");
    let started = desktop.record_start(record_to(&path)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let pid = rustix::process::Pid::from_raw(desktop.shell_pid().unwrap() as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
    desktop.wait_closed().await;

    let recording = desktop.record_stop(&started.id, 3).await.unwrap();
    assert_eq!(recording.reason, StopReason::DesktopClosed);
    assert_close(recording.duration.as_secs_f64(), 1.5, 0.6, "duration");
    assert_eq!(recording.samples.len(), 3);
    assert_close(
        probe_duration(&path),
        recording.duration.as_secs_f64(),
        0.05,
        "file",
    );
    assert_decodable(&path);
    desktop.close().await.assert_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_desktops_record_at_the_same_time() {
    let (first, second) = open_pair(options()).await;
    let dir = tempfile::tempdir().unwrap();
    let paths = [dir.path().join("a.webm"), dir.path().join("b.webm")];

    let a = first.record_start(record_to(&paths[0])).await.unwrap();
    let a_started = Instant::now();
    let b = second.record_start(record_to(&paths[1])).await.unwrap();
    let b_started = Instant::now();
    assert_ne!(a.id, b.id);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let stopping = Instant::now();
    let (a, b) = tokio::join!(first.record_stop(&a.id, 1), second.record_stop(&b.id, 1));

    // The second one started later, so it is shorter.
    for (recording, path, started) in [
        (a.unwrap(), &paths[0], a_started),
        (b.unwrap(), &paths[1], b_started),
    ] {
        let expected = stopping.duration_since(started).as_secs_f64();
        assert_close(recording.duration.as_secs_f64(), expected, 0.2, "duration");
        assert_close(probe_duration(path), expected, 0.2, "ffprobe duration");
        assert_decodable(path);
    }
    first.close().await.assert_clean();
    second.close().await.assert_clean();
}

/// A caller that gives up while a recording starts must not leave a recording nobody knows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_was_given_up_leaves_no_recording_and_no_file() {
    let desktop = open(options()).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abandoned.webm");

    // Polled once, so the start is under way, then dropped.
    let start = desktop.record_start(record_to(&path));
    assert!(futures_util::FutureExt::now_or_never(start).is_none());

    // The start holds the recordings back until it is through, so this sees its outcome.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(next) = desktop
            .record_start(record_to(&dir.path().join("next.webm")))
            .await
        {
            desktop.record_stop(&next.id, 0).await.unwrap();
            break;
        }
        assert!(Instant::now() < deadline, "the monitor stays taken");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!path.exists());
    assert!(desktop.recordings().await.is_empty());
}
