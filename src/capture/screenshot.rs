//! Screenshots: pick what to capture, wait for the screen to settle, crop, scale, encode.
//!
//! Everything that decides something is a pure function (target, settle step, crop plan,
//! coordinate conversion), so it is tested without a desktop.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use image::RgbImage;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::{self, FilterType};
use tokio::time::sleep_until;

use super::stream::{PxRect, Stream};
use super::{Capture, Rect};
use crate::error::{Error, Result};
use crate::mutter::Monitor;
use crate::mutter::display_config::monitor_at;
use crate::shell::ShellClient;

/// The screen counts as settled when no frame arrived for this long. On a slow machine it
/// is longer, see [`quiet_for`].
pub const QUIET: Duration = Duration::from_millis(100);
/// The longest quiet time [`quiet_for`] gives.
pub const QUIET_MAX: Duration = Duration::from_millis(400);
/// Waiting for the screen to settle stops after this long.
pub const SETTLE_LIMIT: Duration = Duration::from_secs(1);
/// How long a screenshot waits for the frame that [`Capture::refresh`] asks for. It comes
/// within a few frames when the Shell works; this is only the bound for when it does not.
const REFRESH_LIMIT: Duration = Duration::from_millis(500);
/// The longest side of a screenshot, unless `full` is asked for.
pub const MAX_SIDE: u32 = 1568;
/// How many screenshots keep their coordinate conversion.
const SHOTS_KEPT: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenshotOptions {
    /// Index into the monitors of the desktop. Default: the monitor of the window or
    /// region, else the primary one.
    pub monitor: Option<usize>,
    /// Capture this window (its frame, as the Shell reports it).
    pub window: Option<u64>,
    /// Capture this part of the desktop, in logical pixels. It must lie on one monitor.
    pub region: Option<Rect>,
    /// Wait until no frame arrived for [`QUIET`], at most [`SETTLE_LIMIT`].
    pub settle: bool,
    /// Keep the full resolution instead of limiting the long side to [`MAX_SIDE`].
    pub full: bool,
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            monitor: None,
            window: None,
            region: None,
            settle: true,
            full: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Screenshot {
    pub png: Vec<u8>,
    /// Pass this with image coordinates to [`Capture::shot_point`].
    pub shot_id: u64,
    /// Size of the image in pixels.
    pub width: u32,
    pub height: u32,
    /// What was captured, in logical desktop pixels.
    pub region: Rect,
    /// Image pixels per logical pixel: 1.5 on a 150% monitor, below 1 after downscaling.
    pub scale: f64,
    /// Whether no frame arrived for 100 ms before the image was taken (the one frame that a
    /// screenshot asks for after that is not counted): `Some(false)` when
    /// the limit was reached (something keeps changing), `None` when settling was switched
    /// off, so nothing was checked.
    pub settled: Option<bool>,
    pub monitor: usize,
}

/// Where the pixels of a screenshot came from, to convert them back to logical pixels.
#[derive(Debug, Clone, PartialEq)]
struct Geometry {
    /// Logical position of the top left corner of the image.
    origin: (f64, f64),
    scale: f64,
    size: (u32, u32),
}

/// The screenshots that can still be converted, newest last.
#[derive(Debug, Default)]
pub(crate) struct Shots {
    next: u64,
    kept: VecDeque<(u64, Geometry)>,
}

impl Shots {
    fn record(&mut self, geometry: Geometry) -> u64 {
        self.next += 1;
        if self.kept.len() == SHOTS_KEPT {
            self.kept.pop_front();
        }
        self.kept.push_back((self.next, geometry));
        self.next
    }

    /// The logical pixel under image pixel (`x`, `y`) of a screenshot.
    fn point(&self, shot_id: u64, x: f64, y: f64) -> Result<(f64, f64)> {
        let (_, g) = self
            .kept
            .iter()
            .find(|(id, _)| *id == shot_id)
            .ok_or(Error::UnknownShot(shot_id))?;
        let (w, h) = g.size;
        if !(0.0..f64::from(w)).contains(&x) || !(0.0..f64::from(h)).contains(&y) {
            return Err(Error::InvalidArgument(format!(
                "({x}, {y}) is outside the {w}x{h} image of screenshot {shot_id}"
            )));
        }
        Ok((g.origin.0 + x / g.scale, g.origin.1 + y / g.scale))
    }
}

/// What to do next while waiting for the screen to settle.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Settled,
    TimedOut,
    /// Look again at this time, or earlier if a frame arrives.
    Wait(Instant),
}

