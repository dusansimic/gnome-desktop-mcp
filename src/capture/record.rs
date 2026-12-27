//! Screen recording to WebM.
//!
//! A recording has a screen cast session of its own, not the one linked to the remote
//! desktop session that screenshots read. A slow encoder can then hold back its own frames
//! at most, never the screenshots. The cost is a second PipeWire stream per recorded monitor.
//!
//! Mutter sends frames only when the screen changes. `keepalive-time` makes the source
//! repeat the last frame, so a still screen still has a timeline of the true length and
//! `videorate` has frames to turn into a steady frame rate.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{Stream, StreamExt};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use tokio::sync::{Notify, oneshot, watch};
use tokio_util::sync::CancellationToken;
use zbus::Connection;

use super::Capture;
use super::screenshot::{MAX_SIDE, encode_png, fit};
use super::stream::rgb_image;
use crate::desktop::random_token;
use crate::error::{Error, Result, within};
use crate::mutter::{CastSession, Monitor};

pub const DEFAULT_FPS: u32 = 30;
pub const MAX_FPS: u32 = 60;
pub const DEFAULT_MAX_DURATION: Duration = Duration::from_secs(10 * 60);
pub const DEFAULT_SAMPLES: usize = 6;
pub const MAX_SAMPLES: usize = 12;
/// The default of the encoder, 256 kbit/s, smears a full desktop for seconds after every
/// key frame. A still screen stays far below the target anyway.
const BITRATE: u32 = 4_000_000;
/// Keeps text readable in the first frame, which is the hardest one.
const MAX_QUANTIZER: u32 = 30;
/// How many recordings that ended by themselves are kept for `record_stop`. When more end,
/// the record of the oldest is forgotten; its file stays where it is.
pub const MAX_ENDED_KEPT: usize = 16;
/// How long ending the file may take once the end of the stream was sent.
const EOS_TIMEOUT: Duration = Duration::from_secs(10);
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// After the source failed, how long to wait for the news that the desktop is gone.
const CLOSE_GRACE: Duration = Duration::from_millis(500);
const DECODE_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordOptions {
    /// Index into the monitors of the desktop; default is the primary one.
    pub monitor: Option<usize>,
    /// Where to write the file. It must not exist. Default: a new file in
    /// `~/Videos/gnome-desktop-mcp/`, the Videos directory of the user running this
    /// process (not of the desktop's private home).
    pub path: Option<PathBuf>,
    pub fps: u32,
    /// The recording ends by itself after this long.
    pub max_duration: Duration,
}

