//! One function per tool. Each converts the arguments, calls the library, and converts the
//! result. Behaviour belongs in the library, where recipes use it too.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rmcp::model::{ContentBlock, Resource};
use tokio_util::sync::CancellationToken;

use super::args::*;
use super::results::{self, *};
use crate::desktop::{Lease, Registry};
use crate::error::{Error, Result};
use crate::input::{Button, TypeMethod};
use crate::recipe::Runs;

/// What a handler needs besides its arguments.
#[derive(Clone)]
pub struct Cx {
    pub registry: Arc<Registry>,
    pub runs: Arc<Runs>,
    /// Fires when the client cancels the call.
    pub cancel: CancellationToken,
}

impl Cx {
    /// A desktop to read from. Reading is fine while a recipe runs.
    async fn lease(&self, desktop_id: &str) -> Result<Lease> {
        self.registry.lease(desktop_id).await
    }

    /// A desktop to act on. A recipe owns the input of its desktop while it runs.
    async fn acting(&self, desktop_id: &str) -> Result<Lease> {
        let lease = self.registry.lease(desktop_id).await?;
        match self.runs.busy(desktop_id) {
            Some(run) => Err(Error::DesktopBusy(format!("recipe run {run} is running"))),
            None => Ok(lease),
        }
    }
}

fn png(bytes: &[u8]) -> ContentBlock {
    ContentBlock::image(STANDARD.encode(bytes), "image/png")
}

pub async fn desktop_open(cx: Cx, args: DesktopOpenArgs) -> Result<Output> {
    let opened = match args.plan()? {
        OpenPlan::Isolated(options) => cx.registry.open(options, &cx.cancel).await?,
        OpenPlan::Live => cx.registry.open_live(&cx.cancel).await?,
    };
    Ok(Output::data(&OpenOut {
        desktop_id: opened.id,
        mode: if opened.live { "live" } else { "isolated" },
        monitors: results::monitors(&opened.monitors),
        log_dir: opened.log_dir.display().to_string(),
        warnings: opened.warnings,
    }))
}

pub async fn desktop_status(cx: Cx, args: DesktopArgs) -> Result<Output> {
    let d = cx.lease(&args.desktop_id).await?;
    let status = d.run(d.status()).await?;
    let mut out = StatusOut::from(&status);
    out.recipe_run = cx.runs.busy(&args.desktop_id);
    Ok(Output::data(&out))
}

pub async fn desktop_close(cx: Cx, args: DesktopArgs) -> Result<Output> {
    // A recipe is stopped first: it releases input and finishes its files.
    let recipe = cx.runs.cancel_on_desktop(&args.desktop_id).await;
    let report = match cx.registry.close(&args.desktop_id).await {
        Ok(report) => Some(report),
        // A recipe that opened the desktop has closed it already.
        Err(Error::UnknownDesktop(_)) if recipe.as_ref().is_some_and(|r| r.opened_desktop) => None,
        Err(e) => return Err(e),
    };
    Ok(Output::data(&CloseOut {
        closed: true,
        recordings: report
            .iter()
            .flat_map(|r| r.recordings.iter())
            .map(RecordingOut::from)
            .collect(),
        recipe: recipe.map(|r| CancelledRecipeOut {
            run_id: r.run_id,
            status: r.status.name(),
            output_dir: r.output_dir,
        }),
    }))
}

pub async fn app_launch(cx: Cx, args: AppLaunchArgs) -> Result<Output> {
    let (target, cwd, env) = (args.target()?, args.cwd()?, args.env());
    let d = cx.acting(&args.desktop_id).await?;
    let launched = d.run(d.launch_app(&target, cwd.as_deref(), &env)).await?;
    Ok(Output::data(&LaunchOut::from(&launched)))
}

pub async fn window_activate(cx: Cx, args: WindowActivateArgs) -> Result<Output> {
    let d = cx.acting(&args.desktop_id).await?;
    let window = d.run(d.activate_window(args.window_id)).await?;
    Ok(Output::data(&WindowResultOut {
        window: WindowOut::from(&window),
    }))
}

pub async fn pointer_position(cx: Cx, args: DesktopArgs) -> Result<Output> {
    let d = cx.lease(&args.desktop_id).await?;
    let info = d.run(d.pointer_info()).await?;
    Ok(Output::data(&PointerPositionOut::from(&info)))
}

fn at(&(x, y): &(i32, i32)) -> PointOut {
    PointOut::at(x, y)
}

pub async fn pointer_move(cx: Cx, args: PointerMoveArgs) -> Result<Output> {
    let (spot, duration) = (args.spot()?, args.duration()?);
    let d = cx.acting(&args.desktop_id).await?;
    let moved = d.run(d.move_spot(&spot, duration)).await?;
    Ok(Output::data(&at(&moved.at).on(moved.element.as_ref())))
}

