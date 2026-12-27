//! The desktops a server has open, by id.
//!
//! The MCP connection is not a session, so every call names its desktop by a random id.
//! This is where the ids live. Calls on one desktop run side by side (a screenshot while a
//! drag runs); closing waits for them, after telling them to stop.

use std::collections::HashMap;
use std::future::Future;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedRwLockReadGuard, RwLock};
use tokio_util::sync::CancellationToken;

use super::{CloseReport, Desktop, DesktopOptions, LiveTarget};
use crate::error::{Error, Result};
use crate::mutter::Monitor;

/// What the registry needs to know about a desktop. A trait so that the registry logic is
/// tested without starting a Shell.
pub trait Closable: Send + Sync + 'static {
    /// What closing tells the caller.
    type Report: Send + 'static;

    /// Whether the desktop has ended by itself, for example because its Shell died.
    fn is_closed(&self) -> bool;

    fn close(self) -> impl Future<Output = Self::Report> + Send;

    /// Resolves when the desktop ends by itself. A desktop that cannot tell never resolves.
    fn wait_closed(&self) -> impl Future<Output = ()> + Send {
        std::future::pending()
    }

    /// The error for a call on a desktop that has ended.
    fn closed_error(&self) -> impl Future<Output = Error> + Send {
        async { Error::DesktopClosed }
    }

    /// Tells more about a failure that happened on a desktop that is still open. A live
    /// desktop tells that the screen is locked, when that is why Mutter refused.
    fn explain(&self, error: Error) -> impl Future<Output = Error> + Send {
        async { error }
    }
}

impl Closable for Desktop {
    type Report = CloseReport;

    fn is_closed(&self) -> bool {
        Desktop::is_closed(self)
    }

    fn close(self) -> impl Future<Output = CloseReport> + Send {
        Desktop::close(self)
    }

    fn wait_closed(&self) -> impl Future<Output = ()> + Send {
        Desktop::wait_closed(self)
    }

    fn closed_error(&self) -> impl Future<Output = Error> + Send {
        Desktop::closed_error(self)
    }

    fn explain(&self, error: Error) -> impl Future<Output = Error> + Send {
        Desktop::explain(self, error)
    }
}

/// Whether live desktops may be opened, and where they are.
#[derive(Debug, Clone, Default)]
pub enum LivePolicy {
    /// The server was started without `--allow-live`.
    #[default]
    Forbidden,
    /// Allowed, in the session this process runs in.
    FromEnvironment,
    /// Allowed, in the session at this target. For tests, which start a Shell of their
    /// own.
    Fixed(LiveTarget),
}

impl LivePolicy {
    pub fn is_allowed(&self) -> bool {
        !matches!(self, Self::Forbidden)
    }

    /// The target, or `live_not_allowed`.
    pub fn target(&self) -> Result<LiveTarget> {
        match self {
            Self::Forbidden => Err(Error::LiveNotAllowed),
            Self::FromEnvironment => LiveTarget::from_env(),
            Self::Fixed(target) => Ok(target.clone()),
        }
    }
}

struct Entry<D> {
    /// `None` once taken for closing. Calls hold the read lock while they run.
    desktop: Arc<RwLock<Option<D>>>,
    /// Fires when the desktop is being closed, so running calls stop.
    closing: CancellationToken,
}

/// The open desktops of one server.
pub struct Registry<D: Closable = Desktop> {
    entries: Mutex<HashMap<String, Arc<Entry<D>>>>,
    live: LivePolicy,
}

impl<D: Closable> Default for Registry<D> {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            live: LivePolicy::default(),
        }
    }
}

/// A desktop in use by one call. While it exists, the desktop cannot finish closing.
pub struct Lease<D: Closable = Desktop> {
    guard: OwnedRwLockReadGuard<Option<D>>,
    closing: CancellationToken,
}

impl<D: Closable> Deref for Lease<D> {
    type Target = D;

    fn deref(&self) -> &D {
        self.guard
            .as_ref()
            .expect("a lease is only made for an open desktop")
    }
}

