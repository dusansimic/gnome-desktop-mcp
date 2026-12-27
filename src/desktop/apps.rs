//! Starting an application by its desktop file id, such as `org.gnome.TextEditor`.
//!
//! The private bus has no D-Bus activation for applications: only the allowlisted services
//! can start. `gio launch` and `gtk-launch` use D-Bus activation for an application that asks
//! for it (`DBusActivatable=true`, as GNOME apps do). Measured with Text Editor: both exit
//! with status 0, print nothing, and no window ever appears. So the `Exec` line is run
//! directly, with the field codes of the Desktop Entry Specification expanded. The
//! application then is a child of ours, and the window has its pid.
//!
//! Everything here is a pure function of the file's text, so it is tested without a desktop.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::shell::Window;

/// The part of a desktop file that starting the application needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopEntry {
    /// Where the file was found; `%k` expands to it.
    pub file: PathBuf,
    pub name: String,
    exec: String,
    icon: Option<String>,
    /// The working directory the file asks for (`Path=`).
    pub path: Option<PathBuf>,
    terminal: bool,
}

/// Undoes the escapes of the key file format: `\s`, `\n`, `\t`, `\r` and `\\`.
fn unescape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            // Not an escape of the format; keep what was written.
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

impl DesktopEntry {
    pub fn parse(text: &str, file: &Path) -> Result<Self> {
        let bad = |why: &str| Error::LaunchFailed(format!("{}: {why}", file.display()));
        let mut in_entry = false;
        let (mut kind, mut name, mut exec, mut icon, mut path) = (None, None, None, None, None);
        let (mut terminal, mut hidden) = (false, false);
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                // Only the main group counts; actions have groups of their own.
                in_entry = line == "[Desktop Entry]";
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if !in_entry {
                continue;
            }
            // Keys with a locale, such as `Name[sr]`, are translations.
            let value = unescape_value(value.trim_start());
            match key.trim_end() {
                "Type" => kind = Some(value),
                "Name" => name = Some(value),
                "Exec" => exec = Some(value),
                "Icon" => icon = Some(value),
                "Path" => path = Some(PathBuf::from(value)),
                "Terminal" => terminal = value == "true",
                "Hidden" => hidden = value == "true",
                _ => {}
            }
        }
        if hidden {
            return Err(bad("the entry is hidden (Hidden=true)"));
        }
        if kind.as_deref() != Some("Application") {
            return Err(bad(
                "it is not an application (Type=Application is missing)",
            ));
        }
        let exec = exec.ok_or_else(|| bad("it has no Exec line"))?;
        Ok(Self {
            file: file.to_owned(),
            name: name.unwrap_or_default(),
            exec,
            icon: icon.filter(|i| !i.is_empty()),
            path: path.filter(|p| p.is_absolute()),
            terminal,
        })
    }

    /// The command line to run: the `Exec` line without quotes, and with the field codes
    /// expanded. No files or URLs are passed, so `%f %F %u %U` are removed.
    pub fn command(&self) -> Result<Vec<String>> {
        if self.terminal {
            return Err(Error::LaunchFailed(format!(
                "{} needs a terminal (Terminal=true); pass a command that starts a terminal",
                self.file.display()
            )));
        }
        let words = split_words(&self.exec).map_err(|why| {
            Error::LaunchFailed(format!("{}: bad Exec line: {why}", self.file.display()))
        })?;
        let mut command = Vec::new();
        for word in words {
            if word == "%i" {
                // `%i` is the icon as two arguments, or nothing.
                if let Some(icon) = &self.icon {
                    command.push("--icon".to_owned());
                    command.push(icon.clone());
                }
                continue;
            }
            let expanded = self.expand(&word)?;
            // A word that was only a removed field code leaves no argument behind.
            if expanded.is_empty() && !word.is_empty() {
                continue;
            }
            command.push(expanded);
        }
        if command.is_empty() {
            return Err(Error::LaunchFailed(format!(
                "{}: the Exec line is empty",
                self.file.display()
            )));
        }
        Ok(command)
    }

    fn expand(&self, word: &str) -> Result<String> {
        let mut out = String::new();
        let mut chars = word.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('%') => out.push('%'),
                // Files and URLs, and the deprecated codes: nothing to pass.
                Some('f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm') => {}
                Some('c') => out.push_str(&self.name),
                Some('k') => out.push_str(&self.file.display().to_string()),
                // `%i` inside a longer word has no meaning.
                Some(other) => {
                    return Err(Error::LaunchFailed(format!(
                        "{}: the Exec line has the unknown field code %{other}",
                        self.file.display()
                    )));
                }
                None => {
                    return Err(Error::LaunchFailed(format!(
                        "{}: the Exec line ends with a lone %",
                        self.file.display()
                    )));
                }
            }
        }
        Ok(out)
    }
}