impl Default for RecordOptions {
    fn default() -> Self {
        Self {
            monitor: None,
            path: None,
            fps: DEFAULT_FPS,
            max_duration: DEFAULT_MAX_DURATION,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingStarted {
    pub id: String,
    pub path: PathBuf,
    pub monitor: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Requested,
    /// The time limit passed.
    MaxDuration,
    /// The desktop was closed or its Shell died; the file was finished first.
    DesktopClosed,
    /// Something went wrong. The file holds what was recorded until then, if it is
    /// readable at all.
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct Recording {
    pub id: String,
    pub path: PathBuf,
    /// Length of the video, read from the finished file.
    pub duration: Duration,
    /// Frames in the file.
    pub frames: u64,
    pub reason: StopReason,
    pub samples: Vec<Sample>,
}

/// A frame decoded from the finished file.
#[derive(Debug, Clone)]
pub struct Sample {
    /// Where in the video the frame is.
    pub time: Duration,
    pub png: Vec<u8>,
}

/// What a recording task leaves behind when it is done.
#[derive(Debug, Clone)]
struct Finished {
    path: PathBuf,
    duration: Duration,
    frames: u64,
    fps: u32,
    reason: StopReason,
    ended: Instant,
}

struct Entry {
    monitor: usize,
    path: PathBuf,
    started: Instant,
    stop: Arc<Notify>,
    done: watch::Receiver<Option<Finished>>,
}

impl Entry {
    fn is_running(&self) -> bool {
        self.done.borrow().is_none()
    }
}

/// A recording that `record_stop` has not collected yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingInfo {
    pub id: String,
    pub monitor: usize,
    pub path: PathBuf,
    pub state: RecordingState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordingState {
    Running,
    /// The file is finished. A recording that ended by itself stays here until collected.
    Ended {
        reason: StopReason,
        duration: Duration,
        frames: u64,
    },
}

type Entries = Arc<tokio::sync::Mutex<HashMap<String, Entry>>>;

pub(crate) struct Recorder {
    conn: Connection,
    monitors: Vec<Monitor>,
    closed: watch::Receiver<bool>,
    layout: watch::Receiver<Option<String>>,
    /// Held while a recording starts, so two starts cannot both take the same monitor.
    entries: Entries,
}

/// The pieces of a running recording that its task owns.
struct Running {
    path: PathBuf,
    fps: u32,
    pipeline: gst::Pipeline,
    rate: gst::Element,
    messages: Messages,
    cast: CastSession,
}

impl Recorder {
    pub(crate) fn new(
        conn: Connection,
        monitors: Vec<Monitor>,
        closed: watch::Receiver<bool>,
        layout: watch::Receiver<Option<String>>,
    ) -> Self {
        Self {
            conn,
            monitors,
            closed,
            layout,
            entries: Arc::default(),
        }
    }

    async fn start(&self, options: RecordOptions) -> Result<RecordingStarted> {
        validate(&options)?;
        if *self.closed.borrow() {
            return Err(Error::DesktopClosed);
        }
        if let Some(reason) = self.layout.borrow().clone() {
            return Err(Error::MonitorsChanged(reason));
        }
        let monitor = match options.monitor {
            Some(i) if i < self.monitors.len() => i,
            Some(i) => {
                return Err(Error::InvalidArgument(format!(
                    "monitor {i} does not exist; the desktop has {}",
                    self.monitors.len()
                )));
            }
            None => self.monitors.iter().position(|m| m.primary).unwrap_or(0),
        };

        let mut entries = self.entries.lock().await;
        if entries
            .values()
            .any(|e| e.monitor == monitor && e.is_running())
        {
            return Err(Error::RecordingActive(monitor));
        }
        super::init()?;
        let id = random_token()?;
        let path = reserve_file(options.path.as_deref(), &id)?;
        let running = match self
            .launch(&self.monitors[monitor].connector, &path, options.fps)
            .await
        {
            Ok(running) => running,
            Err(e) => {
                let _ = fs::remove_file(&path);
                return Err(e);
            }
        };

        let stop = Arc::new(Notify::new());
        let (done_tx, done) = watch::channel(None);
        tokio::spawn(record(
            running,
            options.max_duration,
            stop.clone(),
            self.closed.clone(),
            done_tx,
            self.entries.clone(),
        ));
        entries.insert(
            id.clone(),
            Entry {
                monitor,
                path: path.clone(),
                started: Instant::now(),
                stop,
                done,
            },
        );
        Ok(RecordingStarted { id, path, monitor })
    }

    /// Starts the cast and the pipeline and waits until the first frame is being encoded,
    /// so the video starts when this returns.
    async fn launch(&self, connector: &str, path: &Path, fps: u32) -> Result<Running> {
        let cast = CastSession::start(&self.conn, connector).await?;
        let built = build_pipeline(cast.node_id, path, fps);
        let (pipeline, rate, mut first, mut messages) = match built {
            Ok(parts) => parts,
            Err(e) => {
                cast.stop().await;
                return Err(e);
            }
        };
        let started = within("the first frame of the recording", START_TIMEOUT, async {
            tokio::select! {
                _ = &mut first => Ok(()),
                failure = next_end(&mut messages) => Err(Error::Capture(match failure {
                    Some(Ended::Error(reason)) => reason,
                    _ => "the stream ended".to_owned(),
                })),
            }
        })
        .await;
        match started {
            Ok(()) => Ok(Running {
                path: path.to_owned(),
                fps,
                pipeline,
                rate,
                messages,
                cast,
            }),
            Err(e) => {
                stop_pipeline(pipeline).await;
                cast.stop().await;
                Err(e)
            }
        }
    }

    /// Ends the recording, if it is still running, and takes its result.
    async fn stop(&self, id: &str, samples: usize) -> Result<Recording> {
        if samples > MAX_SAMPLES {
            return Err(Error::InvalidArgument(format!(
                "at most {MAX_SAMPLES} sample frames can be returned"
            )));
        }
        let finished = self.finish(id).await?;
        let reason = finished.reason.clone();
        let decoded = {
            let finished = finished.clone();
            tokio::task::spawn_blocking(move || {
                let times = sample_times(finished.duration, frame_period(finished.fps), samples);
                decode_samples(&finished.path, &times)
            })
            .await
            .map_err(|e| Error::Capture(format!("the decoder stopped: {e}")))?
        };
        let samples = match decoded {
            Ok(samples) => samples,
            // A failed recording may not be readable; its own failure is the news.
            Err(_) if matches!(reason, StopReason::Failed(_)) => Vec::new(),
            Err(e) => return Err(e),
        };
        // Only now: a caller that gave up during the decoding can still collect it.
        self.entries.lock().await.remove(id);
        Ok(Recording {
            id: id.to_owned(),
            path: finished.path,
            duration: finished.duration,
            frames: finished.frames,
            reason,
            samples,
        })
    }

    /// Ends a recording that nobody will ask for and removes its file.
    async fn discard(&self, started: &RecordingStarted) {
        let _ = self.finish(&started.id).await;
        self.entries.lock().await.remove(&started.id);
        let _ = fs::remove_file(&started.path);
    }

    /// Asks the recording to end and waits until its file is complete.
    async fn finish(&self, id: &str) -> Result<Finished> {
        let (stop, mut done) = {
            let entries = self.entries.lock().await;
            let entry = entries
                .get(id)
                .ok_or_else(|| Error::UnknownRecording(id.to_owned()))?;
            (entry.stop.clone(), entry.done.clone())
        };
        stop.notify_one();
        within(
            "the end of the recording",
            EOS_TIMEOUT + START_TIMEOUT,
            async {
                let finished = done
                    .wait_for(Option::is_some)
                    .await
                    .map_err(|_| Error::Capture("the recording stopped unexpectedly".into()))?;
                Ok::<_, Error>(finished.clone().expect("waited for a value"))
            },
        )
        .await
    }

    /// Ends every recording that is still running, and lists all that were not collected.
    pub(crate) async fn finish_all(&self) -> Vec<RecordingInfo> {
        let ids: Vec<String> = self.entries.lock().await.keys().cloned().collect();
        for id in ids {
            let _ = self.finish(&id).await;
        }
        self.list().await
    }

    /// The recordings that are running or ended and not collected, oldest first.
    pub(crate) async fn list(&self) -> Vec<RecordingInfo> {
        let entries = self.entries.lock().await;
        let mut found: Vec<_> = entries
            .iter()
            .map(|(id, e)| {
                let state = match &*e.done.borrow() {
                    None => RecordingState::Running,
                    Some(f) => RecordingState::Ended {
                        reason: f.reason.clone(),
                        duration: f.duration,
                        frames: f.frames,
                    },
                };
                (
                    e.started,
                    RecordingInfo {
                        id: id.clone(),
                        monitor: e.monitor,
                        path: e.path.clone(),
                        state,
                    },
                )
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));
        found.into_iter().map(|(_, info)| info).collect()
    }
}

/// Which ended recordings to forget so that at most `keep` remain: the ones that ended
/// first. `ended` is the id and end time of each.
fn oldest_ended(ended: &[(String, Instant)], keep: usize) -> Vec<String> {
    let mut sorted: Vec<_> = ended.iter().collect();
    sorted.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    let surplus = sorted.len().saturating_sub(keep);
    sorted[..surplus].iter().map(|(id, _)| id.clone()).collect()
}

/// Forgets the records of the oldest ended recordings beyond [`MAX_ENDED_KEPT`]. Never
/// touches a file.
fn prune(entries: &mut HashMap<String, Entry>) {
    let ended: Vec<_> = entries
        .iter()
        .filter_map(|(id, e)| Some((id.clone(), e.done.borrow().as_ref()?.ended)))
        .collect();
    for id in oldest_ended(&ended, MAX_ENDED_KEPT) {
        entries.remove(&id);
    }
}

impl Capture {
    /// Starts recording a monitor. Returns once the first frame is being encoded.
    ///
    /// Runs in a task of its own, because a start that stops halfway would leave a cast and
    /// an empty file behind. If the caller is gone by the end, the recording is discarded.
    pub async fn record_start(&self, options: RecordOptions) -> Result<RecordingStarted> {
        let recorder = self.recorder.clone();
        let abandoned = CancellationToken::new();
        let _guard = abandoned.clone().drop_guard();
        let task = tokio::spawn(async move {
            let started = recorder.start(options).await?;
            if abandoned.is_cancelled() {
                recorder.discard(&started).await;
                return Err(Error::Cancelled);
            }
            Ok(started)
        });
        task.await
            .map_err(|e| Error::Capture(format!("the recording could not start: {e}")))?
    }

    /// The recordings that are running, or ended and not collected with
    /// [`Capture::record_stop`] yet.
    pub async fn recordings(&self) -> Vec<RecordingInfo> {
        self.recorder.list().await
    }

    /// Ends a recording and returns the file with `samples` frames from it (at most 12).
    /// Works also for a recording that has already ended by itself, as long as it is among
    /// the newest [`MAX_ENDED_KEPT`] of those.
    pub async fn record_stop(&self, id: &str, samples: usize) -> Result<Recording> {
        self.recorder.stop(id, samples).await
    }
}

fn validate(options: &RecordOptions) -> Result<()> {
    if !(1..=MAX_FPS).contains(&options.fps) {
        return Err(Error::InvalidArgument(format!(
            "fps must be between 1 and {MAX_FPS}"
        )));
    }
    if options.max_duration.is_zero() {
        return Err(Error::InvalidArgument(
            "max_duration must be longer than zero".into(),
        ));
    }
    Ok(())
}

fn frame_period(fps: u32) -> Duration {
    Duration::from_secs(1) / fps
}

fn pipeline_description(node_id: u32, fps: u32) -> String {
    let keepalive_ms = (1000 / fps).max(1);
    format!(
        "pipewiresrc path={node_id} do-timestamp=true keepalive-time={keepalive_ms} ! \
         videorate name=rate skip-to-first=true ! video/x-raw,framerate={fps}/1 ! \
         videoconvert ! queue ! vp8enc deadline=1 cpu-used=8 threads=2 \
         target-bitrate={BITRATE} max-quantizer={MAX_QUANTIZER} static-threshold=100 ! webmmux ! \
         filesink name=out"
    )
}

/// The end and the errors of a pipeline.
type Messages = Pin<Box<dyn Stream<Item = gst::Message> + Send>>;

type Built = (gst::Pipeline, gst::Element, oneshot::Receiver<()>, Messages);

fn build_pipeline(node_id: u32, path: &Path, fps: u32) -> Result<Built> {
    let failed = |what: &str, e: &dyn std::fmt::Display| {
        Error::Capture(format!("cannot {what} the recording pipeline: {e}"))
    };
    let pipeline = gst::parse::launch(&pipeline_description(node_id, fps))
        .map_err(|e| failed("build", &e))?
        .downcast::<gst::Pipeline>()
        .expect("a pipeline description gives a pipeline");
    pipeline
        .by_name("out")
        .expect("the description has a filesink")
        .set_property("location", path.to_string_lossy().as_ref());
    let rate = pipeline
        .by_name("rate")
        .expect("the description has a videorate");

    // The first frame that leaves videorate is the start of the video.
    let (first_tx, first_rx) = oneshot::channel();
    let first_tx = Mutex::new(Some(first_tx));
    rate.static_pad("src")
        .expect("videorate has a src pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            if let Some(tx) = first_tx.lock().expect("probe lock").take() {
                let _ = tx.send(());
            }
            gst::PadProbeReturn::Remove
        });

    let messages: Messages = Box::pin(
        pipeline
            .bus()
            .expect("a pipeline has a bus")
            .stream_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]),
    );
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| failed("start", &e))?;
    Ok((pipeline, rate, first_rx, messages))
}