impl<D: Closable> Lease<D> {
    /// Resolves when the desktop ends by itself, with the error that tells why, or with
    /// `None` when somebody closes it on purpose. A run that waits (a `sleep` step) learns
    /// of the end through this, and not only at its next step.
    pub async fn ended(&self) -> Option<Error> {
        tokio::select! {
            () = self.closing.cancelled() => None,
            () = self.wait_closed() => Some(self.closed_error().await),
        }
    }

    /// Runs a call on the desktop. It ends with [`Error::DesktopClosed`] when the desktop
    /// is already dead, dies while the call runs, or is closed by someone else. A failure
    /// on a desktop that has died is blamed on that, not on the symptom.
    pub async fn run<T>(&self, call: impl Future<Output = Result<T>>) -> Result<T> {
        if self.is_closed() {
            return Err(self.closed_error().await);
        }
        let result = tokio::select! {
            biased;
            () = self.closing.cancelled() => return Err(Error::DesktopClosed),
            // The end of the desktop stops the call at once, instead of letting it run
            // into its own timeout.
            () = self.wait_closed() => return Err(self.closed_error().await),
            result = call => result,
        };
        match result {
            Err(_) if self.is_closed() => Err(self.closed_error().await),
            Err(e) => Err(self.explain(e).await),
            ok => ok,
        }
    }
}

impl<D: Closable> Registry<D> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets whether live desktops may be opened. They are refused by default.
    #[must_use]
    pub fn with_live(mut self, live: LivePolicy) -> Self {
        self.live = live;
        self
    }

    pub fn live_policy(&self) -> &LivePolicy {
        &self.live
    }

    /// Keeps `desktop` under a new random id.
    pub fn insert(&self, desktop: D) -> Result<String> {
        let mut entries = self.entries.lock().expect("registry lock");
        let id = loop {
            let id = format!("d-{}", super::random_id()?);
            if !entries.contains_key(&id) {
                break id;
            }
        };
        entries.insert(
            id.clone(),
            Arc::new(Entry {
                desktop: Arc::new(RwLock::new(Some(desktop))),
                closing: CancellationToken::new(),
            }),
        );
        Ok(id)
    }

    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self
            .entries
            .lock()
            .expect("registry lock")
            .keys()
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    /// Takes the desktop for one call.
    pub async fn lease(&self, id: &str) -> Result<Lease<D>> {
        let entry = self
            .entries
            .lock()
            .expect("registry lock")
            .get(id)
            .cloned()
            .ok_or_else(|| Error::UnknownDesktop(id.to_owned()))?;
        let guard = entry.desktop.clone().read_owned().await;
        if guard.is_none() {
            // Closed while we waited for the lock.
            return Err(Error::UnknownDesktop(id.to_owned()));
        }
        Ok(Lease {
            guard,
            closing: entry.closing.clone(),
        })
    }

    /// Closes a desktop, also one that has died. Running calls on it are stopped first.
    /// The id is unknown from now on, and the slot is free when this returns.
    ///
    /// The close itself runs in a task of its own: a caller that gives up halfway must not
    /// leave processes behind.
    pub async fn close(&self, id: &str) -> Result<D::Report> {
        let entry = self
            .entries
            .lock()
            .expect("registry lock")
            .remove(id)
            .ok_or_else(|| Error::UnknownDesktop(id.to_owned()))?;
        Self::close_entry(entry)
            .await
            .ok_or_else(|| Error::UnknownDesktop(id.to_owned()))
    }

    /// Closes every desktop, all at once.
    pub async fn close_all(&self) -> Vec<(String, D::Report)> {
        let all: Vec<_> = self
            .entries
            .lock()
            .expect("registry lock")
            .drain()
            .collect();
        let closing = all.into_iter().map(|(id, entry)| async move {
            Self::close_entry(entry).await.map(|report| (id, report))
        });
        futures_util::future::join_all(closing)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    async fn close_entry(entry: Arc<Entry<D>>) -> Option<D::Report> {
        entry.closing.cancel();
        let task = tokio::spawn(async move {
            // Waits for the calls that run, which stop because of `closing`.
            let desktop = entry.desktop.write().await.take()?;
            Some(desktop.close().await)
        });
        task.await.ok().flatten()
    }
}

