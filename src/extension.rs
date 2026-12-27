//! `gnome-desktop-mcp extension install|uninstall|status`: puts the helper extension in the
//! session of the user, for live mode. An isolated desktop does not need this: it loads the
//! extension from a private folder.
//!
//! What this code may touch: the folder `gnome-shell/extensions/<uuid>` under the data folder
//! of the user, and the enabled state of our own uuid in the Shell (through the D-Bus
//! interface of the Shell, which does what the Extensions app does). It never writes
//! settings itself, never touches another extension, and refuses a folder of our name that
//! is not ours.
//!
//! The Shell on Wayland reads the list of extensions only when it starts. So a new
//! installation takes effect after the next log out and log in. The report says so.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zbus::OwnedVariant;
use zbus::proxy;

use crate::error::{Error, Result};
use crate::shell::{EXTENSION_JS, EXTENSION_METADATA, EXTENSION_UUID};

const TIMEOUT: Duration = Duration::from_secs(5);

/// The two files of the extension, as they are in this program.
const FILES: [(&str, &str); 2] = [
    ("extension.js", EXTENSION_JS),
    ("metadata.json", EXTENSION_METADATA),
];

#[derive(Deserialize)]
struct Metadata {
    uuid: Option<String>,
    version: Option<serde_json::Value>,
}

impl Metadata {
    fn read(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }

    /// `version` is a whole number in the file. A different form counts as no version.
    fn version(&self) -> Option<u64> {
        self.version.as_ref()?.as_u64()
    }
}

/// The version of the extension inside this program.
pub fn embedded_version() -> u64 {
    Metadata::read(EXTENSION_METADATA)
        .and_then(|m| m.version())
        .expect("the embedded metadata.json has a version")
}

/// What is in the folder where our extension belongs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Installed {
    Missing,
    /// Our extension. `version` is `None` if the metadata has none.
    Ours {
        version: Option<u64>,
        /// Both files are the same as the files in this program.
        current: bool,
    },
    /// Something else is where our extension belongs. It is never changed.
    Foreign {
        reason: String,
    },
}

/// Looks at `dir` without changing anything.
pub fn inspect(dir: &Path) -> Installed {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Installed::Missing;
    };
    if meta.file_type().is_symlink() {
        return Installed::Foreign {
            reason: format!("{} is a symbolic link", dir.display()),
        };
    }
    if !meta.is_dir() {
        return Installed::Foreign {
            reason: format!("{} is not a folder", dir.display()),
        };
    }
    let read = |name: &str| fs::read_to_string(dir.join(name)).ok();
    judge(
        read("metadata.json").as_deref(),
        read("extension.js").as_deref(),
        &dir.display().to_string(),
    )
}

/// Decides what a folder holds from the text of its two files. Pure, so `doctor` can use
/// it with files that a probe read.
pub fn judge(metadata: Option<&str>, js: Option<&str>, place: &str) -> Installed {
    match metadata.and_then(Metadata::read) {
        Some(m) if m.uuid.as_deref() == Some(EXTENSION_UUID) => Installed::Ours {
            version: m.version(),
            current: metadata == Some(EXTENSION_METADATA) && js == Some(EXTENSION_JS),
        },
        _ => Installed::Foreign {
            reason: format!(
                "{place} exists, but its metadata.json does not say that it is {EXTENSION_UUID}"
            ),
        },
    }
}

/// Where the extension of a user is installed: `$XDG_DATA_HOME` or `$HOME/.local/share`,
/// then `gnome-shell/extensions/<uuid>`. The folders must be absolute paths.
pub fn install_dir(data_home: Option<&str>, home: Option<&str>) -> Result<PathBuf> {
    let base = match (
        data_home.filter(|d| !d.is_empty()),
        home.filter(|h| !h.is_empty()),
    ) {
        (Some(data), _) => PathBuf::from(data),
        (None, Some(home)) => Path::new(home).join(".local/share"),
        (None, None) => {
            return Err(Error::InvalidArgument(
                "neither XDG_DATA_HOME nor HOME is set, so there is no place for the extension"
                    .into(),
            ));
        }
    };
    if !base.is_absolute() {
        return Err(Error::InvalidArgument(format!(
            "the data folder {} is not an absolute path",
            base.display()
        )));
    }
    Ok(base.join("gnome-shell/extensions").join(EXTENSION_UUID))
}

