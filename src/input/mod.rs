//! Pointer and keyboard input for a desktop, with everything held down tracked so it can
//! be released on error and on close.

pub mod clipboard;
pub mod keyboard;
pub mod layout;
pub mod pointer;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Mutex as AsyncMutex, MutexGuard};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::mutter::display_config::monitor_at;
use crate::mutter::{MonitorStream, MutterSession};
use crate::shell::ShellClient;
use clipboard::Clipboard;
pub use clipboard::Policy as ClipboardPolicy;
pub use keyboard::{Chord, Modifier, parse_chord};
use keyboard::{Key, KeyEvent, press_events, resolve};
use layout::Layout;
pub use pointer::Button;

/// Tapping Shift once after the session starts, then waiting this long, avoids losing the
/// first typed characters. Measured: 0 of 6 runs lost text, against 1 of 6 without the wait.
const WARM_UP_DELAY: Duration = Duration::from_millis(250);
/// Time a button stays pressed.
const CLICK_HOLD: Duration = Duration::from_millis(40);
/// Time between typed keys.
const KEY_INTERVAL: Duration = Duration::from_millis(10);
const POINTER_READBACK: Duration = Duration::from_millis(250);
const POINTER_POLL: Duration = Duration::from_millis(5);
const PASTE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long [`Input::close`] still waits for the application to read a paste. Shorter than
/// [`PASTE_TIMEOUT`]: the client may kill the server soon, and on a live desktop the user's
/// clipboard must be back before that.
const PASTE_CLOSE_WAIT: Duration = Duration::from_secs(2);
/// After the application has read the pasted text it still has to insert it. Replacing the
/// selection before that makes GTK drop the paste. (Mutter's own copy of the text does not
/// count as the application: see [`clipboard::Clipboard::settle`].) Also waited when no
/// request came, before the old clipboard goes back.
const PASTE_SETTLE: Duration = Duration::from_millis(150);
/// How often a paste offers its text again when somebody else takes the clipboard before
/// the paste key is pressed.
const PASTE_REOFFERS: usize = 3;
/// `NotifyPointerAxis` flags: the source is a finger; and the end of the scroll.
const AXIS_FINGER: u32 = 4;
const AXIS_FINISH: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TypeMethod {
    /// Keys if the active layout has every character, otherwise paste.
    #[default]
    Auto,
    Keys,
    Paste,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TypeOptions {
    pub method: TypeMethod,
    /// Paste with ctrl+shift+v, which terminals use.
    pub terminal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scroll {
    /// Mouse wheel clicks; positive scrolls down or right.
    Steps { dx: i32, dy: i32 },
    /// Pixels of a smooth scroll; 10 pixels count as one wheel click.
    Pixels { dx: f64, dy: f64 },
}

/// Decides how to type `text`. Pure, so the choice is tested without a desktop.
pub fn choose_method(layout: &Layout, text: &str, requested: TypeMethod) -> Result<TypeMethod> {
    choose_method_with(layout, text, requested, ClipboardPolicy::Replace)
}

/// Like [`choose_method`]. When the clipboard is the user's ([`ClipboardPolicy::Keep`]),
/// `Auto` never pastes: a paste takes the clipboard for a moment, and the agent must ask
/// for that by name.
pub fn choose_method_with(
    layout: &Layout,
    text: &str,
    requested: TypeMethod,
    policy: ClipboardPolicy,
) -> Result<TypeMethod> {
    let missing = layout.missing(text);
    let unavailable = |c: char| Error::KeyUnavailable {
        key: format!("{c:?}"),
        layout: layout.id().to_owned(),
    };
    match requested {
        TypeMethod::Auto if missing.is_empty() => Ok(TypeMethod::Keys),
        TypeMethod::Auto if policy == ClipboardPolicy::Keep => Err(unavailable(missing[0])),
        TypeMethod::Auto => Ok(TypeMethod::Paste),
        TypeMethod::Paste => Ok(TypeMethod::Paste),
        TypeMethod::Keys => match missing.first() {
            None => Ok(TypeMethod::Keys),
            Some(c) => Err(unavailable(*c)),
        },
    }
}

/// What to do after a session starts, so that the first typed characters are not lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmUp {
    /// Tap Shift, then wait. Measured on an isolated desktop: this is what works.
    ShiftTap,
    /// Send nothing. For a desktop that has a keyboard already, where a key press would
    /// reach the programs of the user.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldItem {
    Key(Key),
    Button(i32),
}

/// Keys and buttons that are down, in the order they went down.
#[derive(Debug, Default)]
struct Held(Vec<HeldItem>);

impl Held {
    fn down(&mut self, item: HeldItem) {
        if !self.0.contains(&item) {
            self.0.push(item);
        }
    }

    fn up(&mut self, item: HeldItem) {
        self.0.retain(|i| *i != item);
    }

    /// What to release, last pressed first.
    fn release_order(&self) -> Vec<HeldItem> {
        self.0.iter().rev().copied().collect()
    }
}

#[derive(Default)]
struct State {
    held: Held,
    clipboard: Option<Clipboard>,
}

/// Fires when the caller of an operation is gone.
///
/// Every step of an operation checks it, and every wait is a race against it, so an
/// operation notices within one step (a pointer move of 16 ms, a typed key of 10 ms). The
/// one exception is the wait for the application after the paste key: see
/// `Inner::wait_pasted`.
#[derive(Clone)]
struct Cancel(CancellationToken);

impl Cancel {
    fn check(&self) -> Result<()> {
        if self.0.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Sleeps, but ends with [`Error::Cancelled`] as soon as the signal fires.
    async fn sleep(&self, duration: Duration) -> Result<()> {
        tokio::select! {
            biased;
            () = self.0.cancelled() => Err(Error::Cancelled),
            () = sleep(duration) => Ok(()),
        }
    }

    /// Waits for `fut`, but gives up with [`Error::Cancelled`] when the signal fires first.
    async fn race<T>(&self, fut: impl Future<Output = T>) -> Result<T> {
        tokio::select! {
            biased;
            () = self.0.cancelled() => Err(Error::Cancelled),
            value = fut => Ok(value),
        }
    }
}

/// Pointer and keyboard input of one desktop.
///
/// Every operation runs in a task of its own, so the caller's future is only a handle.
/// When the caller drops it (a timeout, a request that the client cancelled), a guard
/// fires the operation's cancel signal:
///
/// - an operation that still waits for the state lock never starts;
/// - a running move, drag, scroll or typing stops at its next step, even in the middle
///   of a sleep, and then cleans up: held keys and buttons are released and a pasted
///   text's old clipboard is restored. The caller does not wait for that cleanup.
/// - a paste whose key is pressed already still waits for the application to read the
///   text, and only then restores the old clipboard. The application would paste the old
///   one otherwise.
///
/// A later operation queues behind the cleanup, so it never sees a key or button held.
/// [`Input::close`] cancels everything that runs, for the same reason. It waits for a
/// pressed paste as well, but not as long.
pub struct Input {
    inner: Arc<Inner>,
}

impl Input {
    pub fn new(session: MutterSession, shell: ShellClient, clipboard: ClipboardPolicy) -> Self {
        let inner = Inner {
            session,
            shell,
            clipboard,
            layouts: Mutex::new(HashMap::new()),
            state: AsyncMutex::new(State::default()),
            shutdown: CancellationToken::new(),
        };
        Self {
            inner: Arc::new(inner),
        }
    }

    pub fn session(&self) -> &MutterSession {
        &self.inner.session
    }

    pub fn shell(&self) -> &ShellClient {
        &self.inner.shell
    }

    /// Runs `op` in its own task. Dropping the returned future cancels the task's
    /// [`Cancel`], but lets the task finish its cleanup.
    async fn run<T, F, Fut>(&self, op: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Inner>, Cancel) -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let token = self.inner.shutdown.child_token();
        // Dropped with this future, or when the operation is done (then it is harmless).
        let _guard = token.clone().drop_guard();
        let task = tokio::spawn(op(self.inner.clone(), Cancel(token)));
        match task.await {
            Ok(result) => result,
            Err(e) => match e.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                // The runtime is shutting down.
                Err(_) => Err(Error::DesktopClosed),
            },
        }
    }

    /// Run once after the session starts, before any typing.
    pub async fn warm_up(&self, how: WarmUp) -> Result<()> {
        self.run(move |inner, cancel| async move { inner.warm_up(how, &cancel).await })
            .await
    }

    /// Moves the pointer to logical desktop pixels and returns where it ended up.
    pub async fn move_pointer(
        &self,
        x: f64,
        y: f64,
        duration: Option<Duration>,
    ) -> Result<(i32, i32)> {
        self.run(|inner, cancel| async move { inner.move_pointer(x, y, duration, &cancel).await })
            .await
    }

    pub async fn click(
        &self,
        x: f64,
        y: f64,
        button: Button,
        count: u32,
        modifiers: &[Modifier],
    ) -> Result<(i32, i32)> {
        let modifiers = modifiers.to_vec();
        self.run(|inner, cancel| async move {
            inner.click(x, y, button, count, &modifiers, &cancel).await
        })
        .await
    }

    pub async fn drag(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        button: Button,
        duration: Duration,
    ) -> Result<(i32, i32)> {
        self.run(
            |inner, cancel| async move { inner.drag(from, to, button, duration, &cancel).await },
        )
        .await
    }

    /// Scrolls, after moving the pointer to `at` if given.
    pub async fn scroll(&self, at: Option<(f64, f64)>, amount: Scroll) -> Result<(i32, i32)> {
        self.run(|inner, cancel| async move { inner.scroll(at, amount, &cancel).await })
            .await
    }

    /// Presses a key or chord such as `Return` or `ctrl+shift+s`.
    pub async fn press_key(&self, chord: &str) -> Result<()> {
        let chord = chord.to_owned();
        self.run(|inner, cancel| async move { inner.press_key(&chord, &cancel).await })
            .await
    }

    /// Types text and returns the method that was used.
    pub async fn type_text(&self, text: &str, options: TypeOptions) -> Result<TypeMethod> {
        let text = text.to_owned();
        self.run(|inner, cancel| async move { inner.type_text(&text, options, &cancel).await })
            .await
    }

    /// Releases every key and button that is still down.
    pub async fn release_all(&self) {
        // Not cancellable: it is the cleanup. It does not use the caller's signal.
        let inner = self.inner.clone();
        let _ = tokio::spawn(async move { inner.release_all().await }).await;
    }

    /// Stops what runs, releases everything and ends the session. A paste whose key is
    /// pressed gets [`PASTE_CLOSE_WAIT`] to reach the application first.
    pub async fn close(self) {
        self.inner.shutdown.cancel();
        self.release_all().await;
        self.inner.session.close().await;
    }
}