async fn stop_pipeline(pipeline: gst::Pipeline) {
    // Stopping a pipeline waits for its threads.
    let _ = tokio::task::spawn_blocking(move || pipeline.set_state(gst::State::Null)).await;
}

/// How a pipeline ended without being asked to.
enum Ended {
    Eos,
    Error(String),
}

async fn next_end(messages: &mut Messages) -> Option<Ended> {
    let message = messages.next().await?;
    Some(match message.view() {
        gst::MessageView::Error(e) => Ended::Error(match e.debug() {
            Some(debug) => format!("{} ({debug})", e.error()),
            None => e.error().to_string(),
        }),
        _ => Ended::Eos,
    })
}

async fn desktop_closed(mut closed: watch::Receiver<bool>) {
    let _ = closed.wait_for(|c| *c).await;
}

/// Owns a recording from its first frame to its finished file.
async fn record(
    mut run: Running,
    max_duration: Duration,
    stop: Arc<Notify>,
    closed: watch::Receiver<bool>,
    done: watch::Sender<Option<Finished>>,
    entries: Entries,
) {
    let mut eos_seen = false;
    // Biased: a desktop that is gone is the news, even if a stop was asked for as well.
    let mut reason = tokio::select! {
        biased;
        _ = desktop_closed(closed.clone()) => StopReason::DesktopClosed,
        _ = stop.notified() => StopReason::Requested,
        _ = tokio::time::sleep(max_duration) => StopReason::MaxDuration,
        ended = next_end(&mut run.messages) => {
            // A source that vanishes with its Shell fails like any other; tell them apart
            // by whether the desktop reports its end too.
            let gone = tokio::time::timeout(CLOSE_GRACE, desktop_closed(closed.clone())).await.is_ok();
            match ended {
                _ if gone => StopReason::DesktopClosed,
                Some(Ended::Error(reason)) => StopReason::Failed(reason),
                Some(Ended::Eos) | None => {
                    eos_seen = true;
                    StopReason::Failed("the stream ended".to_owned())
                }
            }
        }
    };

    if let Err(problem) = end_file(&mut run, eos_seen).await {
        reason = StopReason::Failed(problem);
    }
    let frames = run.rate.property::<u64>("out");
    stop_pipeline(run.pipeline.clone()).await;
    run.cast.stop().await;
    let path = run.path.clone();
    let duration = tokio::task::spawn_blocking(move || file_duration(&path))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let _ = done.send(Some(Finished {
        path: run.path,
        duration,
        frames,
        fps: run.fps,
        reason,
        ended: Instant::now(),
    }));
    // This one may have pushed the oldest ended recording over the limit.
    let mut guard = entries.lock().await;
    prune(&mut guard);
}