/// Splits like a POSIX shell word list without expansion: whitespace separates words;
/// single quotes keep everything; inside double quotes a backslash escapes `"`, `` ` ``,
/// `$` and `\`; outside quotes a backslash escapes the next character. This is what GLib
/// does, and real desktop files rely on single quotes.
fn split_words(text: &str) -> std::result::Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => current.push(c),
                        None => return Err("a single quote is not closed".into()),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '`' | '$' | '\\')) => current.push(c),
                            Some(c) => {
                                current.push('\\');
                                current.push(c);
                            }
                            None => return Err("a double quote is not closed".into()),
                        },
                        Some(c) => current.push(c),
                        None => return Err("a double quote is not closed".into()),
                    }
                }
            }
            '\\' => {
                started = true;
                match chars.next() {
                    Some(c) => current.push(c),
                    None => return Err("the line ends with a backslash".into()),
                }
            }
            c => {
                started = true;
                current.push(c);
            }
        }
    }
    if started {
        words.push(current);
    }
    Ok(words)
}

/// `a-b-c.desktop` may live as `a/b-c.desktop`, `a-b/c.desktop` or `a/b/c.desktop`: the
/// spec turns the dashes of an id into directories. Returns every file name to try, the
/// plain one first.
fn file_names(id: &str) -> Vec<String> {
    let dashes: Vec<usize> = id.match_indices('-').map(|(i, _)| i).collect();
    // Few ids have more than a handful of dashes; do not blow up on a strange one.
    let dashes = if dashes.len() > 6 { Vec::new() } else { dashes };
    (0..1usize << dashes.len())
        .map(|mask| {
            let mut name = id.to_owned();
            for (bit, &at) in dashes.iter().enumerate() {
                if mask >> bit & 1 == 1 {
                    name.replace_range(at..=at, "/");
                }
            }
            format!("{name}.desktop")
        })
        .collect()
}

/// Checks that `id` can only name a file below `applications/`.
fn clean_id(id: &str) -> Result<&str> {
    let id = id.strip_suffix(".desktop").unwrap_or(id);
    if id.is_empty()
        || id.starts_with('.')
        || id.contains(['/', '\0'])
        || id.chars().any(char::is_whitespace)
    {
        return Err(Error::InvalidArgument(format!(
            "{id:?} is not a desktop file id; use a name such as org.gnome.TextEditor"
        )));
    }
    Ok(id)
}

/// The files that could hold the application `id`, best first: the applications
/// directories in the order of `data_dirs`, which starts with the user's data dir.
pub fn candidates(id: &str, data_dirs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let id = clean_id(id)?;
    let names = file_names(id);
    Ok(data_dirs
        .iter()
        .flat_map(|dir| names.iter().map(move |n| dir.join("applications").join(n)))
        .collect())
}

/// Finds and reads the desktop file of `id`.
pub fn find(id: &str, data_dirs: &[PathBuf]) -> Result<DesktopEntry> {
    for file in candidates(id, data_dirs)? {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        return DesktopEntry::parse(&text, &file);
    }
    Err(Error::AppNotFound(id.to_owned()))
}