// ---- the Shell ----

#[proxy(
    interface = "org.gnome.Shell.Extensions",
    default_service = "org.gnome.Shell",
    default_path = "/org/gnome/Shell"
)]
trait Extensions {
    fn get_extension_info(&self, uuid: &str) -> zbus::Result<HashMap<String, OwnedVariant>>;
    fn enable_extension(&self, uuid: &str) -> zbus::Result<bool>;
    fn disable_extension(&self, uuid: &str) -> zbus::Result<bool>;
    #[zbus(property)]
    fn shell_version(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn user_extensions_enabled(&self) -> zbus::Result<bool>;
}

/// What the running Shell says about our extension.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Running {
    /// The Shell does not know the extension (it was installed after it started).
    pub known: bool,
    pub enabled: bool,
    /// The extension is loaded and runs.
    pub active: bool,
    pub version: Option<u64>,
    /// The user has switched all extensions off.
    pub extensions_off: bool,
}

/// Numbers in the info of the Shell come as `d` or as `u`.
fn number(value: &OwnedVariant) -> Option<f64> {
    f64::try_from(value)
        .ok()
        .or_else(|| u32::try_from(value).ok().map(f64::from))
}

/// Reads the info dictionary of the Shell. State 1 is "enabled and active".
fn running_from(info: &HashMap<String, OwnedVariant>, extensions_off: bool) -> Running {
    if info.is_empty() {
        return Running {
            known: false,
            enabled: false,
            active: false,
            version: None,
            extensions_off,
        };
    }
    Running {
        known: true,
        enabled: info
            .get("enabled")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false),
        active: info.get("state").and_then(number) == Some(1.0),
        version: info.get("version").and_then(number).map(|v| v as u64),
        extensions_off,
    }
}

async fn connect(bus_address: &str) -> Result<zbus::Connection> {
    tokio::time::timeout(TIMEOUT, async {
        zbus::connection::Builder::address(bus_address)
            .build()
            .await
            .map_err(|e| Error::Extension(format!("cannot connect to {bus_address}: {e}")))
    })
    .await
    .map_err(|_| Error::Extension("the session bus did not answer".into()))?
}

async fn shell_says(conn: &zbus::Connection) -> Result<Running> {
    let proxy = ExtensionsProxy::new(conn)
        .await
        .map_err(|e| Error::Extension(e.to_string()))?;
    let (info, off) = tokio::time::timeout(TIMEOUT, async {
        let info = proxy.get_extension_info(EXTENSION_UUID).await?;
        // A missing property is not a reason to fail.
        let off = !proxy.user_extensions_enabled().await.unwrap_or(true);
        Ok::<_, zbus::Error>((info, off))
    })
    .await
    .map_err(|_| Error::Extension("the Shell did not answer".into()))?
    .map_err(|e| Error::Extension(e.to_string()))?;
    Ok(running_from(&info, off))
}

/// The version of the running Shell, such as "50.6".
pub async fn shell_version(bus_address: &str) -> Option<String> {
    let conn = connect(bus_address).await.ok()?;
    let proxy = ExtensionsProxy::new(&conn).await.ok()?;
    tokio::time::timeout(TIMEOUT, proxy.shell_version())
        .await
        .ok()?
        .ok()
}

/// Asks the running Shell. `None` if there is no session bus or no Shell on it.
pub async fn running(bus_address: &str) -> Option<Running> {
    let conn = connect(bus_address).await.ok()?;
    shell_says(&conn).await.ok()
}

/// Whether the helper extension has its name on the bus, which means it runs.
pub async fn helper_on_bus(bus_address: &str) -> Option<bool> {
    let conn = connect(bus_address).await.ok()?;
    crate::shell::extension_running(&conn).await.ok()
}

// ---- the files ----

/// Writes a file next to its place and renames it: a reader sees the old or the new file,
/// never half of one.
fn write_atomic(dir: &Path, name: &str, text: &str, token: &str) -> Result<()> {
    let temp = dir.join(format!(".{name}.{token}.tmp"));
    let written = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, dir.join(name))
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    Ok(written?)
}