/// Sends the end of the stream through the pipeline and waits until the muxer has written
/// the end of the file. Without it the file has no duration and cannot be seeked.
async fn end_file(run: &mut Running, eos_seen: bool) -> std::result::Result<(), String> {
    if eos_seen {
        return Ok(());
    }
    // Into videorate, not into the source: a source that is gone cannot pass it on.
    let rate = run.rate.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(pad) = rate.static_pad("sink") {
            pad.send_event(gst::event::Eos::new());
        }
    })
    .await;
    let mut last_error = None;
    let waited = tokio::time::timeout(EOS_TIMEOUT, async {
        // Later errors of a source that is gone are expected; only the end counts.
        while let Some(ended) = next_end(&mut run.messages).await {
            match ended {
                Ended::Eos => return true,
                Ended::Error(reason) => last_error = Some(reason),
            }
        }
        false
    })
    .await;
    match waited {
        Ok(true) => Ok(()),
        _ => Err(match last_error {
            Some(reason) => format!("the file could not be finished: {reason}"),
            None => "the file could not be finished: no end of stream in time".to_owned(),
        }),
    }
}

/// Reads a finished file back: its duration and frames at given times.
struct Decoder {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
}

impl Decoder {
    fn open(path: &Path) -> Result<Self> {
        super::init()?;
        let pipeline = gst::parse::launch(
            "filesrc name=src ! matroskademux ! vp8dec ! videoconvert ! \
             video/x-raw,format=RGB ! appsink name=sink sync=false",
        )
        .map_err(|e| Error::Capture(format!("cannot build the decoder: {e}")))?
        .downcast::<gst::Pipeline>()
        .expect("a pipeline description gives a pipeline");
        pipeline
            .by_name("src")
            .expect("the description has a filesrc")
            .set_property("location", path.to_string_lossy().as_ref());
        let sink = pipeline
            .by_name("sink")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .expect("the description has an appsink");
        // Dropped from here on, so an error below also stops the pipeline.
        let decoder = Self { pipeline, sink };
        decoder
            .pipeline
            .set_state(gst::State::Paused)
            .map_err(|e| Error::Capture(format!("cannot read {}: {e}", path.display())))?;
        let (result, ..) = decoder.pipeline.state(DECODE_TIMEOUT);
        result.map_err(|e| Error::Capture(format!("cannot read {}: {e}", path.display())))?;
        Ok(decoder)
    }