/// What apps and the Shell did before the quiet time is counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatchUp {
    /// Every app answered, and the Shell painted. Count `quiet` from now. `apps` tells
    /// whether there was an app to ask. If not, the screen is a bare desktop.
    Done { quiet: Duration, apps: bool },
    /// An app did not answer in time, so the screen cannot be known to be up to date.
    Behind,
}

/// The quiet time for a machine on which the calls to apps took `round_trips`: three times
/// the slowest one, at least [`QUIET`] and at most [`QUIET_MAX`]. An app that needs 30 ms to
/// answer a call needs longer than 30 ms to draw, so a slow machine gets more time.
pub fn quiet_for(round_trips: &[Duration]) -> Duration {
    let slowest = round_trips.iter().max().copied().unwrap_or_default();
    (slowest * 3).clamp(QUIET, QUIET_MAX)
}

/// Decides if the screen is still. `call` is when the screenshot was asked for and counts
/// the limit from. A frame from before `from` does not count, so a screenshot never
/// returns earlier than `quiet` after `from`. `from` is `call`, or the moment that apps
/// and the Shell had caught up with it.
pub(crate) fn settle_step(
    call: Instant,
    from: Instant,
    last_frame: Option<Instant>,
    now: Instant,
    quiet: Duration,
    limit: Duration,
) -> Step {
    let quiet_since = last_frame.map_or(from, |at| at.max(from));
    let settled_at = quiet_since + quiet;
    let give_up_at = call + limit;
    if now >= settled_at {
        Step::Settled
    } else if now >= give_up_at {
        Step::TimedOut
    } else {
        Step::Wait(settled_at.min(give_up_at))
    }
}

/// Chooses the monitor (an index into `monitors`) and the logical region to capture.
/// `window_frame` is the frame of `options.window`, already looked up.
pub(crate) fn resolve_target(
    monitors: &[Monitor],
    options: &ScreenshotOptions,
    window_frame: Option<Rect>,
) -> Result<(usize, Rect)> {
    if options.window.is_some() && options.region.is_some() {
        return Err(Error::InvalidArgument(
            "a screenshot takes a window or a region, not both".into(),
        ));
    }
    if let Some(i) = options.monitor
        && i >= monitors.len()
    {
        return Err(Error::InvalidArgument(format!(
            "monitor {i} does not exist; the desktop has {}",
            monitors.len()
        )));
    }
    let describe = |r: &Rect| format!("x={} y={} {}x{}", r.x, r.y, r.width, r.height);

    if let Some(region) = options.region {
        if region.is_empty() {
            return Err(Error::InvalidArgument(
                "the region needs a positive width and height".into(),
            ));
        }
        let index = options
            .monitor
            .or_else(|| {
                monitors
                    .iter()
                    .position(|m| m.contains(f64::from(region.x), f64::from(region.y)))
            })
            .ok_or_else(|| Error::RegionOutOfBounds(describe(&region)))?;
        if !Rect::from(&monitors[index]).contains_rect(&region) {
            return Err(Error::RegionOutOfBounds(describe(&region)));
        }
        return Ok((index, region));
    }

    if let Some(frame) = window_frame {
        let index = options
            .monitor
            .or_else(|| {
                let (cx, cy) = (
                    f64::from(frame.x) + f64::from(frame.width) / 2.0,
                    f64::from(frame.y) + f64::from(frame.height) / 2.0,
                );
                monitor_at(monitors, cx, cy)
                    .and_then(|m| monitors.iter().position(|o| o.connector == m.connector))
                    .or_else(|| {
                        monitors
                            .iter()
                            .position(|m| Rect::from(m).intersect(&frame).is_some())
                    })
            })
            .ok_or_else(|| Error::RegionOutOfBounds(describe(&frame)))?;
        // A window may reach over the edge of the monitor.
        let visible = Rect::from(&monitors[index])
            .intersect(&frame)
            .ok_or_else(|| Error::RegionOutOfBounds(describe(&frame)))?;
        return Ok((index, visible));
    }

    let index = options
        .monitor
        .or_else(|| monitors.iter().position(|m| m.primary))
        .unwrap_or(0);
    Ok((index, Rect::from(&monitors[index])))
}