fn create_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)?;
    Ok(())
}

/// What `install` did to the files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FilesChange {
    Installed,
    Updated { from: Option<u64> },
    Unchanged,
}

/// Puts the two files in place. A new installation is built in a folder next to
/// `extensions` and moved in with one rename, so the Shell never sees half of it. An update
/// replaces `extension.js` first and `metadata.json` last, each file in one rename.
/// Fails without a change if the place is not ours.
pub fn install_files(dir: &Path) -> Result<FilesChange> {
    let token = crate::desktop::random_token()?;
    match inspect(dir) {
        Installed::Foreign { reason } => Err(Error::InvalidArgument(format!(
            "{reason}. It is not changed. Move it away if you want to install the extension"
        ))),
        Installed::Ours { current: true, .. } => Ok(FilesChange::Unchanged),
        Installed::Ours { version, .. } => {
            for (name, text) in FILES {
                write_atomic(dir, name, text, &token)?;
            }
            Ok(FilesChange::Updated { from: version })
        }
        Installed::Missing => {
            let parent = dir
                .parent()
                .and_then(Path::parent)
                .ok_or_else(|| Error::InvalidArgument("the install folder has no parent".into()))?;
            create_dir(parent)?;
            create_dir(dir.parent().expect("checked above"))?;
            let staging = parent.join(format!(".gnome-desktop-mcp-install-{token}"));
            let built = (|| -> Result<()> {
                create_dir(&staging)?;
                for (name, text) in FILES {
                    write_atomic(&staging, name, text, &token)?;
                }
                fs::rename(&staging, dir)?;
                Ok(())
            })();
            if built.is_err() {
                let _ = fs::remove_dir_all(&staging);
            }
            built?;
            Ok(FilesChange::Installed)
        }
    }
}

/// Removes our folder. Only a folder that says it is ours; never a link.
pub fn remove_files(dir: &Path) -> Result<bool> {
    match inspect(dir) {
        Installed::Missing => Ok(false),
        Installed::Foreign { reason } => Err(Error::InvalidArgument(format!(
            "{reason}. It is not removed"
        ))),
        Installed::Ours { .. } => {
            fs::remove_dir_all(dir)?;
            Ok(true)
        }
    }
}

// ---- the commands ----

/// Where a command runs: the environment of the user, or a test environment.
#[derive(Debug, Clone)]
pub struct Env {
    pub dir: PathBuf,
    /// The session bus. `None` when the process has no session.
    pub bus_address: Option<String>,
}

impl Env {
    /// From the environment of this process.
    pub fn from_process() -> Result<Self> {
        let var = |k: &str| std::env::var(k).ok();
        let dir = install_dir(var("XDG_DATA_HOME").as_deref(), var("HOME").as_deref())?;
        let bus_address = crate::desktop::session_bus_address(
            var("DBUS_SESSION_BUS_ADDRESS").as_deref(),
            var("XDG_RUNTIME_DIR").as_deref(),
        )
        .ok();
        Ok(Self { dir, bus_address })
    }
}

/// What a command did, for the user and for scripts.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub command: &'static str,
    pub folder: String,
    pub uuid: &'static str,
    /// Exactly what changed, one fact per line.
    pub changes: Vec<String>,
    /// What the user should know or do next.
    pub notes: Vec<String>,
    pub installed: Installed,
    pub embedded_version: u64,
    /// What the running Shell says, if it could be asked.
    pub running: Option<Running>,
    /// The helper has its name on the bus.
    pub helper_running: Option<bool>,
}