struct Inner {
    session: MutterSession,
    shell: ShellClient,
    clipboard: ClipboardPolicy,
    layouts: Mutex<HashMap<String, Arc<Layout>>>,
    /// One input operation at a time, so two callers never interleave keys.
    state: AsyncMutex<State>,
    /// Parent of every operation's cancel signal; fires when the input is closed.
    shutdown: CancellationToken,
}

impl Inner {
    /// Waits for the state lock. An operation that is cancelled while it waits never starts.
    async fn lock(&self, cancel: &Cancel) -> Result<MutexGuard<'_, State>> {
        let st = cancel.race(self.state.lock()).await?;
        cancel.check()?;
        Ok(st)
    }

    /// Run once after the session starts, before any typing.
    async fn warm_up(&self, how: WarmUp, cancel: &Cancel) -> Result<()> {
        let mut st = self.lock(cancel).await?;
        let result = async {
            match how {
                WarmUp::ShiftTap => {
                    let shift = Key::Keysym(Modifier::Shift.keysym());
                    self.send_events(&mut st, &press_events(&[], shift)).await?;
                }
                WarmUp::None => return Ok(()),
            }
            cancel.sleep(WARM_UP_DELAY).await
        }
        .await;
        self.finish(&mut st, result).await
    }

    /// Moves the pointer to logical desktop pixels and returns where it ended up.
    async fn move_pointer(
        &self,
        x: f64,
        y: f64,
        duration: Option<Duration>,
        cancel: &Cancel,
    ) -> Result<(i32, i32)> {
        let mut st = self.lock(cancel).await?;
        let result = self.move_to(x, y, duration, cancel).await;
        self.finish(&mut st, result).await
    }

    async fn click(
        &self,
        x: f64,
        y: f64,
        button: Button,
        count: u32,
        modifiers: &[Modifier],
        cancel: &Cancel,
    ) -> Result<(i32, i32)> {
        if count == 0 || count > 3 {
            return Err(Error::InvalidArgument("count must be 1, 2 or 3".into()));
        }
        let modifiers: Vec<Key> = modifiers.iter().map(|m| Key::Keysym(m.keysym())).collect();
        let mut st = self.lock(cancel).await?;
        let result = async {
            let at = self.move_to(x, y, None, cancel).await?;
            for &key in &modifiers {
                cancel.check()?;
                self.key_event(&mut st, KeyEvent { key, down: true })
                    .await?;
            }
            for i in 0..count {
                if i > 0 {
                    cancel.sleep(CLICK_HOLD).await?;
                }
                cancel.check()?;
                self.button_event(&mut st, button, true).await?;
                cancel.sleep(CLICK_HOLD).await?;
                self.button_event(&mut st, button, false).await?;
            }
            for &key in modifiers.iter().rev() {
                self.key_event(&mut st, KeyEvent { key, down: false })
                    .await?;
            }
            Ok(at)
        }
        .await;
        self.finish(&mut st, result).await
    }

    async fn drag(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        button: Button,
        duration: Duration,
        cancel: &Cancel,
    ) -> Result<(i32, i32)> {
        let mut st = self.lock(cancel).await?;
        let result = async {
            self.move_to(from.0, from.1, None, cancel).await?;
            cancel.check()?;
            self.button_event(&mut st, button, true).await?;
            let at = self.move_to(to.0, to.1, Some(duration), cancel).await?;
            cancel.sleep(CLICK_HOLD).await?;
            self.button_event(&mut st, button, false).await?;
            Ok(at)
        }
        .await;
        self.finish(&mut st, result).await
    }

    /// Scrolls, after moving the pointer to `at` if given.
    async fn scroll(
        &self,
        at: Option<(f64, f64)>,
        amount: Scroll,
        cancel: &Cancel,
    ) -> Result<(i32, i32)> {
        let mut st = self.lock(cancel).await?;
        let result = async {
            if let Some((x, y)) = at {
                self.move_to(x, y, None, cancel).await?;
            }
            cancel.check()?;
            match amount {
                Scroll::Steps { dx, dy } => {
                    if dy != 0 {
                        self.session.axis_discrete(0, dy).await?;
                    }
                    if dx != 0 {
                        self.session.axis_discrete(1, dx).await?;
                    }
                }
                Scroll::Pixels { dx, dy } => {
                    // Mutter drops the deltas of an event that carries the finish flag.
                    self.session.axis_smooth(dx, dy, AXIS_FINGER).await?;
                    self.session
                        .axis_smooth(0.0, 0.0, AXIS_FINGER | AXIS_FINISH)
                        .await?;
                }
            }
            self.shell.pointer().await
        }
        .await;
        self.finish(&mut st, result).await
    }

    /// Presses a key or chord such as `Return` or `ctrl+shift+s`.
    async fn press_key(&self, chord: &str, cancel: &Cancel) -> Result<()> {
        let chord = parse_chord(chord)?;
        let mut st = self.lock(cancel).await?;
        let result = self.press_chord(&mut st, &chord).await;
        self.finish(&mut st, result).await
    }

    /// Types text and returns the method that was used.
    async fn type_text(
        &self,
        text: &str,
        options: TypeOptions,
        cancel: &Cancel,
    ) -> Result<TypeMethod> {
        let mut st = self.lock(cancel).await?;
        let result = async {
            let layout = self.active_layout().await?;
            let method = choose_method_with(&layout, text, options.method, self.clipboard)?;
            match method {
                TypeMethod::Paste => self.paste(&mut st, text, options.terminal, cancel).await?,
                _ => self.type_keys(&mut st, &layout, text, cancel).await?,
            }
            Ok(method)
        }
        .await;
        self.finish(&mut st, result).await
    }

    /// Releases every key and button that is still down.
    async fn release_all(&self) {
        let mut st = self.state.lock().await;
        self.release_held(&mut st).await;
    }

    /// A failed or cancelled operation must not leave keys or buttons down.
    async fn finish<T>(&self, st: &mut State, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.release_held(st).await;
        }
        result
    }

    async fn release_held(&self, st: &mut State) {
        for item in st.held.release_order() {
            let _ = match item {
                HeldItem::Key(key) => self.send_key(KeyEvent { key, down: false }).await,
                HeldItem::Button(b) => self.session.button(b, false).await,
            };
        }
        st.held.0.clear();
    }

    async fn send_key(&self, event: KeyEvent) -> Result<()> {
        match event.key {
            Key::Keysym(sym) => self.session.key_keysym(sym, event.down).await,
            Key::Evdev(code) => self.session.key_evdev(code, event.down).await,
        }
    }

    async fn key_event(&self, st: &mut State, event: KeyEvent) -> Result<()> {
        // Recorded before sending: a press whose reply is lost may still have happened.
        if event.down {
            st.held.down(HeldItem::Key(event.key));
        }
        self.send_key(event).await?;
        if !event.down {
            st.held.up(HeldItem::Key(event.key));
        }
        Ok(())
    }

    async fn send_events(&self, st: &mut State, events: &[KeyEvent]) -> Result<()> {
        for &event in events {
            self.key_event(st, event).await?;
        }
        Ok(())
    }

    async fn button_event(&self, st: &mut State, button: Button, down: bool) -> Result<()> {
        if down {
            st.held.down(HeldItem::Button(button.evdev()));
        }
        self.session.button(button.evdev(), down).await?;
        if !down {
            st.held.up(HeldItem::Button(button.evdev()));
        }
        Ok(())
    }

    async fn layout(&self, id: &str) -> Result<Arc<Layout>> {
        if let Some(layout) = self.layouts.lock().expect("layout cache").get(id) {
            return Ok(layout.clone());
        }
        let layout = Arc::new(Layout::load(id)?);
        self.layouts
            .lock()
            .expect("layout cache")
            .insert(id.to_owned(), layout.clone());
        Ok(layout)
    }

    async fn active_layout(&self) -> Result<Arc<Layout>> {
        let id = self.shell.input_source().await?;
        self.layout(&id).await
    }

    async fn press_chord(&self, st: &mut State, chord: &Chord) -> Result<()> {
        let layout = self.active_layout().await?;
        let us = self.layout("us").await?;
        let (modifiers, key) = resolve(chord, &layout, &us)?;
        self.send_events(st, &press_events(&modifiers, key)).await
    }

    async fn type_keys(
        &self,
        st: &mut State,
        layout: &Layout,
        text: &str,
        cancel: &Cancel,
    ) -> Result<()> {
        for c in text.chars() {
            cancel.check()?;
            let keysym = layout
                .keysym_for_char(c)
                .ok_or_else(|| Error::KeyUnavailable {
                    key: format!("{c:?}"),
                    layout: layout.id().to_owned(),
                })?;
            self.send_events(st, &press_events(&[], Key::Keysym(keysym)))
                .await?;
            cancel.sleep(KEY_INTERVAL).await?;
        }
        Ok(())
    }

    async fn paste(
        &self,
        st: &mut State,
        text: &str,
        terminal: bool,
        cancel: &Cancel,
    ) -> Result<()> {
        if st.clipboard.is_none() {
            st.clipboard = Some(Clipboard::enable(&self.session).await?);
        }
        let chord = parse_chord(if terminal { "ctrl+shift+v" } else { "ctrl+v" })?;
        let mut clipboard = st.clipboard.take().expect("just enabled");
        let outcome = async {
            cancel.check()?;
            let mut old = clipboard.save(&self.session, self.clipboard).await?;
            // From here on the clipboard is ours, so the old text must go back.
            let mut offered = clipboard.offer(&self.session, text).await?;
            let mut pressed = false;
            let pasted = async {
                // Mutter's clipboard manager asks for the text as soon as it is offered.
                // That is not the application, so wait for it, and count the requests
                // that come after the key.
                let mut since = cancel.race(clipboard.settle(offered)).await?;
                // A copy that was made just before the paste can reach Mutter after our
                // offer. It is the clipboard to put back then, and we offer again.
                for _ in 0..PASTE_REOFFERS {
                    if clipboard.is_ours()? {
                        break;
                    }
                    old = clipboard.save(&self.session, self.clipboard).await?;
                    offered = clipboard.offer(&self.session, text).await?;
                    since = cancel.race(clipboard.settle(offered)).await?;
                }
                cancel.check()?;
                pressed = true;
                self.press_chord(st, &chord).await?;
                self.wait_pasted(&mut clipboard, since).await
            }
            .await;
            if pressed {
                // Not cancellable, like the wait before it. Replacing the selection before
                // the application has inserted the text makes GTK drop the paste.
                sleep(PASTE_SETTLE).await;
            }
            let restored = clipboard.restore(&self.session, old).await;
            pasted.and(restored)
        }
        .await;
        st.clipboard = Some(clipboard);
        outcome
    }

    /// Waits until the application has read the pasted text. Does not listen to the
    /// caller's cancel: the key is out, so the application will paste whatever the
    /// clipboard holds when it reads it. The wait is never longer than for a paste that
    /// nobody cancels.
    async fn wait_pasted(&self, clipboard: &mut Clipboard, since: u64) -> Result<()> {
        let closing = async {
            self.shutdown.cancelled().await;
            sleep(PASTE_CLOSE_WAIT).await;
        };
        tokio::select! {
            biased;
            served = clipboard.wait_served(since, PASTE_TIMEOUT) => served,
            // Mutter ended the session, so no request can come any more.
            () = self.session.wait_closed() => Err(Error::DesktopClosed),
            () = closing => Err(Error::Cancelled),
        }
    }

    fn stream_at(&self, x: f64, y: f64) -> Result<&MonitorStream> {
        let streams = self.session.monitors();
        let monitors: Vec<_> = streams.iter().map(|s| s.monitor.clone()).collect();
        let found = monitor_at(&monitors, x, y).ok_or(Error::OutOfBounds { x, y })?;
        Ok(streams
            .iter()
            .find(|s| s.monitor.connector == found.connector)
            .expect("monitor came from this list"))
    }

    async fn send_motion(&self, x: f64, y: f64) -> Result<()> {
        let stream = self.stream_at(x, y)?;
        let m = &stream.monitor;
        let (sx, sy) = m.to_stream(pointer::nudge(x), pointer::nudge(y));
        // Stay inside the stream: the edge pixel is the last one, not the first outside.
        let max_x = f64::from(m.width) * m.stream_scale - 1e-6;
        let max_y = f64::from(m.height) * m.stream_scale - 1e-6;
        self.session
            .motion_absolute(stream, sx.min(max_x), sy.min(max_y))
            .await
    }

    /// Moves, then checks where the pointer really is, with one retry.
    async fn move_to(
        &self,
        x: f64,
        y: f64,
        duration: Option<Duration>,
        cancel: &Cancel,
    ) -> Result<(i32, i32)> {
        self.stream_at(x, y)?;
        let (points, pause) = match duration {
            Some(d) if !d.is_zero() => {
                let (px, py) = self.shell.pointer().await?;
                pointer::path((f64::from(px), f64::from(py)), (x, y), duration)
            }
            _ => pointer::path((x, y), (x, y), None),
        };
        let last = points.len() - 1;
        for (i, &(px, py)) in points.iter().enumerate() {
            cancel.check()?;
            // A path between monitors can cross a gap; only the target must be on a monitor.
            if i == last || self.stream_at(px, py).is_ok() {
                self.send_motion(px, py).await?;
            }
            if i != last {
                cancel.sleep(pause).await?;
            }
        }

        let expected = pointer::expected_pixel(x, y);
        if self.pointer_reaches(expected, cancel).await?.is_none() {
            self.send_motion(x, y).await?;
            if self.pointer_reaches(expected, cancel).await?.is_none() {
                let actual = self.shell.pointer().await?;
                return Err(Error::PointerMismatch {
                    expected_x: expected.0,
                    expected_y: expected.1,
                    actual_x: actual.0,
                    actual_y: actual.1,
                });
            }
        }
        // Measured: when a move enters a window, the window drops the next button press
        // unless one more motion event follows the one that entered it. It has to come
        // after the first has been handled, or Mutter merges the two.
        cancel.check()?;
        self.shell.wait_frame().await?;
        self.send_motion(x, y).await?;
        self.shell.wait_frame().await?;
        Ok(expected)
    }

    /// Mutter handles motion on another thread, so the Shell may need a moment to show it.
    async fn pointer_reaches(
        &self,
        expected: (i32, i32),
        cancel: &Cancel,
    ) -> Result<Option<(i32, i32)>> {
        let deadline = Instant::now() + POINTER_READBACK;
        loop {
            let at = self.shell.pointer().await?;
            if at == expected {
                return Ok(Some(at));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            cancel.sleep(POINTER_POLL).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_items_release_in_reverse_order() {
        let ctrl = HeldItem::Key(Key::Keysym(1));
        let shift = HeldItem::Key(Key::Keysym(2));
        let button = HeldItem::Button(0x110);
        let mut held = Held::default();
        held.down(ctrl);
        held.down(shift);
        held.down(button);
        held.down(ctrl);
        assert_eq!(held.release_order(), [button, shift, ctrl]);
        held.up(shift);
        assert_eq!(held.release_order(), [button, ctrl]);
        held.up(HeldItem::Button(1));
        assert_eq!(held.release_order().len(), 2);
    }

    #[test]
    fn auto_types_keys_only_when_the_layout_has_every_character() {
        let us = Layout::load("us").unwrap();
        let rs = Layout::load("rs").unwrap();
        let latin = Layout::load("rs+latin").unwrap();
        let auto = TypeMethod::Auto;
        assert_eq!(
            choose_method(&us, "Hello, world 123\n", auto).unwrap(),
            TypeMethod::Keys
        );
        assert_eq!(
            choose_method(&us, "Hello čćž 日本 🙂", auto).unwrap(),
            TypeMethod::Paste
        );
        assert_eq!(
            choose_method(&rs, "Здраво", auto).unwrap(),
            TypeMethod::Keys
        );
        assert_eq!(
            choose_method(&rs, "Hello", auto).unwrap(),
            TypeMethod::Paste
        );
        assert_eq!(
            choose_method(&latin, "Čačak", auto).unwrap(),
            TypeMethod::Keys
        );
        assert_eq!(choose_method(&us, "", auto).unwrap(), TypeMethod::Keys);
    }

    #[test]
    fn explicit_methods_are_respected_and_keys_fail_loudly() {
        let us = Layout::load("us").unwrap();
        assert_eq!(
            choose_method(&us, "abc", TypeMethod::Paste).unwrap(),
            TypeMethod::Paste
        );
        assert_eq!(
            choose_method(&us, "abc", TypeMethod::Keys).unwrap(),
            TypeMethod::Keys
        );
        let e = choose_method(&us, "abč", TypeMethod::Keys).unwrap_err();
        assert_eq!(e.code(), "key_unavailable");
        assert!(e.to_string().contains('č'));
    }
}