/// The application directories of a desktop: its own data home, then `XDG_DATA_DIRS` as
/// the applications on it see them.
pub fn data_dirs(data_home: Option<&str>, data_dirs: Option<&str>) -> Vec<PathBuf> {
    let dirs = data_dirs
        .filter(|d| !d.is_empty())
        .unwrap_or("/usr/local/share:/usr/share");
    data_home
        .into_iter()
        .chain(dirs.split(':'))
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// The parent of a process, from `/proc`.
fn parent_of(pid: i32) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses; fields follow the last ')'.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok()
}

/// Whether `pid` is a descendant of `ancestor`.
pub fn descends_from(pid: i32, ancestor: i32) -> bool {
    let mut at = pid;
    // A chain this long is no launcher; it also guards against a loop.
    for _ in 0..64 {
        match parent_of(at) {
            Some(parent) if parent == ancestor => return true,
            Some(parent) if parent > 1 => at = parent,
            _ => return false,
        }
    }
    false
}

/// Chooses the window an application opened, from the windows after it was started.
/// A window counts only if it is new (not in `before`) and has a size: the Shell lists a
/// window a moment before it is on screen, with an empty frame. In order of preference:
///
/// 1. a window of the process that was started;
/// 2. a window of a descendant of it (a wrapper that starts the real program);
/// 3. when the process we started has ended, the oldest new window: a launcher that
///    forked and exited cannot be told apart from the application by pid.
pub fn pick_new_window<'a>(
    windows: &'a [Window],
    before: &HashSet<u64>,
    pid: i32,
    descends: impl Fn(i32) -> bool,
    launcher_ended: bool,
) -> Option<&'a Window> {
    let shown = |w: &Window| w.frame[2] > 0 && w.frame[3] > 0;
    let fresh = || {
        windows
            .iter()
            .filter(|w| !before.contains(&w.id) && shown(w))
    };
    let oldest = |mut found: Vec<&'a Window>| {
        found.sort_by_key(|w| w.id);
        found.into_iter().next()
    };
    oldest(fresh().filter(|w| w.pid == pid).collect())
        .or_else(|| oldest(fresh().filter(|w| w.pid > 0 && descends(w.pid)).collect()))
        .or_else(|| {
            if launcher_ended {
                oldest(fresh().collect())
            } else {
                None
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT_EDITOR: &str = "\
[Desktop Entry]
Categories=GNOME;GTK;Utility;TextEditor;
DBusActivatable=true
Exec=gnome-text-editor %U
Name=Text Editor
Name[sr]=Уређивач текста
Icon=org.gnome.TextEditor
Terminal=false
Type=Application
Actions=new-window;

[Desktop Action new-window]
Name=New Window
Exec=gnome-text-editor --new-window
";

    fn entry(text: &str) -> Result<DesktopEntry> {
        DesktopEntry::parse(text, Path::new("/usr/share/applications/x.desktop"))
    }

    fn command(exec: &str) -> Result<Vec<String>> {
        entry(&format!(
            "[Desktop Entry]\nType=Application\nName=N\nIcon=ic\nExec={exec}\n"
        ))?
        .command()
    }

    #[test]
    fn the_main_group_gives_the_command_and_actions_are_ignored() {
        let e = entry(TEXT_EDITOR).unwrap();
        assert_eq!(e.name, "Text Editor");
        assert_eq!(e.command().unwrap(), ["gnome-text-editor"]);
    }

    #[test]
    fn file_and_url_codes_leave_no_argument() {
        assert_eq!(command("app %f").unwrap(), ["app"]);
        assert_eq!(command("app %F %u %U").unwrap(), ["app"]);
        assert_eq!(
            command("app --file=%f -x").unwrap(),
            ["app", "--file=", "-x"]
        );
        assert_eq!(command("app %d %D %n %N %v %m").unwrap(), ["app"]);
    }

    #[test]
    fn other_field_codes_are_expanded() {
        assert_eq!(command("app %i").unwrap(), ["app", "--icon", "ic"]);
        assert_eq!(command("app %c").unwrap(), ["app", "N"]);
        assert_eq!(
            command("app --desktop-file=%k").unwrap(),
            ["app", "--desktop-file=/usr/share/applications/x.desktop"]
        );
        assert_eq!(command("app 100%% sure").unwrap(), ["app", "100%", "sure"]);
        let no_icon = entry("[Desktop Entry]\nType=Application\nExec=app %i x\n").unwrap();
        assert_eq!(no_icon.command().unwrap(), ["app", "x"]);
    }

    #[test]
    fn bad_field_codes_are_errors() {
        assert_eq!(command("app %z").unwrap_err().code(), "launch_failed");
        assert_eq!(command("app 50%").unwrap_err().code(), "launch_failed");
    }

    #[test]
    fn quotes_work_like_in_glib() {
        assert_eq!(
            command(r#"sh -c "echo \"a b\" \$HOME""#).unwrap(),
            ["sh", "-c", r#"echo "a b" $HOME"#]
        );
        assert_eq!(
            command("sh -c 'echo $HOME \"x\"'").unwrap(),
            ["sh", "-c", "echo $HOME \"x\""]
        );
        assert_eq!(command(r"my\ app x").unwrap(), ["my app", "x"]);
        assert_eq!(command(r#"app "" b"#).unwrap(), ["app", "", "b"]);
        assert_eq!(command(r#"app "%f""#).unwrap(), ["app"]);
        assert!(command(r#"app "open"#).is_err());
        assert!(command("app 'open").is_err());
        assert!(command("").is_err());
        assert!(command("   %U").is_err());
    }

    #[test]
    fn values_are_unescaped_before_the_line_is_split() {
        // `\\` in the file is one backslash; `\s` is a space.
        let e = entry("[Desktop Entry]\nType=Application\nExec=app\\sx \"a\\\\\\\\b\"\n").unwrap();
        assert_eq!(e.command().unwrap(), ["app", "x", r"a\b"].map(String::from));
    }

    #[test]
    fn entries_that_cannot_start_are_refused_with_a_reason() {
        let no_type = entry("[Desktop Entry]\nExec=app\n").unwrap_err();
        assert!(no_type.to_string().contains("Type=Application"));
        let link = entry("[Desktop Entry]\nType=Link\nURL=x\n").unwrap_err();
        assert_eq!(link.code(), "launch_failed");
        assert!(entry("[Desktop Entry]\nType=Application\n").is_err());
        let hidden = entry("[Desktop Entry]\nType=Application\nExec=a\nHidden=true\n");
        assert!(hidden.unwrap_err().to_string().contains("hidden"));
        let term = entry("[Desktop Entry]\nType=Application\nExec=htop\nTerminal=true\n").unwrap();
        assert!(term.command().unwrap_err().to_string().contains("terminal"));
        // Text before the group, other groups and comments do not count.
        let late = entry(
            "Exec=wrong\n[Other]\nExec=wrong\n[Desktop Entry]\nType=Application\nExec=right\n",
        );
        assert_eq!(late.unwrap().command().unwrap(), ["right"]);
    }

    #[test]
    fn the_path_key_is_kept_only_when_absolute() {
        let e = entry("[Desktop Entry]\nType=Application\nExec=a\nPath=/opt/app\n").unwrap();
        assert_eq!(e.path, Some(PathBuf::from("/opt/app")));
        let e = entry("[Desktop Entry]\nType=Application\nExec=a\nPath=app\n").unwrap();
        assert_eq!(e.path, None);
    }

    #[test]
    fn dashes_in_an_id_may_be_directories() {
        assert_eq!(
            file_names("org.gnome.TextEditor"),
            ["org.gnome.TextEditor.desktop"]
        );
        assert_eq!(
            file_names("a-b-c"),
            [
                "a-b-c.desktop",
                "a/b-c.desktop",
                "a-b/c.desktop",
                "a/b/c.desktop"
            ]
        );
        assert_eq!(file_names("1-2-3-4-5-6-7-8").len(), 1);
    }

    #[test]
    fn ids_cannot_leave_the_applications_directory() {
        for bad in ["", ".desktop", "../x", "a/b", ".hidden", "a b", "a\0b"] {
            assert_eq!(
                candidates(bad, &[PathBuf::from("/usr/share")])
                    .unwrap_err()
                    .code(),
                "invalid_argument",
                "{bad:?}"
            );
        }
        let dirs = [PathBuf::from("/h"), PathBuf::from("/usr/share")];
        // With or without the suffix, the user's dir first.
        let a = candidates("org.x.App.desktop", &dirs).unwrap();
        let b = candidates("org.x.App", &dirs).unwrap();
        assert_eq!(a, b);
        assert_eq!(a[0], Path::new("/h/applications/org.x.App.desktop"));
        assert_eq!(a[1], Path::new("/usr/share/applications/org.x.App.desktop"));
    }

    #[test]
    fn finding_reads_the_first_file_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        fs::create_dir(&apps).unwrap();
        fs::write(apps.join("org.x.App.desktop"), TEXT_EDITOR).unwrap();
        let found = find("org.x.App", &[dir.path().to_owned()]).unwrap();
        assert_eq!(found.file, apps.join("org.x.App.desktop"));
        let missing = find("org.x.Nope", &[dir.path().to_owned()]).unwrap_err();
        assert_eq!(missing.code(), "app_not_found");
    }

    #[test]
    fn data_dirs_start_with_the_data_home() {
        assert_eq!(
            data_dirs(Some("/h/data"), Some("/a:/b")),
            [PathBuf::from("/h/data"), "/a".into(), "/b".into()]
        );
        assert_eq!(
            data_dirs(None, None),
            [PathBuf::from("/usr/local/share"), "/usr/share".into()]
        );
        assert_eq!(data_dirs(None, Some("")), data_dirs(None, None));
        assert_eq!(
            data_dirs(None, Some("/a::/b")),
            [PathBuf::from("/a"), "/b".into()]
        );
    }

    fn window(id: u64, pid: i32) -> Window {
        Window {
            id,
            title: String::new(),
            app_id: String::new(),
            pid,
            focused: false,
            monitor: 0,
            frame: [0, 0, 100, 100],
            buffer: [0, 0, 100, 100],
        }
    }

    #[test]
    fn the_window_of_the_started_process_wins() {
        let windows = [window(1, 50), window(2, 70), window(3, 99)];
        let before = HashSet::from([1]);
        // Window 1 has the pid but is old. Window 3 is newer than 2 but 2 has the pid.
        let picked = pick_new_window(&windows, &before, 70, |_| false, false);
        assert_eq!(picked.map(|w| w.id), Some(2));
        let none = pick_new_window(&windows, &HashSet::from([1, 2, 3]), 70, |_| true, true);
        assert!(none.is_none());
    }

    #[test]
    fn a_descendant_counts_but_a_stranger_only_after_the_launcher_ended() {
        let windows = [window(4, 300), window(5, 400)];
        let before = HashSet::new();
        let descends = |pid| pid == 400;
        let picked = pick_new_window(&windows, &before, 10, descends, false);
        assert_eq!(picked.map(|w| w.id), Some(5));
        // Nothing is related and the launcher still runs: wait.
        assert!(pick_new_window(&windows, &before, 10, |_| false, false).is_none());
        // The launcher is gone: the oldest new window.
        let picked = pick_new_window(&windows, &before, 10, |_| false, true);
        assert_eq!(picked.map(|w| w.id), Some(4));
        // A window without a pid is never a descendant.
        let unknown = [window(6, 0)];
        assert!(pick_new_window(&unknown, &before, 10, |_| true, false).is_none());
    }

    #[test]
    fn a_window_that_is_not_on_screen_yet_does_not_count() {
        let mut early = window(1, 70);
        early.frame = [0; 4];
        let windows = [early];
        let picked = pick_new_window(&windows, &HashSet::new(), 70, |_| false, false);
        assert!(picked.is_none());
    }

    #[test]
    fn descent_follows_parents_in_proc() {
        let me = std::process::id() as i32;
        let parent = parent_of(me).unwrap();
        assert!(descends_from(me, parent));
        assert!(!descends_from(me, me));
        assert!(!descends_from(me, i32::MAX));
        assert!(!descends_from(i32::MAX, parent));
    }
}