    fn duration(&self) -> Option<Duration> {
        let d = self.pipeline.query_duration::<gst::ClockTime>()?;
        Some(Duration::from_nanos(d.nseconds()))
    }

    /// The frame shown at `time`, and its own timestamp.
    fn frame_at(&self, time: Duration) -> Result<(Duration, gst::Sample)> {
        let failed = |e: &dyn std::fmt::Display| {
            Error::Capture(format!("cannot read the frame at {time:?}: {e}"))
        };
        let to = gst::ClockTime::from_nseconds(time.as_nanos() as u64);
        self.pipeline
            .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, to)
            .map_err(|e| failed(&e))?;
        let (result, ..) = self.pipeline.state(DECODE_TIMEOUT);
        result.map_err(|e| failed(&e))?;
        let sample = self
            .sink
            .try_pull_preroll(DECODE_TIMEOUT)
            .ok_or_else(|| failed(&"no frame"))?;
        let at = sample
            .buffer()
            .and_then(|b| b.pts())
            .map_or(time, |t| Duration::from_nanos(t.nseconds()));
        Ok((at, sample))
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn file_duration(path: &Path) -> Result<Duration> {
    Decoder::open(path)?
        .duration()
        .ok_or_else(|| Error::Capture(format!("{} has no duration", path.display())))
}

fn decode_samples(path: &Path, times: &[Duration]) -> Result<Vec<Sample>> {
    if times.is_empty() {
        return Ok(Vec::new());
    }
    let decoder = Decoder::open(path)?;
    times
        .iter()
        .map(|&time| {
            let (time, sample) = decoder.frame_at(time)?;
            let image = rgb_image(&sample, None)?;
            let size = fit(image.dimensions(), Some(MAX_SIDE));
            Ok(Sample {
                time,
                png: encode_png(image, size)?,
            })
        })
        .collect()
}

/// `count` times spread evenly over the video: the first frame, the last one, and the
/// rest between them. One sample is taken from the middle.
fn sample_times(duration: Duration, frame: Duration, count: usize) -> Vec<Duration> {
    let last = duration.saturating_sub(frame);
    match count {
        0 => Vec::new(),
        1 => vec![duration / 2],
        n => (0..n)
            .map(|i| last.mul_f64(i as f64 / (n - 1) as f64))
            .collect(),
    }
}

/// Creates the file, so that an existing one is never overwritten and a bad path fails
/// before anything is started. Missing directories are created private.
fn reserve_file(path: Option<&Path>, id: &str) -> Result<PathBuf> {
    let path = match path {
        Some(path) => std::path::absolute(path)?,
        None => default_path(&default_dir()?, SystemTime::now(), id),
    };
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(_) => Ok(path),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(Error::FileExists(path)),
        Err(e) => Err(e.into()),
    }
}