/// How to turn a frame into the screenshot of `region`.
#[derive(Debug, Clone, PartialEq)]
struct Plan {
    crop: PxRect,
    /// Size of the finished image.
    out: (u32, u32),
    geometry: Geometry,
}

/// The size an image of `size` gets when its long side may be `max_side` at most. Never
/// scales up.
pub(crate) fn fit(size: (u32, u32), max_side: Option<u32>) -> (u32, u32) {
    let long = size.0.max(size.1);
    match max_side {
        Some(max) if long > max => {
            let f = f64::from(max) / f64::from(long);
            let scaled = |v: u32| ((f64::from(v) * f).round() as u32).max(1);
            (scaled(size.0), scaled(size.1))
        }
        _ => size,
    }
}

/// `frame` is the size of the monitor's frame in pixels; it rules if it differs from what
/// the monitor geometry predicts.
fn plan(monitor: &Monitor, region: Rect, frame: (u32, u32), max_side: Option<u32>) -> Plan {
    let s = monitor.stream_scale;
    let edge = |logical: i32, origin: i32, limit: u32| {
        (((f64::from(logical) - f64::from(origin)) * s)
            .round()
            .max(0.0) as u32)
            .min(limit)
    };
    let x0 = edge(region.x, monitor.x, frame.0.saturating_sub(1));
    let y0 = edge(region.y, monitor.y, frame.1.saturating_sub(1));
    let x1 = edge(region.x + region.width, monitor.x, frame.0).max(x0 + 1);
    let y1 = edge(region.y + region.height, monitor.y, frame.1).max(y0 + 1);
    let crop = PxRect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    };
    let out = fit((crop.width, crop.height), max_side);
    Plan {
        crop,
        out,
        geometry: Geometry {
            origin: (
                f64::from(monitor.x) + f64::from(x0) / s,
                f64::from(monitor.y) + f64::from(y0) / s,
            ),
            // Image pixels per logical pixel, measured on the width.
            scale: f64::from(out.0) * s / f64::from(crop.width),
            size: out,
        },
    }
}

/// Scales the image if `out` differs from its size, and encodes it as PNG. The fast
/// compression is several times quicker than the default and the files stay reasonable.
pub(crate) fn encode_png(image: RgbImage, out: (u32, u32)) -> Result<Vec<u8>> {
    let image = if image.dimensions() == out {
        image
    } else {
        imageops::resize(&image, out.0, out.1, FilterType::Lanczos3)
    };
    let mut png = Vec::new();
    let encoder = PngEncoder::new_with_quality(&mut png, CompressionType::Fast, PngFilter::Sub);
    image
        .write_with_encoder(encoder)
        .map_err(|e| Error::Capture(format!("cannot encode the PNG: {e}")))?;
    Ok(png)
}

/// Waits until the stream has been quiet for `quiet`, or `limit` has passed since `call`.
/// True if the screen settled.
async fn wait_settled(
    stream: &Stream,
    call: Instant,
    from: Instant,
    quiet: Duration,
    limit: Duration,
) -> Result<bool> {
    let mut progress = stream.subscribe();
    loop {
        if let Some(reason) = stream.failure() {
            return Err(Error::Capture(reason));
        }
        let last = stream.latest().map(|f| f.at);
        match settle_step(call, from, last, Instant::now(), quiet, limit) {
            Step::Settled => return Ok(true),
            Step::TimedOut => return Ok(false),
            Step::Wait(until) => {
                tokio::select! {
                    _ = progress.changed() => {}
                    _ = sleep_until(until.into()) => {}
                }
            }
        }
    }
}

