//! The frames of one monitor. A GStreamer pipeline reads the monitor's PipeWire node and
//! keeps only the newest frame, with the time it arrived and a counter.
//!
//! Mutter sends a frame only when something on the monitor changed, so an idle screen sends
//! none. The pipeline therefore must not repeat frames (no `keepalive-time`): the settle
//! logic of screenshots counts them.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use image::RgbImage;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::error::{Error, Result, within};

/// How long a new desktop may take to deliver its first frame.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// A rectangle of a frame, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PxRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The newest frame of a stream.
#[derive(Clone)]
pub struct Frame {
    sample: gst::Sample,
    /// When the frame arrived.
    pub at: Instant,
    /// Counts from 1, so equal numbers mean the same frame.
    pub number: u64,
}

impl Frame {
    /// The size in pixels.
    pub fn size(&self) -> Result<(u32, u32)> {
        let info = video_info(&self.sample)?;
        Ok((info.width(), info.height()))
    }

    /// The pixels as tightly packed RGB, cropped to `crop` if given (clamped to the frame).
    /// Copies the data, so call it off the async threads.
    pub fn rgb(&self, crop: Option<PxRect>) -> Result<RgbImage> {
        rgb_image(&self.sample, crop)
    }
}

fn video_info(sample: &gst::Sample) -> Result<gst_video::VideoInfo> {
    let caps = sample
        .caps()
        .ok_or_else(|| Error::Capture("a frame has no caps".into()))?;
    gst_video::VideoInfo::from_caps(caps)
        .map_err(|e| Error::Capture(format!("unexpected frame format: {e}")))
}

/// Copies the RGB pixels of a sample, cropped to `crop` (clamped to the sample).
pub(crate) fn rgb_image(sample: &gst::Sample, crop: Option<PxRect>) -> Result<RgbImage> {
    let info = video_info(sample)?;
    let buffer = sample
        .buffer()
        .ok_or_else(|| Error::Capture("a frame has no data".into()))?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|e| Error::Capture(format!("cannot read a frame: {e}")))?;
    let data = frame
        .plane_data(0)
        .map_err(|e| Error::Capture(format!("cannot read a frame: {e}")))?;
    let stride = frame.plane_stride()[0] as usize;
    let (frame_w, frame_h) = (info.width(), info.height());
    let crop = crop.unwrap_or(PxRect {
        x: 0,
        y: 0,
        width: frame_w,
        height: frame_h,
    });
    let x = crop.x.min(frame_w.saturating_sub(1));
    let y = crop.y.min(frame_h.saturating_sub(1));
    let width = crop.width.min(frame_w - x).max(1);
    let height = crop.height.min(frame_h - y).max(1);

    let row_bytes = width as usize * 3;
    let mut out = Vec::with_capacity(row_bytes * height as usize);
    for row in y..y + height {
        let start = row as usize * stride + x as usize * 3;
        out.extend_from_slice(&data[start..start + row_bytes]);
    }
    Ok(RgbImage::from_raw(width, height, out).expect("buffer has width * height * 3 bytes"))
}

/// What the watchers of a stream can see change.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    /// Frames received so far.
    pub frames: u64,
    /// Why the pipeline stopped delivering frames, if it did.
    pub failure: Option<String>,
}

pub struct Stream {
    pipeline: gst::Pipeline,
    latest: Arc<Mutex<Option<Frame>>>,
    progress: Arc<watch::Sender<Progress>>,
    watcher: JoinHandle<()>,
}

impl Stream {
    /// Starts reading the PipeWire node. Frames arrive on GStreamer's own threads.
    pub fn start(node_id: u32) -> Result<Self> {
        super::init()?;
        let description = format!(
            "pipewiresrc path={node_id} do-timestamp=true ! videoconvert ! \
             video/x-raw,format=RGB ! appsink name=sink sync=false max-buffers=1 drop=true"
        );
        let pipeline = gst::parse::launch(&description)
            .map_err(|e| Error::Capture(format!("cannot build the capture pipeline: {e}")))?
            .downcast::<gst::Pipeline>()
            .expect("a pipeline description gives a pipeline");
        let sink = pipeline
            .by_name("sink")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .expect("the description has an appsink");

        let latest = Arc::new(Mutex::new(None));
        let progress = Arc::new(watch::channel(Progress::default()).0);
        let callbacks = {
            let (latest, progress) = (latest.clone(), progress.clone());
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let mut newest = latest.lock().expect("frame lock");
                    let number = newest.as_ref().map_or(0, |f: &Frame| f.number) + 1;
                    *newest = Some(Frame {
                        sample,
                        at: Instant::now(),
                        number,
                    });
                    drop(newest);
                    progress.send_modify(|p| p.frames = number);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build()
        };
        sink.set_callbacks(callbacks);

        // Errors and an unexpected end go into `progress`, where every waiter sees them.
        let mut messages = pipeline
            .bus()
            .expect("a pipeline has a bus")
            .stream_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]);
        let failures = progress.clone();
        let watcher = tokio::spawn(async move {
            if let Some(message) = messages.next().await {
                let reason = match message.view() {
                    gst::MessageView::Error(e) => match e.debug() {
                        Some(debug) => format!("{} ({debug})", e.error()),
                        None => e.error().to_string(),
                    },
                    _ => "the stream ended".to_owned(),
                };
                failures.send_modify(|p| p.failure = Some(reason));
            }
        });

        let stream = Self {
            pipeline,
            latest,
            progress,
            watcher,
        };
        stream
            .pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| Error::Capture(format!("cannot start the capture pipeline: {e}")))?;
        Ok(stream)
    }

    /// The newest frame; `None` until the first one arrived.
    pub fn latest(&self) -> Option<Frame> {
        self.latest.lock().expect("frame lock").clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Progress> {
        self.progress.subscribe()
    }

    /// The error that stopped the stream, if there was one.
    pub fn failure(&self) -> Option<String> {
        self.progress.borrow().failure.clone()
    }

    /// Resolves when the first frame has arrived, or fails if the pipeline fails or takes
    /// too long.
    pub async fn wait_first_frame(&self) -> Result<()> {
        let mut progress = self.subscribe();
        within("the first frame of a monitor", FIRST_FRAME_TIMEOUT, async {
            loop {
                {
                    let p = progress.borrow_and_update();
                    if let Some(reason) = &p.failure {
                        return Err(Error::Capture(reason.clone()));
                    }
                    if p.frames > 0 {
                        return Ok(());
                    }
                }
                progress.changed().await.map_err(|_| Error::DesktopClosed)?;
            }
        })
        .await
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.watcher.abort();
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