impl Report {
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let mut line = |text: String| {
            out.push_str(&text);
            out.push('\n');
        };
        line(format!("extension {} ({})", self.uuid, self.folder));
        line(format!(
            "version in this program: {}",
            self.embedded_version
        ));
        line(match &self.installed {
            Installed::Missing => "installed: no".to_owned(),
            Installed::Ours { version, current } => format!(
                "installed: yes, version {}, files {}",
                version.map_or("unknown".to_owned(), |v| v.to_string()),
                if *current {
                    "same as in this program"
                } else {
                    "differ from this program"
                }
            ),
            Installed::Foreign { reason } => format!("installed: no. {reason}"),
        });
        line(match &self.running {
            None => "running Shell: cannot be asked (no session bus, or no GNOME Shell on it)"
                .to_owned(),
            Some(r) if !r.known => "running Shell: does not know the extension yet".to_owned(),
            Some(r) => format!(
                "running Shell: version {}, enabled: {}, active: {}",
                r.version.map_or("unknown".to_owned(), |v| v.to_string()),
                yes(r.enabled),
                yes(r.active)
            ),
        });
        if let Some(on_bus) = self.helper_running {
            line(format!("helper on the session bus: {}", yes(on_bus)));
        }
        if self.changes.is_empty() {
            line("changes: none".to_owned());
        } else {
            line("changes:".to_owned());
            for change in &self.changes {
                line(format!("  {change}"));
            }
        }
        for note in &self.notes {
            line(format!("note: {note}"));
        }
        out
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("report serializes")
    }
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn bus_note(env: &Env) -> Option<String> {
    env.bus_address.is_none().then(|| {
        format!(
            "There is no session bus here, so the Shell was not asked. Run `gnome-extensions enable {EXTENSION_UUID}` in your session."
        )
    })
}

/// The facts that every report has.
async fn snapshot(command: &'static str, env: &Env) -> Report {
    let (running, helper_running) = match &env.bus_address {
        Some(address) => (running(address).await, helper_on_bus(address).await),
        None => (None, None),
    };
    Report {
        command,
        folder: env.dir.display().to_string(),
        uuid: EXTENSION_UUID,
        changes: Vec::new(),
        notes: Vec::new(),
        installed: inspect(&env.dir),
        embedded_version: embedded_version(),
        running,
        helper_running,
    }
}

pub async fn status(env: &Env) -> Report {
    let mut report = snapshot("status", env).await;
    let notes = status_notes(&report);
    report.notes = notes;
    report.notes.extend(bus_note(env));
    report
}

/// What the state means for the user. Pure, so it is unit tested.
fn status_notes(r: &Report) -> Vec<String> {
    let mut notes = Vec::new();
    match &r.installed {
        Installed::Missing => notes.push(
            "The extension is not installed. Run `gnome-desktop-mcp extension install`.".into(),
        ),
        Installed::Foreign { .. } => {
            notes.push(
                "Something that is not ours is in the install folder; install refuses to touch it."
                    .into(),
            );
        }
        Installed::Ours { current, version } => {
            if !current {
                notes.push(
                    if version.is_some_and(|v| v > r.embedded_version) {
                        "The installed extension is newer than the one in this program. Update this program, or run `extension install` to go back.".to_owned()
                    } else {
                        "The installed files differ from this program. Run `gnome-desktop-mcp extension install` to update them.".to_owned()
                    },
                );
            }
            match &r.running {
                Some(run) if !run.known => notes.push(
                    "The Shell does not know the extension yet. On Wayland, log out and log in, then run `gnome-desktop-mcp extension install` again to enable it.".into(),
                ),
                Some(run) => {
                    if run.extensions_off {
                        notes.push("The user switched all extensions off in GNOME. Switch them on to use live mode.".into());
                    } else if !run.enabled {
                        notes.push(format!(
                            "The extension is installed but not enabled. Run `gnome-desktop-mcp extension install`, or `gnome-extensions enable {EXTENSION_UUID}`."
                        ));
                    } else if !run.active {
                        notes.push("The extension is enabled but not active. Check `journalctl --user -b | grep -i desktop-mcp`, or log out and in.".into());
                    }
                    if run.version.is_some_and(|v| v != r.embedded_version) && run.active {
                        notes.push(format!(
                            "The running extension has version {}, this program has {}. Log out and in to load the installed files.",
                            run.version.unwrap_or_default(),
                            r.embedded_version
                        ));
                    }
                }
                None => {}
            }
        }
    }
    notes
}