impl Capture {
    /// Takes a screenshot for a caller that made apps and the Shell catch up first
    /// (`caught_up` is `Some` exactly when `settle` is on). `call` is when it began; the
    /// settle limit counts from there, the quiet time from now.
    pub async fn screenshot_after(
        &self,
        shell: &ShellClient,
        options: ScreenshotOptions,
        call: Instant,
        caught_up: Option<CatchUp>,
    ) -> Result<Screenshot> {
        self.ensure_open()?;
        let window_frame = match options.window {
            Some(id) => {
                let window = shell
                    .windows()
                    .await?
                    .into_iter()
                    .find(|w| w.id == id)
                    .ok_or(Error::WindowNotFound(id))?;
                Some(Rect::from(window.frame))
            }
            None => None,
        };
        let (monitor, region) = resolve_target(&self.monitors, &options, window_frame)?;
        let stream = &self.streams[monitor];

        let settled = match (options.settle, caught_up) {
            (true, Some(CatchUp::Done { quiet, apps })) => {
                let settled =
                    wait_settled(stream, call, Instant::now(), quiet, SETTLE_LIMIT).await?;
                if settled && apps {
                    Self::refresh(stream, shell).await?;
                }
                Some(settled)
            }
            (true, _) => Some(false),
            (false, _) => None,
        };
        self.ensure_open()?;
        if let Some(reason) = stream.failure() {
            return Err(Error::Capture(reason));
        }
        let frame = stream
            .latest()
            .ok_or_else(|| Error::Capture("the monitor has not delivered a frame".into()))?;
        let plan = plan(
            &self.monitors[monitor],
            region,
            frame.size()?,
            (!options.full).then_some(MAX_SIDE),
        );

        let Plan {
            crop,
            out,
            geometry,
        } = plan;
        let png = tokio::task::spawn_blocking(move || encode_png(frame.rgb(Some(crop))?, out))
            .await
            .map_err(|e| Error::Capture(format!("the encoder stopped: {e}")))??;
        let scale = geometry.scale;
        let shot_id = self.shots.lock().expect("shots lock").record(geometry);
        Ok(Screenshot {
            png,
            shot_id,
            width: out.0,
            height: out.1,
            region,
            scale,
            settled,
            monitor,
        })
    }

