//! A tiny process that cleans up an isolated desktop when its owner dies without
//! cleaning up itself, even by SIGKILL.
//!
//! The watchdog runs in its own session and holds the read end of a pipe whose write end
//! only we have. When the write end closes (we closed it, or we died), it kills what is
//! left, unmounts FUSE mounts and removes the directories. `PR_SET_PDEATHSIG` is not used
//! because it follows the thread that spawned the child, which breaks under tokio.

use std::io::{self, PipeWriter, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const SCRIPT: &str = include_str!("watchdog.sh");
/// The name of the file that marks a directory as created by us. Its content is its path.
pub const MARKER: &str = ".gdm-owned";
const FINISH_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Watchdog {
    child: Child,
    pipe: Option<PipeWriter>,
}

impl Watchdog {
    /// Both directories must exist and have their marker file already.
    pub fn spawn(runtime: &Path, base: &Path) -> io::Result<Self> {
        let (reader, writer) = io::pipe()?;
        let child = Command::new("setsid")
            .args(["sh", "-c", SCRIPT, "watchdog", "run"])
            .arg(runtime)
            .arg(base)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::from(reader))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            child,
            pipe: Some(writer),
        })
    }

    /// Tells the watchdog which process group the desktop runs in.
    pub fn set_leader(&mut self, pid: i32) -> io::Result<()> {
        match &mut self.pipe {
            Some(pipe) => writeln!(pipe, "leader {pid}"),
            None => Ok(()),
        }
    }

    /// Lets the watchdog clean up now and waits until it is done.
    pub fn finish(&mut self) -> io::Result<()> {
        self.pipe = None;
        let deadline = Instant::now() + FINISH_TIMEOUT;
        loop {
            if self.child.try_wait()?.is_some() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the cleanup helper did not finish",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        // Dropping the pipe is enough to make it clean up; just do not leave a zombie.
        if self.pipe.is_some() {
            let _ = self.finish();
        }
    }
}

/// True if the watchdog would remove `dir`. Used to test the guard itself.
#[cfg(test)]
pub fn is_owned_dir(dir: &Path) -> bool {
    Command::new("sh")
        .args(["-c", SCRIPT, "watchdog", "check"])
        .arg(dir)
        .stdin(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Creates a directory the watchdog accepts: mode 0700 and the marker file.
pub fn create_owned_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    std::fs::write(dir.join(MARKER), dir.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn accepts_a_directory_made_by_create_owned_dir() {
        let t = tmp();
        let d = t.path().join("gdm-abc123");
        create_owned_dir(&d).unwrap();
        assert!(is_owned_dir(&d));
    }

    #[test]
    fn refuses_a_directory_without_the_marker() {
        let t = tmp();
        let d = t.path().join("gdm-abc123");
        fs::create_dir(&d).unwrap();
        assert!(!is_owned_dir(&d));
    }

    #[test]
    fn refuses_a_marker_copied_from_another_directory() {
        let t = tmp();
        let a = t.path().join("gdm-aaaa");
        let b = t.path().join("gdm-bbbb");
        create_owned_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::copy(a.join(MARKER), b.join(MARKER)).unwrap();
        assert!(!is_owned_dir(&b));
    }

    #[test]
    fn refuses_names_without_the_prefix() {
        let t = tmp();
        let d = t.path().join("important");
        create_owned_dir(&d).unwrap();
        assert!(!is_owned_dir(&d));
    }

    #[test]
    fn refuses_symlinks_and_dotdot_and_relative_paths() {
        let t = tmp();
        let real = t.path().join("gdm-real");
        create_owned_dir(&real).unwrap();
        let link = t.path().join("gdm-link");
        symlink(&real, &link).unwrap();
        assert!(!is_owned_dir(&link));
        assert!(!is_owned_dir(&t.path().join("gdm-real/../gdm-real")));
        assert!(!is_owned_dir(Path::new("gdm-real")));
    }

    #[test]
    fn refuses_roots_home_and_empty_paths() {
        for path in ["/", "/home", "/tmp", "", "/tmp/gdm-", "/tmp/gdm"] {
            assert!(!is_owned_dir(Path::new(path)), "{path:?}");
        }
        if let Some(home) = std::env::var_os("HOME") {
            assert!(!is_owned_dir(Path::new(&home)));
        }
    }

    #[test]
    fn refuses_paths_with_odd_characters() {
        let t = tmp();
        let d = t.path().join("gdm-sp ace");
        create_owned_dir(&d).unwrap();
        assert!(!is_owned_dir(&d));
    }

    #[test]
    fn run_mode_refuses_directories_that_are_not_ours() {
        let t = tmp();
        let a = t.path().join("gdm-a");
        let b = t.path().join("gdm-b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let status = Command::new("sh")
            .args(["-c", SCRIPT, "watchdog", "run"])
            .arg(&a)
            .arg(&b)
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(2));
        assert!(a.exists() && b.exists(), "nothing may be removed");
    }

    #[test]
    fn removes_both_directories_when_the_pipe_closes() {
        let t = tmp();
        let rt = t.path().join("gdm-rt");
        let base = t.path().join("gdm-base");
        create_owned_dir(&rt).unwrap();
        create_owned_dir(&base).unwrap();
        fs::write(base.join("file"), "x").unwrap();
        let mut dog = Watchdog::spawn(&rt, &base).unwrap();
        assert!(rt.exists(), "it waits for the pipe to close");
        dog.finish().unwrap();
        assert!(!rt.exists() && !base.exists());
    }
}