/// `<Videos>/gnome-desktop-mcp`, for the user who runs this process.
pub(crate) fn default_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| Error::InvalidArgument("HOME is not set; give a path".into()))?;
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let user_dirs = fs::read_to_string(config.join("user-dirs.dirs")).ok();
    Ok(videos_dir(&home, user_dirs.as_deref()).join("gnome-desktop-mcp"))
}

/// The Videos directory from the text of `user-dirs.dirs`, or `~/Videos`.
fn videos_dir(home: &Path, user_dirs: Option<&str>) -> PathBuf {
    user_dirs
        .into_iter()
        .flat_map(str::lines)
        .filter_map(|line| line.trim().strip_prefix("XDG_VIDEOS_DIR="))
        .find_map(|value| {
            let value = value.trim().trim_matches('"');
            let dir = match value.strip_prefix("$HOME") {
                Some(rest) => PathBuf::from(format!("{}{rest}", home.display())),
                None => PathBuf::from(value),
            };
            // The spec disables a directory by pointing it at home.
            (dir.is_absolute() && dir != home).then_some(dir)
        })
        .unwrap_or_else(|| home.join("Videos"))
}

fn default_path(dir: &Path, now: SystemTime, id: &str) -> PathBuf {
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    dir.join(format!("{}-{id}.webm", utc_timestamp(secs)))
}