impl Registry<Desktop> {
    /// Starts an isolated desktop and registers it. If the future is dropped while the
    /// desktop starts, the half-started desktop is cleaned up by its destructor.
    /// `cancelled` is checked once more at the end: a desktop nobody will hear about is
    /// closed again instead of being kept.
    pub async fn open(
        &self,
        options: DesktopOptions,
        cancelled: &CancellationToken,
    ) -> Result<Opened> {
        let desktop = Desktop::open_isolated(options).await?;
        self.register(desktop, cancelled).await
    }

    /// Attaches to the live desktop, if the server allows it, and registers it.
    pub async fn open_live(&self, cancelled: &CancellationToken) -> Result<Opened> {
        let desktop = Desktop::open_live(self.live.target()?).await?;
        self.register(desktop, cancelled).await
    }

    async fn register(&self, desktop: Desktop, cancelled: &CancellationToken) -> Result<Opened> {
        if cancelled.is_cancelled() {
            desktop.close().await;
            return Err(Error::Cancelled);
        }
        let mut warnings = Vec::new();
        if desktop.is_live() && desktop.ensure_accessibility().await.is_err() {
            warnings.push(
                "Accessibility is off in this session, so ui_find and the tools that use it fail with accessibility_off. Screenshots, pointer and keyboard work. Turn accessibility on yourself if you want elements (this server never changes it).".to_owned(),
            );
        }
        let opened = Opened {
            monitors: desktop
                .monitors()
                .iter()
                .map(|s| s.monitor.clone())
                .collect(),
            log_dir: desktop.log_dir(),
            live: desktop.is_live(),
            warnings,
            id: String::new(),
        };
        let id = self.insert(desktop)?;
        Ok(Opened { id, ..opened })
    }
}

/// What a caller learns when a desktop is open.
#[derive(Debug, Clone)]
pub struct Opened {
    pub id: String,
    pub monitors: Vec<Monitor>,
    pub log_dir: std::path::PathBuf,
    /// Whether this is the desktop of the user.
    pub live: bool,
    /// Things the caller should know about, for example that accessibility is off.
    pub warnings: Vec<String>,
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[derive(Default)]
    struct Fake {
        dead: Arc<AtomicBool>,
        closed: Arc<AtomicUsize>,
    }

    impl Closable for Fake {
        type Report = &'static str;

        fn is_closed(&self) -> bool {
            self.dead.load(Ordering::SeqCst)
        }