pub async fn install(env: &Env) -> Result<Report> {
    let change = install_files(&env.dir)?;
    let mut report = snapshot("install", env).await;
    match change {
        FilesChange::Installed => report.changes.push(format!(
            "created the folder {} with extension.js and metadata.json (version {})",
            env.dir.display(),
            embedded_version()
        )),
        FilesChange::Updated { from } => report.changes.push(format!(
            "replaced extension.js and metadata.json in {} (version {} to {})",
            env.dir.display(),
            from.map_or("unknown".to_owned(), |v| v.to_string()),
            embedded_version()
        )),
        FilesChange::Unchanged => {}
    }
    // Enable it, if the Shell knows it. The Shell does the same as the Extensions app.
    if let (Some(address), Some(run)) = (&env.bus_address, &report.running)
        && run.known
        && !run.enabled
        && !run.extensions_off
    {
        let conn = connect(address).await?;
        let proxy = ExtensionsProxy::new(&conn)
            .await
            .map_err(|e| Error::Extension(e.to_string()))?;
        let done = tokio::time::timeout(TIMEOUT, proxy.enable_extension(EXTENSION_UUID))
            .await
            .map_err(|_| Error::Extension("the Shell did not answer".into()))?
            .map_err(|e| Error::Extension(e.to_string()))?;
        if done {
            report
                .changes
                .push(format!("enabled {EXTENSION_UUID} in the Shell (it adds the uuid to the list of enabled extensions)"));
        } else {
            report.notes.push(format!(
                "The Shell refused to enable the extension. Run `gnome-extensions enable {EXTENSION_UUID}`."
            ));
        }
        report.running = running(address).await;
    }
    report.installed = inspect(&env.dir);
    report.notes.extend(status_notes(&report));
    report.notes.extend(bus_note(env));
    if !matches!(change, FilesChange::Unchanged) || report.running.as_ref().is_none_or(|r| !r.known)
    {
        report.notes.push("GNOME Shell on Wayland reads the list of extensions only when it starts. Log out and log in again, then run `gnome-desktop-mcp extension status` to check.".into());
    }
    Ok(report)
}

pub async fn uninstall(env: &Env) -> Result<Report> {
    // Checked first, so a foreign folder stops us before anything is disabled.
    if let Installed::Foreign { reason } = inspect(&env.dir) {
        return Err(Error::InvalidArgument(format!(
            "{reason}. Nothing was changed"
        )));
    }
    let mut report = snapshot("uninstall", env).await;
    if let (Some(address), Some(run)) = (&env.bus_address, &report.running)
        && run.known
        && run.enabled
    {
        let conn = connect(address).await?;
        let proxy = ExtensionsProxy::new(&conn)
            .await
            .map_err(|e| Error::Extension(e.to_string()))?;
        let done = tokio::time::timeout(TIMEOUT, proxy.disable_extension(EXTENSION_UUID))
            .await
            .map_err(|_| Error::Extension("the Shell did not answer".into()))?
            .map_err(|e| Error::Extension(e.to_string()))?;
        if done {
            report.changes.push(format!(
                "disabled {EXTENSION_UUID} in the Shell (it also adds the uuid to the list of disabled extensions)"
            ));
        }
    }
    if remove_files(&env.dir)? {
        report
            .changes
            .push(format!("removed the folder {}", env.dir.display()));
        report.notes.push(
            "The extension stays loaded in the running Shell until you log out and in.".into(),
        );
    } else {
        report
            .notes
            .push("The extension was not installed; nothing was removed.".into());
    }
    report.installed = inspect(&env.dir);
    report.running = match &env.bus_address {
        Some(address) => running(address).await,
        None => None,
    };
    report.notes.extend(bus_note(env));
    Ok(report)
}

