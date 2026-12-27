//! The programs a desktop started for the agent: their pids, their end and their log files.
//! An isolated and a live desktop keep them the same way; only how they are started differs.

use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use super::AppState;

/// A program that was started by [`Procs::add`].
struct App {
    pid: u32,
    child: Child,
    /// Set once the program has ended. Kept, so its end can still be reported.
    exit: Option<ExitStatus>,
}

#[derive(Default)]
pub(super) struct Procs {
    apps: Mutex<Vec<App>>,
    count: AtomicU32,
}

impl Procs {
    /// The log file for the next program, in `dir`.
    pub(super) fn next_log(&self, dir: &Path) -> PathBuf {
        let n = self.count.fetch_add(1, Ordering::SeqCst);
        dir.join(format!("app-{n}.log"))
    }

    /// Keeps a program that was started, and returns its pid. Programs that have ended are
    /// collected on the way, so they do not stay zombies in a long session.
    pub(super) fn add(&self, child: Child) -> u32 {
        let pid = child.id();
        let mut apps = self.apps.lock().expect("apps lock");
        for app in apps.iter_mut().filter(|a| a.exit.is_none()) {
            app.exit = app.child.try_wait().ok().flatten();
        }
        apps.push(App {
            pid,
            child,
            exit: None,
        });
        pid
    }

    /// Whether a program started with [`Self::add`] still runs.
    pub(super) fn state(&self, pid: u32) -> Option<AppState> {
        let mut apps = self.apps.lock().expect("apps lock");
        let app = apps.iter_mut().find(|a| a.pid == pid)?;
        if app.exit.is_none() {
            app.exit = app.child.try_wait().ok().flatten();
        }
        Some(match app.exit {
            None => AppState::Running,
            Some(status) => AppState::Exited {
                code: status.code(),
            },
        })
    }

    /// The processes, to wait for them when the desktop ends.
    pub(super) fn children_mut(&mut self) -> impl Iterator<Item = &mut Child> {
        self.apps
            .get_mut()
            .expect("apps lock")
            .iter_mut()
            .map(|a| &mut a.child)
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::*;

    fn run(program: &str, args: &[&str]) -> Child {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn logs_are_numbered_per_desktop() {
        let procs = Procs::default();
        let dir = Path::new("/logs");
        assert_eq!(procs.next_log(dir), Path::new("/logs/app-0.log"));
        assert_eq!(procs.next_log(dir), Path::new("/logs/app-1.log"));
    }

    #[test]
    fn the_end_of_a_program_is_reported_and_kept() {
        let procs = Procs::default();
        let pid = procs.add(run("/bin/sh", &["-c", "exit 3"]));
        let deadline = Instant::now() + Duration::from_secs(10);
        while procs.state(pid) == Some(AppState::Running) {
            assert!(Instant::now() < deadline, "the program never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(procs.state(pid), Some(AppState::Exited { code: Some(3) }));
        // Asked again, it still says so.
        assert_eq!(procs.state(pid), Some(AppState::Exited { code: Some(3) }));
        assert_eq!(procs.state(pid + 1_000_000), None);
    }
}