pub async fn pointer_click(cx: Cx, args: PointerClickArgs) -> Result<Output> {
    let (spot, count) = (args.spot()?, args.count()?);
    let d = cx.acting(&args.desktop_id).await?;
    let button = Button::from(args.button);
    let clicked = d
        .run(d.click_spot(&spot, button, count, &args.modifiers()))
        .await?;
    Ok(Output::data(&at(&clicked.at).on(clicked.element.as_ref())))
}

pub async fn pointer_drag(cx: Cx, args: PointerDragArgs) -> Result<Output> {
    let (duration, (from, to)) = (args.duration()?, args.spots()?);
    let d = cx.acting(&args.desktop_id).await?;
    let button = Button::from(args.button);
    let dragged = d.run(d.drag_spots(&from, &to, button, duration)).await?;
    Ok(Output::data(&at(&dragged.at).on(dragged.element.as_ref())))
}

pub async fn pointer_scroll(cx: Cx, args: PointerScrollArgs) -> Result<Output> {
    let (target, amount) = (args.spot()?, args.amount()?);
    let d = cx.acting(&args.desktop_id).await?;
    let scrolled = d.run(d.scroll_spot(target.as_ref(), amount)).await?;
    Ok(Output::data(
        &at(&scrolled.at).on(scrolled.element.as_ref()),
    ))
}

pub async fn ui_find(cx: Cx, args: UiFindArgs) -> Result<Output> {
    args.check()?;
    let d = cx.lease(&args.desktop_id).await?;
    let found = d.run(d.ui_find(&args.query(), &args.options())).await?;
    Ok(Output::data(&FindOut::from(&found)))
}

pub async fn type_text(cx: Cx, args: TypeTextArgs) -> Result<Output> {
    let d = cx.acting(&args.desktop_id).await?;
    // Never the text itself: it may be a password.
    let chars = args.text.chars().count();
    tracing::debug!(chars, "typing");
    let method = d
        .run(d.input().type_text(&args.text, args.options()))
        .await?;
    Ok(Output::data(&TypedOut {
        method: match method {
            TypeMethod::Paste => "paste",
            _ => "keys",
        },
        chars,
    }))
}

pub async fn press_key(cx: Cx, args: PressKeyArgs) -> Result<Output> {
    let d = cx.acting(&args.desktop_id).await?;
    d.run(d.input().press_key(&args.key)).await?;
    Ok(Output::data(&PressedOut { key: args.key }))
}

pub async fn screenshot(cx: Cx, args: ScreenshotArgs) -> Result<Output> {
    let d = cx.lease(&args.desktop_id).await?;
    let shot = d.run(d.screenshot(args.options())).await?;
    Ok(Output::with_content(
        &ScreenshotOut::from(&shot),
        vec![png(&shot.png)],
        Vec::new(),
    ))
}

pub async fn record_start(cx: Cx, args: RecordStartArgs) -> Result<Output> {
    let options = args.options()?;
    let d = cx.acting(&args.desktop_id).await?;
    let started = d.run(d.record_start(options)).await?;
    Ok(Output::data(&RecordStartOut {
        recording_id: started.id,
        path: started.path.display().to_string(),
        monitor: started.monitor,
    }))
}

pub async fn record_stop(cx: Cx, args: RecordStopArgs) -> Result<Output> {
    args.check()?;
    let d = cx.acting(&args.desktop_id).await?;
    let rec = d
        .run(d.record_stop(&args.recording_id, args.frames))
        .await?;
    let (stop_reason, error) = reason_parts(&rec.reason);
    let uri = file_uri(&rec.path);
    let name = rec.path.file_name().map_or_else(
        || "recording.webm".into(),
        |n| n.to_string_lossy().into_owned(),
    );
    let mut link = Resource::new(uri.clone(), name).with_mime_type("video/webm");
    if let Ok(meta) = std::fs::metadata(&rec.path) {
        link = link.with_size(meta.len());
    }
    // Each sample is an image after a line that says where in the video it is.
    let mut after = vec![ContentBlock::resource_link(link)];
    for sample in &rec.samples {
        after.push(ContentBlock::text(format!(
            "frame at {:.2} s",
            sample.time.as_secs_f64()
        )));
        after.push(png(&sample.png));
    }
    Ok(Output::with_content(
        &RecordStopOut {
            recording_id: rec.id.clone(),
            path: rec.path.display().to_string(),
            uri,
            duration: secs(rec.duration),
            frames: rec.frames,
            stop_reason,
            error,
            samples: rec
                .samples
                .iter()
                .map(|s| SampleOut { time: secs(s.time) })
                .collect(),
        },
        Vec::new(),
        after,
    ))
}

pub async fn wait_for(cx: Cx, args: WaitForArgs) -> Result<Output> {
    let (condition, timeout) = (args.condition()?, args.timeout()?);
    let d = cx.lease(&args.desktop_id).await?;
    let waited = d.run(d.wait_for(&condition, timeout)).await?;
    Ok(Output::data(&WaitOut {
        matched: waited.matched,
        elapsed: secs(waited.elapsed),
        window: waited.window.as_ref().map(WindowOut::from),
        element: waited.element.as_ref().map(ElementOut::from),
    }))
}