    /// Makes sure that the newest frame of `stream` shows everything that was painted so far.
    ///
    /// Mutter records a frame of a monitor at most every 33 ms. A frame that comes sooner is
    /// dropped, and Mutter queues a follow-up paint to record it later. Measured on Mutter
    /// 50.6 with two monitors: for a monitor whose view is not at (0, 0) of the layout the
    /// follow-up never paints that view. So when an app draws what a click changed less than
    /// 33 ms after the last frame, the newest frame can show the screen from before the
    /// click, and nothing comes after it. The quiet time cannot see that, as no frame
    /// arrives. After the quiet time, one more paint of the whole stage is not too early,
    /// so it is recorded, and its frame shows the screen as it is.
    async fn refresh(stream: &Stream, shell: &ShellClient) -> Result<()> {
        let before = stream.latest().map_or(0, |f| f.number);
        let mut progress = stream.subscribe();
        if !shell.wait_frame().await? {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + REFRESH_LIMIT;
        loop {
            if let Some(reason) = stream.failure() {
                return Err(Error::Capture(reason));
            }
            if stream.latest().is_some_and(|f| f.number > before) {
                return Ok(());
            }
            if tokio::time::timeout_at(deadline, progress.changed())
                .await
                .is_err()
            {
                // No frame: the monitor was painted and had nothing to record.
                return Ok(());
            }
        }
    }

    /// The index of the monitor that [`Self::wait_still_after`] watches: the one asked for, or the
    /// primary one.
    pub fn still_monitor(&self, monitor: Option<usize>) -> Result<usize> {
        self.ensure_open()?;
        match monitor {
            Some(i) if i < self.monitors.len() => Ok(i),
            Some(i) => Err(Error::InvalidArgument(format!(
                "monitor {i} does not exist; the desktop has {}",
                self.monitors.len()
            ))),
            None => Ok(self.monitors.iter().position(|m| m.primary).unwrap_or(0)),
        }
    }

    /// Waits until a monitor showed no new frame for `quiet`, at most `timeout` from `call`,
    /// which is when the caller began to make apps and the Shell catch up. `quiet` counts,
    /// whatever `caught_up` says; a caller that is behind gets `false`.
    pub async fn wait_still_after(
        &self,
        index: usize,
        call: Instant,
        quiet: Duration,
        timeout: Duration,
        caught_up: Option<CatchUp>,
    ) -> Result<bool> {
        self.ensure_open()?;
        match caught_up {
            Some(CatchUp::Behind) => Ok(false),
            _ => wait_settled(&self.streams[index], call, Instant::now(), quiet, timeout).await,
        }
    }

    /// The monitor and the logical region that a screenshot with these options captures.
    pub fn target(
        &self,
        options: &ScreenshotOptions,
        window_frame: Option<Rect>,
    ) -> Result<(usize, Rect)> {
        resolve_target(&self.monitors, options, window_frame)
    }

    /// The logical rectangle of a monitor.
    pub fn monitor_rect(&self, index: usize) -> Rect {
        Rect::from(&self.monitors[index])
    }

    /// Converts a pixel of an earlier screenshot to logical desktop pixels, for pointer
    /// tools. Only the most recent screenshots are remembered.
    pub fn shot_point(&self, shot_id: u64, x: f64, y: f64) -> Result<(f64, f64)> {
        self.shots.lock().expect("shots lock").point(shot_id, x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    fn step(base: Instant, last: Option<u64>, now: u64) -> Step {
        settle_step(
            base,
            base,
            last.map(|ms| at(base, ms)),
            at(base, now),
            QUIET,
            SETTLE_LIMIT,
        )
    }

    #[test]
    fn an_idle_screen_settles_a_quiet_period_after_the_call() {
        let base = Instant::now();
        assert_eq!(step(base, None, 0), Step::Wait(at(base, 100)));
        assert_eq!(step(base, None, 99), Step::Wait(at(base, 100)));
        assert_eq!(step(base, None, 100), Step::Settled);
    }

    #[test]
    fn a_frame_from_before_the_call_does_not_count() {
        let base = Instant::now() + Duration::from_secs(10);
        let old = Some(base - Duration::from_millis(30));
        assert_eq!(
            settle_step(base, base, old, base, QUIET, SETTLE_LIMIT),
            Step::Wait(at(base, 100))
        );
    }

    #[test]
    fn every_frame_restarts_the_quiet_period() {
        let base = Instant::now();
        assert_eq!(step(base, Some(60), 100), Step::Wait(at(base, 160)));
        assert_eq!(step(base, Some(60), 159), Step::Wait(at(base, 160)));
        assert_eq!(step(base, Some(60), 160), Step::Settled);
    }

    #[test]
    fn constant_frames_hit_the_limit() {
        let base = Instant::now();
        // A frame every 16 ms: the quiet period never completes.
        assert_eq!(step(base, Some(992), 999), Step::Wait(at(base, 1000)));
        assert_eq!(step(base, Some(992), 1000), Step::TimedOut);
    }

    #[test]
    fn settling_exactly_at_the_limit_counts_as_settled() {
        let base = Instant::now();
        assert_eq!(step(base, Some(900), 1000), Step::Settled);
    }

    #[test]
    fn a_simulated_run_with_invented_frame_times() {
        // Frames at 20, 55 and 90 ms, then nothing: settled 100 ms after the last one.
        let base = Instant::now();
        let frames = [20u64, 55, 90];
        let mut now = 0;
        let outcome = loop {
            let last = frames.iter().copied().filter(|&f| f <= now).max();
            match step(base, last, now) {
                Step::Wait(until) => {
                    now = u64::try_from(until.duration_since(base).as_millis()).unwrap();
                }
                done => break (done, now),
            }
        };
        assert_eq!(outcome, (Step::Settled, 190));
    }

    #[test]
    fn quiet_time_is_counted_from_the_moment_that_apps_caught_up_but_the_limit_from_the_call() {
        let call = Instant::now();
        let caught_up = at(call, 300);
        // A frame that came while apps caught up does not count, so nothing is settled yet.
        let frame = Some(at(call, 250));
        let step = |now| settle_step(call, caught_up, frame, at(call, now), QUIET, SETTLE_LIMIT);
        assert_eq!(step(300), Step::Wait(at(call, 400)));
        assert_eq!(step(399), Step::Wait(at(call, 400)));
        assert_eq!(step(400), Step::Settled);
        // A frame after it does.
        let late = Some(at(call, 350));
        assert_eq!(
            settle_step(call, caught_up, late, at(call, 400), QUIET, SETTLE_LIMIT),
            Step::Wait(at(call, 450))
        );
        // The limit still ends at one second after the call.
        let late = Some(at(call, 990));
        assert_eq!(
            settle_step(call, caught_up, late, at(call, 1000), QUIET, SETTLE_LIMIT),
            Step::TimedOut
        );
    }

    #[test]
    fn the_quiet_time_grows_with_the_slowest_round_trip_between_two_bounds() {
        let ms = Duration::from_millis;
        assert_eq!(quiet_for(&[]), QUIET);
        assert_eq!(
            quiet_for(&[ms(2), ms(5)]),
            QUIET,
            "a fast machine keeps 100 ms"
        );
        assert_eq!(quiet_for(&[ms(33)]), ms(100));
        assert_eq!(quiet_for(&[ms(10), ms(60), ms(20)]), ms(180));
        assert_eq!(quiet_for(&[ms(1000)]), QUIET_MAX, "and the time has a cap");
    }

    fn monitor(x: i32, width: i32, height: i32, scale: f64, primary: bool) -> Monitor {
        Monitor {
            connector: format!("Meta-{x}"),
            x,
            y: 0,
            width,
            height,
            scale,
            primary,
            stream_scale: scale,
        }
    }

    fn two_monitors() -> Vec<Monitor> {
        vec![
            monitor(0, 1280, 800, 1.0, false),
            monitor(1280, 1024, 768, 1.0, true),
        ]
    }

    fn target(options: ScreenshotOptions, window: Option<Rect>) -> Result<(usize, Rect)> {
        resolve_target(&two_monitors(), &options, window)
    }

    #[test]
    fn the_default_target_is_the_primary_monitor() {
        let (i, region) = target(ScreenshotOptions::default(), None).unwrap();
        assert_eq!((i, region), (1, Rect::new(1280, 0, 1024, 768)));
        let first = [monitor(0, 640, 400, 2.0, false)];
        let (i, _) = resolve_target(&first, &ScreenshotOptions::default(), None).unwrap();
        assert_eq!(i, 0, "without a primary monitor the first one is used");
        let (i, region) = target(
            ScreenshotOptions {
                monitor: Some(0),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!((i, region), (0, Rect::new(0, 0, 1280, 800)));
    }

    #[test]
    fn a_region_must_lie_on_one_monitor() {
        let region = |r| ScreenshotOptions {
            region: Some(r),
            ..Default::default()
        };
        let (i, r) = target(region(Rect::new(1300, 10, 100, 50)), None).unwrap();
        assert_eq!((i, r), (1, Rect::new(1300, 10, 100, 50)));
        // The last pixel row and column are inside.
        assert!(target(region(Rect::new(1279, 799, 1, 1)), None).is_ok());
        for bad in [
            Rect::new(1200, 0, 200, 100), // spans both monitors
            Rect::new(1279, 799, 2, 1),
            Rect::new(0, 790, 10, 20), // below the monitor
            Rect::new(-5, 0, 10, 10),
            Rect::new(5000, 0, 10, 10),
        ] {
            let e = target(region(bad), None).unwrap_err();
            assert_eq!(e.code(), "out_of_bounds", "{bad:?}");
        }
        let e = target(region(Rect::new(0, 0, 0, 10)), None).unwrap_err();
        assert_eq!(e.code(), "invalid_argument");
    }

    #[test]
    fn a_window_is_cropped_to_its_monitor() {
        let window = |frame| {
            let options = ScreenshotOptions {
                window: Some(7),
                ..Default::default()
            };
            target(options, Some(frame))
        };
        let (i, r) = window(Rect::new(100, 50, 640, 480)).unwrap();
        assert_eq!((i, r), (0, Rect::new(100, 50, 640, 480)));
        // Hanging over the left edge of the first monitor.
        let (i, r) = window(Rect::new(-100, 50, 640, 480)).unwrap();
        assert_eq!((i, r), (0, Rect::new(0, 50, 540, 480)));
        // Mostly on the second monitor.
        let (i, r) = window(Rect::new(1200, 0, 400, 300)).unwrap();
        assert_eq!((i, r), (1, Rect::new(1280, 0, 320, 300)));
        assert_eq!(
            window(Rect::new(9000, 0, 10, 10)).unwrap_err().code(),
            "out_of_bounds"
        );
    }

    #[test]
    fn bad_combinations_are_invalid_arguments() {
        let both = ScreenshotOptions {
            window: Some(1),
            region: Some(Rect::new(0, 0, 1, 1)),
            ..Default::default()
        };
        assert_eq!(target(both, None).unwrap_err().code(), "invalid_argument");
        let missing = ScreenshotOptions {
            monitor: Some(2),
            ..Default::default()
        };
        assert_eq!(
            target(missing, None).unwrap_err().code(),
            "invalid_argument"
        );
    }

    #[test]
    fn long_sides_are_limited_but_never_scaled_up() {
        assert_eq!(fit((1280, 800), Some(MAX_SIDE)), (1280, 800));
        assert_eq!(fit((1568, 100), Some(MAX_SIDE)), (1568, 100));
        assert_eq!(fit((3840, 2160), Some(MAX_SIDE)), (1568, 882));
        assert_eq!(fit((800, 3000), Some(MAX_SIDE)), (418, 1568));
        assert_eq!(fit((3840, 2160), None), (3840, 2160));
        assert_eq!(fit((10000, 1), Some(MAX_SIDE)), (1568, 1));
    }

    #[test]
    fn a_plan_at_scale_one_crops_in_monitor_pixels() {
        let m = monitor(1280, 1024, 768, 1.0, true);
        let p = plan(
            &m,
            Rect::new(1300, 10, 200, 100),
            (1024, 768),
            Some(MAX_SIDE),
        );
        assert_eq!(
            p.crop,
            PxRect {
                x: 20,
                y: 10,
                width: 200,
                height: 100
            }
        );
        assert_eq!(p.out, (200, 100));
        assert_eq!(p.geometry.origin, (1300.0, 10.0));
        assert_eq!(p.geometry.scale, 1.0);
    }

    #[test]
    fn plans_at_scale_one_and_a_half_and_two_use_stream_pixels() {
        // 1200x720 pixels at 150%: 800x480 logical.
        let m = monitor(0, 800, 480, 1.5, true);
        let whole = plan(&m, Rect::new(0, 0, 800, 480), (1200, 720), Some(MAX_SIDE));
        assert_eq!((whole.crop.width, whole.crop.height), (1200, 720));
        assert_eq!(whole.out, (1200, 720));
        assert_eq!(whole.geometry.scale, 1.5);
        let part = plan(
            &m,
            Rect::new(100, 40, 200, 100),
            (1200, 720),
            Some(MAX_SIDE),
        );
        assert_eq!(
            part.crop,
            PxRect {
                x: 150,
                y: 60,
                width: 300,
                height: 150
            }
        );
        assert_eq!(part.geometry.origin, (100.0, 40.0));
        assert_eq!(part.geometry.scale, 1.5);
        // An odd logical edge lands between two pixels and is rounded.
        let odd = plan(&m, Rect::new(1, 1, 10, 10), (1200, 720), None);
        assert_eq!(odd.crop.x, 2);
        assert_eq!(odd.geometry.origin, (2.0 / 1.5, 2.0 / 1.5));

        let m = monitor(0, 640, 400, 2.0, true);
        let p = plan(&m, Rect::new(10, 10, 100, 50), (1280, 800), Some(MAX_SIDE));
        assert_eq!((p.crop.x, p.crop.width, p.out.0), (20, 200, 200));
        assert_eq!(p.geometry.scale, 2.0);
    }

    #[test]
    fn a_downscaled_plan_reports_a_smaller_scale() {
        let m = monitor(0, 3200, 2000, 1.0, true);
        let p = plan(
            &m,
            Rect::new(0, 0, 3200, 2000),
            (3200, 2000),
            Some(MAX_SIDE),
        );
        assert_eq!(p.out, (1568, 980));
        assert!(
            (p.geometry.scale - 0.49).abs() < 1e-9,
            "{}",
            p.geometry.scale
        );
        let full = plan(&m, Rect::new(0, 0, 3200, 2000), (3200, 2000), None);
        assert_eq!(full.out, (3200, 2000));
        assert_eq!(full.geometry.scale, 1.0);
    }

    #[test]
    fn a_plan_stays_inside_a_frame_smaller_than_predicted() {
        let m = monitor(0, 1280, 800, 1.0, true);
        let p = plan(&m, Rect::new(0, 0, 1280, 800), (1200, 700), None);
        assert_eq!(
            p.crop,
            PxRect {
                x: 0,
                y: 0,
                width: 1200,
                height: 700
            }
        );
        let p = plan(&m, Rect::new(1279, 799, 1, 1), (1200, 700), None);
        assert!(p.crop.x + p.crop.width <= 1200 && p.crop.y + p.crop.height <= 700);
    }

    #[test]
    fn image_pixels_convert_back_to_logical_pixels() {
        let mut shots = Shots::default();
        // Scale 1.5, region starting at logical (100, 40).
        let m = monitor(0, 800, 480, 1.5, true);
        let p = plan(&m, Rect::new(100, 40, 200, 100), (1200, 720), None);
        let a = shots.record(p.geometry);
        // Downscaled by half, region on the second monitor.
        let m = monitor(1280, 1280, 800, 1.0, false);
        let p = plan(&m, Rect::new(1280, 0, 1280, 800), (1280, 800), Some(640));
        let b = shots.record(p.geometry);
        assert_eq!((a, b), (1, 2));

        assert_eq!(shots.point(a, 0.0, 0.0).unwrap(), (100.0, 40.0));
        assert_eq!(shots.point(a, 150.0, 75.0).unwrap(), (200.0, 90.0));
        assert_eq!(
            shots.point(b, 320.0, 200.0).unwrap(),
            (1280.0 + 640.0, 400.0)
        );
        assert_eq!(shots.point(b, 0.0, 0.0).unwrap(), (1280.0, 0.0));
    }

    #[test]
    fn scale_two_converts_exactly() {
        let mut shots = Shots::default();
        let m = monitor(0, 640, 400, 2.0, true);
        let p = plan(&m, Rect::new(0, 0, 640, 400), (1280, 800), Some(MAX_SIDE));
        let id = shots.record(p.geometry);
        assert_eq!(shots.point(id, 1000.0, 500.0).unwrap(), (500.0, 250.0));
    }

    #[test]
    fn unknown_ids_and_pixels_outside_the_image_are_errors() {
        let mut shots = Shots::default();
        let m = monitor(0, 100, 50, 1.0, true);
        let id = shots.record(plan(&m, Rect::new(0, 0, 100, 50), (100, 50), None).geometry);
        assert_eq!(
            shots.point(99, 1.0, 1.0).unwrap_err().code(),
            "unknown_shot"
        );
        assert_eq!(shots.point(0, 1.0, 1.0).unwrap_err().code(), "unknown_shot");
        for (x, y) in [(100.0, 0.0), (0.0, 50.0), (-1.0, 0.0)] {
            assert_eq!(
                shots.point(id, x, y).unwrap_err().code(),
                "invalid_argument"
            );
        }
        assert!(shots.point(id, 99.5, 49.5).is_ok());
    }

    #[test]
    fn only_the_newest_shots_are_remembered() {
        let mut shots = Shots::default();
        let m = monitor(0, 10, 10, 1.0, true);
        let g = plan(&m, Rect::new(0, 0, 10, 10), (10, 10), None).geometry;
        let ids: Vec<u64> = (0..SHOTS_KEPT + 3)
            .map(|_| shots.record(g.clone()))
            .collect();
        assert_eq!(
            shots.point(ids[0], 1.0, 1.0).unwrap_err().code(),
            "unknown_shot"
        );
        assert_eq!(
            shots.point(ids[2], 1.0, 1.0).unwrap_err().code(),
            "unknown_shot"
        );
        assert!(shots.point(ids[3], 1.0, 1.0).is_ok());
        assert!(shots.point(*ids.last().unwrap(), 1.0, 1.0).is_ok());
        assert_eq!(
            *ids.last().unwrap(),
            (SHOTS_KEPT + 3) as u64,
            "ids never repeat"
        );
    }

    #[test]
    fn encoding_scales_and_produces_a_png() {
        let image = RgbImage::from_fn(400, 200, |x, _| {
            if x < 200 {
                image::Rgb([255, 0, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        });
        let png = encode_png(image, (100, 50)).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (100, 50));
        assert_eq!(decoded.get_pixel(10, 25).0, [255, 0, 0]);
        assert_eq!(decoded.get_pixel(90, 25).0, [0, 0, 255]);
    }
}