/// Year, month, day, hour, minute and second in UTC.
fn civil(unix_secs: u64) -> (i64, i64, i64, u64, u64, u64) {
    let days = (unix_secs / 86_400) as i64;
    let rest = unix_secs % 86_400;
    // Days since 1970-01-01 to a calendar date (Howard Hinnant's civil_from_days).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day, rest / 3600, rest % 3600 / 60, rest % 60)
}

/// `YYYYMMDD-HHMMSS` in UTC.
pub(crate) fn utc_timestamp(unix_secs: u64) -> String {
    let (year, month, day, h, m, s) = civil(unix_secs);
    format!("{year:04}{month:02}{day:02}-{h:02}{m:02}{s:02}")
}

/// `YYYY-MM-DDTHH:MM:SSZ` (RFC 3339) in UTC.
pub(crate) fn utc_iso(unix_secs: u64) -> String {
    let (year, month, day, h, m, s) = civil(unix_secs);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn timestamps_are_utc_dates() {
        assert_eq!(utc_timestamp(0), "19700101-000000");
        assert_eq!(utc_timestamp(951_782_400), "20000229-000000"); // leap day
        assert_eq!(utc_timestamp(1_798_369_805), "20261227-111005");
        assert_eq!(utc_timestamp(4_102_444_799), "20991231-235959");
    }

    #[test]
    fn the_default_file_name_has_timestamp_and_id() {
        let now = UNIX_EPOCH + Duration::from_secs(1_798_369_805);
        assert_eq!(
            default_path(Path::new("/v/gnome-desktop-mcp"), now, "ab12cd34"),
            Path::new("/v/gnome-desktop-mcp/20261227-111005-ab12cd34.webm")
        );
    }

    #[test]
    fn the_videos_directory_comes_from_user_dirs() {
        let home = Path::new("/home/u");
        assert_eq!(videos_dir(home, None), Path::new("/home/u/Videos"));
        assert_eq!(videos_dir(home, Some("")), Path::new("/home/u/Videos"));
        let text = "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_VIDEOS_DIR=\"$HOME/Filme\"\n";
        assert_eq!(videos_dir(home, Some(text)), Path::new("/home/u/Filme"));
        let text = "XDG_VIDEOS_DIR=\"/data/video\"\n";
        assert_eq!(videos_dir(home, Some(text)), Path::new("/data/video"));
        // Pointing at home means the directory is switched off.
        let text = "XDG_VIDEOS_DIR=\"$HOME/\"\nXDG_VIDEOS_DIR=\"$HOME\"\n";
        assert_eq!(videos_dir(home, Some(text)), Path::new("/home/u/Videos"));
        let text = "XDG_VIDEOS_DIR=\"relative\"\n";
        assert_eq!(videos_dir(home, Some(text)), Path::new("/home/u/Videos"));
    }

    #[test]
    fn samples_are_spread_from_the_first_to_the_last_frame() {
        let frame = ms(33);
        let times = sample_times(Duration::from_secs(10), frame, 6);
        assert_eq!(times.len(), 6);
        assert_eq!(times[0], Duration::ZERO);
        assert_eq!(times[5], Duration::from_secs(10) - frame);
        let steps: Vec<_> = times.windows(2).map(|w| w[1] - w[0]).collect();
        let first = steps[0].as_secs_f64();
        assert!(steps.iter().all(|s| (s.as_secs_f64() - first).abs() < 1e-6));
    }

    #[test]
    fn sample_counts_at_the_edges() {
        let ten = Duration::from_secs(10);
        assert!(sample_times(ten, ms(33), 0).is_empty());
        assert_eq!(sample_times(ten, ms(33), 1), [Duration::from_secs(5)]);
        let two = sample_times(ten, ms(33), 2);
        assert_eq!(two, [Duration::ZERO, ten - ms(33)]);
        assert_eq!(sample_times(ten, ms(33), 12).len(), 12);
        // A video shorter than one frame still gives times inside it.
        assert_eq!(
            sample_times(ms(10), ms(33), 3),
            [Duration::ZERO; 3].to_vec()
        );
    }

    #[test]
    fn the_oldest_ended_recordings_are_forgotten_first() {
        let base = Instant::now();
        let at = |s| base + Duration::from_secs(s);
        let ended = [
            ("c".to_owned(), at(3)),
            ("a".to_owned(), at(1)),
            ("d".to_owned(), at(4)),
            ("b".to_owned(), at(2)),
        ];
        assert_eq!(oldest_ended(&ended, 4), Vec::<String>::new());
        assert_eq!(oldest_ended(&ended, 3), ["a"]);
        assert_eq!(oldest_ended(&ended, 1), ["a", "b", "c"]);
        assert_eq!(oldest_ended(&ended, 0).len(), 4);
        assert!(oldest_ended(&[], 2).is_empty());
        // The same end time: the id decides, so the result does not vary between runs.
        let tied = [("y".to_owned(), at(1)), ("x".to_owned(), at(1))];
        assert_eq!(oldest_ended(&tied, 1), ["x"]);
    }

    #[test]
    fn options_are_checked() {
        let ok = RecordOptions::default();
        assert_eq!(ok.fps, 30);
        assert_eq!(ok.max_duration, Duration::from_secs(600));
        assert!(validate(&ok).is_ok());
        for bad in [
            RecordOptions {
                fps: 0,
                ..ok.clone()
            },
            RecordOptions {
                fps: 61,
                ..ok.clone()
            },
            RecordOptions {
                max_duration: Duration::ZERO,
                ..ok.clone()
            },
        ] {
            assert_eq!(validate(&bad).unwrap_err().code(), "invalid_argument");
        }
    }

    #[test]
    fn the_pipeline_encodes_vp8_at_the_asked_rate() {
        let text = pipeline_description(42, 30);
        assert!(text.contains("pipewiresrc path=42"));
        assert!(text.contains("keepalive-time=33"));
        assert!(text.contains("framerate=30/1"));
        assert!(text.contains("vp8enc deadline=1 cpu-used=8 threads=2"));
        assert!(text.contains("webmmux"));
        assert!(pipeline_description(1, 60).contains("keepalive-time=16"));
    }

    #[test]
    fn an_existing_file_is_never_overwritten_and_directories_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/dir/a.webm");
        let made = reserve_file(Some(&path), "x").unwrap();
        assert_eq!(made, path);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&path), 0o600);
        let e = reserve_file(Some(&path), "x").unwrap_err();
        assert_eq!(e.code(), "file_exists");
        assert!(e.to_string().contains("a.webm"));
    }
}