        async fn close(self) -> &'static str {
            self.closed.fetch_add(1, Ordering::SeqCst);
            "closed"
        }
    }

    #[tokio::test]
    async fn ids_are_random_and_unknown_ids_are_refused() {
        let registry = Registry::<Fake>::new();
        let a = registry.insert(Fake::default()).unwrap();
        let b = registry.insert(Fake::default()).unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with("d-") && a.len() == 18, "{a}");
        let mut expected = vec![a.clone(), b];
        expected.sort();
        assert_eq!(registry.ids(), expected);

        let e = registry.lease("d-nope").await.err().unwrap();
        assert_eq!(e.code(), "unknown_desktop");
        assert!(e.to_string().contains("d-nope"));
        assert!(registry.lease(&a).await.is_ok());
        assert_eq!(
            registry.close("d-nope").await.unwrap_err().code(),
            "unknown_desktop"
        );
    }

    #[tokio::test]
    async fn closing_forgets_the_id_and_a_second_close_fails() {
        let registry = Registry::<Fake>::new();
        let fake = Fake::default();
        let closed = fake.closed.clone();
        let id = registry.insert(fake).unwrap();
        assert_eq!(registry.close(&id).await.unwrap(), "closed");
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert!(registry.ids().is_empty());
        assert_eq!(
            registry.lease(&id).await.err().unwrap().code(),
            "unknown_desktop"
        );
        assert_eq!(
            registry.close(&id).await.unwrap_err().code(),
            "unknown_desktop"
        );
    }

    #[tokio::test]
    async fn a_dead_desktop_says_so_and_can_still_be_closed() {
        let registry = Registry::<Fake>::new();
        let fake = Fake::default();
        fake.dead.store(true, Ordering::SeqCst);
        let closed = fake.closed.clone();
        let id = registry.insert(fake).unwrap();

        let lease = registry.lease(&id).await.unwrap();
        let e = lease.run(async { Ok(()) }).await.unwrap_err();
        assert_eq!(e.code(), "desktop_closed");
        drop(lease);
        assert_eq!(registry.close(&id).await.unwrap(), "closed");
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failure_on_a_desktop_that_just_died_is_reported_as_closed() {
        let registry = Registry::<Fake>::new();
        let fake = Fake::default();
        let dead = fake.dead.clone();
        let id = registry.insert(fake).unwrap();
        let lease = registry.lease(&id).await.unwrap();

        // A failing call on a healthy desktop keeps its own error.
        let e = lease
            .run(async { Err::<(), _>(Error::WindowNotFound(3)) })
            .await
            .unwrap_err();
        assert_eq!(e.code(), "window_not_found");

        // The Shell dies while the call runs; the call fails with some D-Bus error.
        let e = lease
            .run(async {
                dead.store(true, Ordering::SeqCst);
                Err::<(), _>(Error::Extension("the name has no owner".into()))
            })
            .await
            .unwrap_err();
        assert_eq!(e.code(), "desktop_closed");
    }

    #[tokio::test]
    async fn calls_run_side_by_side_on_one_desktop() {
        let registry = Registry::<Fake>::new();
        let id = registry.insert(Fake::default()).unwrap();
        let (first, second) = (
            registry.lease(&id).await.unwrap(),
            registry.lease(&id).await.unwrap(),
        );
        let (a, b) = tokio::join!(first.run(async { Ok(1) }), second.run(async { Ok(2) }));
        assert_eq!((a.unwrap(), b.unwrap()), (1, 2));
    }

    #[tokio::test]
    async fn closing_stops_running_calls_and_waits_for_them() {
        let registry = Arc::new(Registry::<Fake>::new());
        let fake = Fake::default();
        let closed = fake.closed.clone();
        let id = registry.insert(fake).unwrap();

        let lease = registry.lease(&id).await.unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let call = tokio::spawn(async move {
            let result = lease
                .run(async {
                    let _ = started_tx.send(());
                    // A call that would take an hour.
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    Ok(())
                })
                .await;
            // The lease is released only when the call has ended.
            drop(lease);
            result
        });
        started_rx.await.unwrap();

        assert_eq!(registry.close(&id).await.unwrap(), "closed");
        assert_eq!(call.await.unwrap().unwrap_err().code(), "desktop_closed");
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_call_that_asks_while_the_desktop_closes_is_refused() {
        let registry = Arc::new(Registry::<Fake>::new());
        let id = registry.insert(Fake::default()).unwrap();
        let lease = registry.lease(&id).await.unwrap();

        let closing = {
            let (registry, id) = (registry.clone(), id.clone());
            tokio::spawn(async move { registry.close(&id).await })
        };
        // The close has removed the id and waits for our lease.
        tokio::time::timeout(Duration::from_secs(10), async {
            while registry.lease(&id).await.is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(lease.run(async { Ok(()) }).await.is_err());
        drop(lease);
        assert_eq!(closing.await.unwrap().unwrap(), "closed");
    }

    #[tokio::test]
    async fn close_all_closes_everything_at_once() {
        let registry = Registry::<Fake>::new();
        let counter = Arc::new(AtomicUsize::new(0));
        let ids: Vec<_> = (0..3)
            .map(|_| {
                registry
                    .insert(Fake {
                        closed: counter.clone(),
                        ..Default::default()
                    })
                    .unwrap()
            })
            .collect();
        let mut reports = registry.close_all().await;
        reports.sort();
        let mut expected: Vec<_> = ids.into_iter().map(|id| (id, "closed")).collect();
        expected.sort();
        assert_eq!(reports, expected);
        assert_eq!(counter.load(Ordering::SeqCst), 3);
        assert!(registry.ids().is_empty());
        assert!(registry.close_all().await.is_empty());
    }
}