/// The three commands for `main`. Prints the report; the code is the exit code.
pub fn run_command(command: Command, json: bool) -> std::process::ExitCode {
    use std::process::ExitCode;
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("gnome-desktop-mcp: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let outcome = runtime.block_on(async {
        let env = Env::from_process()?;
        match command {
            Command::Install => install(&env).await,
            Command::Uninstall => uninstall(&env).await,
            Command::Status => Ok(status(&env).await),
        }
    });
    match outcome {
        Ok(report) => {
            if json {
                println!("{}", report.to_json());
            } else {
                print!("{}", report.to_text());
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("gnome-desktop-mcp: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Install,
    Uninstall,
    Status,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ours(dir: &Path) {
        create_dir(dir).unwrap();
        for (name, text) in FILES {
            fs::write(dir.join(name), text).unwrap();
        }
    }

    fn target(temp: &tempfile::TempDir) -> PathBuf {
        install_dir(Some(temp.path().to_str().unwrap()), None).unwrap()
    }

    #[test]
    fn the_install_folder_follows_the_data_home() {
        let dir = install_dir(Some("/data"), Some("/home/u")).unwrap();
        assert_eq!(
            dir,
            Path::new("/data/gnome-shell/extensions").join(EXTENSION_UUID)
        );
        let dir = install_dir(None, Some("/home/u")).unwrap();
        assert_eq!(
            dir,
            Path::new("/home/u/.local/share/gnome-shell/extensions").join(EXTENSION_UUID)
        );
        // An empty variable counts as not set.
        assert_eq!(install_dir(Some(""), Some("/home/u")).unwrap(), dir);
        assert!(install_dir(None, None).is_err());
        assert!(install_dir(Some("relative"), None).is_err());
    }

    #[test]
    fn the_embedded_extension_has_a_version() {
        assert!(embedded_version() >= 1);
        let m = Metadata::read(EXTENSION_METADATA).unwrap();
        assert_eq!(m.uuid.as_deref(), Some(EXTENSION_UUID));
    }

    #[test]
    fn a_fresh_install_writes_both_files_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let dir = target(&temp);
        assert_eq!(inspect(&dir), Installed::Missing);
        assert_eq!(install_files(&dir).unwrap(), FilesChange::Installed);
        assert_eq!(
            inspect(&dir),
            Installed::Ours {
                version: Some(embedded_version()),
                current: true
            }
        );
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["extension.js", "metadata.json"]);
        // No staging folder stays in the folder that the Shell scans.
        let shell = temp.path().join("gnome-shell");
        let mut siblings: Vec<_> = fs::read_dir(&shell)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        siblings.sort();
        assert_eq!(siblings, ["extensions"]);
    }

    #[test]
    fn installing_twice_changes_nothing_the_second_time() {
        let temp = tempfile::tempdir().unwrap();
        let dir = target(&temp);
        install_files(&dir).unwrap();
        let before = fs::metadata(dir.join("extension.js"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(install_files(&dir).unwrap(), FilesChange::Unchanged);
        let after = fs::metadata(dir.join("extension.js"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn an_old_version_is_updated_and_other_files_in_it_stay() {
        let temp = tempfile::tempdir().unwrap();
        let dir = target(&temp);
        ours(&dir);
        let old = EXTENSION_METADATA.replace(
            &format!("\"version\": {}", embedded_version()),
            "\"version\": 0",
        );
        assert_ne!(old, EXTENSION_METADATA);
        fs::write(dir.join("metadata.json"), old).unwrap();
        fs::write(dir.join("extension.js"), "// old").unwrap();
        fs::write(dir.join("notes.txt"), "mine").unwrap();
        assert_eq!(
            inspect(&dir),
            Installed::Ours {
                version: Some(0),
                current: false
            }
        );
        assert_eq!(
            install_files(&dir).unwrap(),
            FilesChange::Updated { from: Some(0) }
        );
        assert_eq!(
            fs::read_to_string(dir.join("extension.js")).unwrap(),
            EXTENSION_JS
        );
        assert_eq!(fs::read_to_string(dir.join("notes.txt")).unwrap(), "mine");
        assert!(matches!(
            inspect(&dir),
            Installed::Ours { current: true, .. }
        ));
        // The temporary files of the update are gone.
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .all(|e| { !e.unwrap().file_name().to_string_lossy().ends_with(".tmp") })
        );
    }

    #[test]
    fn a_folder_that_is_not_ours_is_never_touched() {
        let temp = tempfile::tempdir().unwrap();
        let dir = target(&temp);
        create_dir(&dir).unwrap();
        fs::write(
            dir.join("metadata.json"),
            r#"{"uuid": "other@example.org"}"#,
        )
        .unwrap();
        fs::write(dir.join("extension.js"), "// theirs").unwrap();
        assert!(matches!(inspect(&dir), Installed::Foreign { .. }));
        let e = install_files(&dir).unwrap_err();
        assert!(e.to_string().contains("It is not changed"), "{e}");
        let e = remove_files(&dir).unwrap_err();
        assert!(e.to_string().contains("not removed"), "{e}");
        assert_eq!(
            fs::read_to_string(dir.join("extension.js")).unwrap(),
            "// theirs"
        );
        // No metadata at all is foreign too.
        fs::remove_file(dir.join("metadata.json")).unwrap();
        assert!(matches!(inspect(&dir), Installed::Foreign { .. }));
    }

    #[test]
    fn a_link_in_our_place_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let dir = target(&temp);
        let elsewhere = temp.path().join("elsewhere");
        ours(&elsewhere);
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        assert!(matches!(inspect(&dir), Installed::Foreign { .. }));
        assert!(install_files(&dir).is_err());
        assert!(remove_files(&dir).is_err());
        assert!(elsewhere.join("extension.js").exists());
    }

    #[test]
    fn removing_deletes_only_our_folder() {
        let temp = tempfile::tempdir().unwrap();
        let dir = target(&temp);
        let other = dir.parent().unwrap().join("other@example.org");
        create_dir(&other).unwrap();
        fs::write(other.join("metadata.json"), "{}").unwrap();
        assert!(!remove_files(&dir).unwrap());
        ours(&dir);
        assert!(remove_files(&dir).unwrap());
        assert!(!dir.exists());
        assert!(other.join("metadata.json").exists());
    }

    fn info(pairs: &[(&str, zbus::Variant<'_>)]) -> HashMap<String, OwnedVariant> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.try_to_owned().unwrap()))
            .collect()
    }

    #[test]
    fn the_info_of_the_shell_tells_the_state() {
        use zbus::Variant as Value;
        let off = running_from(&HashMap::new(), false);
        assert!(!off.known && !off.enabled && !off.active);
        let on = running_from(
            &info(&[
                ("version", Value::F64(1.0)),
                ("state", Value::F64(1.0)),
                ("enabled", Value::Bool(true)),
            ]),
            false,
        );
        assert_eq!(
            on,
            Running {
                known: true,
                enabled: true,
                active: true,
                version: Some(1),
                extensions_off: false
            }
        );
        let disabled = running_from(
            &info(&[
                ("version", Value::F64(1.0)),
                ("state", Value::F64(2.0)),
                ("enabled", Value::Bool(false)),
            ]),
            true,
        );
        assert!(disabled.known && !disabled.enabled && !disabled.active);
        assert!(disabled.extensions_off);
    }

    fn report(installed: Installed, running: Option<Running>) -> Report {
        Report {
            command: "status",
            folder: "/x".into(),
            uuid: EXTENSION_UUID,
            changes: vec![],
            notes: vec![],
            installed,
            embedded_version: 1,
            running,
            helper_running: None,
        }
    }

    fn run(known: bool, enabled: bool, active: bool, version: u64) -> Running {
        Running {
            known,
            enabled,
            active,
            version: Some(version),
            extensions_off: false,
        }
    }

    #[test]
    fn the_notes_tell_what_to_do_next() {
        let ours = |current| Installed::Ours {
            version: Some(1),
            current,
        };
        let notes = |r: Report| status_notes(&r).join("\n");
        assert!(notes(report(Installed::Missing, None)).contains("extension install"));
        assert!(notes(report(ours(true), Some(run(false, false, false, 0)))).contains("log out"));
        assert!(
            notes(report(ours(true), Some(run(true, false, false, 1)))).contains("not enabled")
        );
        assert!(notes(report(ours(true), Some(run(true, true, true, 1)))).is_empty());
        assert!(notes(report(ours(false), Some(run(true, true, true, 1)))).contains("differ"));
        assert!(notes(report(ours(true), Some(run(true, true, true, 0)))).contains("version 0"));
        let newer = Installed::Ours {
            version: Some(9),
            current: false,
        };
        assert!(notes(report(newer, None)).contains("newer"));
    }

    #[test]
    fn the_text_report_lists_what_changed() {
        let mut r = report(Installed::Missing, None);
        assert!(r.to_text().contains("changes: none"));
        r.changes.push("created the folder /x".into());
        let text = r.to_text();
        assert!(text.contains("changes:\n  created the folder /x"), "{text}");
        assert!(r.to_json().contains("\"changes\""));
    }
}
