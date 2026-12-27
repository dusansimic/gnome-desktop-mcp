//! Pure builders for everything an isolated desktop needs on disk or in its environment.
//! Nothing here touches the machine, so all of it is unit tested.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::shell::EXTENSION_UUID;

/// Services the private bus may start. Anything else (keyring, online accounts,
/// calendar...) is not activatable.
pub const ALLOWED_SERVICES: [&str; 7] = [
    "ca.desrt.dconf",
    "org.freedesktop.impl.portal.desktop.gnome",
    "org.freedesktop.impl.portal.desktop.gtk",
    "org.freedesktop.impl.portal.PermissionStore",
    "org.freedesktop.portal.Desktop",
    "org.freedesktop.portal.Documents",
    "org.gnome.Shell.Screencast",
];

/// Variables copied from our own environment into every child. Everything else is
/// left out so nothing of the caller's session (bus address, display, keyring) leaks in.
pub const INHERITED_ENV: [&str; 9] = [
    "PATH",
    "LANG",
    "LC_ALL",
    "XDG_DATA_DIRS",
    "XDG_CONFIG_DIRS",
    // The system bus is shared on purpose: logind lives there (or is mocked).
    "DBUS_SYSTEM_BUS_ADDRESS",
    "LIBGL_ALWAYS_SOFTWARE",
    "GALLIUM_DRIVER",
    "MESA_LOADER_DRIVER_OVERRIDE",
];

/// Variables the caller may not set. They tie a desktop to its own bus, display and
/// directories; setting one could point the Shell or an application at the caller's real
/// session. `XDG_DATA_DIRS`, `LANG` and the like stay free.
pub const PROTECTED_ENV: [&str; 12] = [
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "WAYLAND_DISPLAY",
    "WAYLAND_SOCKET",
    "DISPLAY",
    "XAUTHORITY",
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "GSETTINGS_BACKEND",
];

/// Checks extra environment variables for a desktop or an application on it.
pub fn check_env(env: &[(String, String)]) -> Result<()> {
    for (name, value) in env {
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return Err(Error::InvalidArgument(format!(
                "{name:?} is not a valid environment variable"
            )));
        }
        if PROTECTED_ENV.contains(&name.as_str()) {
            return Err(Error::InvalidArgument(format!(
                "{name} cannot be set: the desktop sets it itself to stay apart from your session"
            )));
        }
    }
    Ok(())
}

const MAX_SOCKET_PATH: usize = 107;
/// The longest socket we create below the runtime directory.
const LONGEST_SOCKET: &str = "/at-spi/bus_0";

#[derive(Debug, Clone, PartialEq)]
pub struct DesktopOptions {
    /// Virtual monitor sizes in physical pixels, placed left to right.
    pub monitors: Vec<(u32, u32)>,
    /// Logical monitor scale, the same for every monitor (1, 1.5, 2...).
    pub scale: f64,
    /// XKB layout ids such as `us` or `rs+latin`; the first one is active.
    pub keyboard_layouts: Vec<String>,
    /// Extra environment variables for every process on the desktop; they win over the
    /// inherited ones.
    pub env: Vec<(String, String)>,
    /// Show notification banners. Off by default, because a banner covers part of the
    /// screen; turn it on to see how an application's notifications look.
    pub notifications: bool,
}

impl Default for DesktopOptions {
    fn default() -> Self {
        Self {
            monitors: vec![(1280, 800)],
            scale: 1.0,
            keyboard_layouts: vec!["us".to_owned()],
            env: Vec::new(),
            notifications: false,
        }
    }
}

impl DesktopOptions {
    pub fn validate(&self) -> Result<()> {
        let bad = |msg: &str| Err(Error::InvalidArgument(msg.to_owned()));
        if self.monitors.is_empty() || self.monitors.len() > 4 {
            return bad("a desktop has 1 to 4 monitors");
        }
        if self
            .monitors
            .iter()
            .any(|&(w, h)| !(320..=7680).contains(&w) || !(200..=4320).contains(&h))
        {
            return bad("monitor sizes must be between 320x200 and 7680x4320");
        }
        if !(1.0..=4.0).contains(&self.scale) {
            return bad("scale must be between 1 and 4");
        }
        check_env(&self.env)?;
        if self.keyboard_layouts.is_empty() {
            return bad("at least one keyboard layout is needed");
        }
        if self.keyboard_layouts.iter().any(|l| {
            l.is_empty()
                || !l
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-_".contains(c))
        }) {
            return bad("keyboard layouts look like `us` or `rs+latin`");
        }
        Ok(())
    }

    /// Logical size of each monitor and its x position in the layout.
    pub fn logical_layout(&self) -> Vec<(i32, i32, i32, i32)> {
        let mut x = 0;
        self.monitors
            .iter()
            .map(|&(w, h)| {
                let lw = (f64::from(w) / self.scale).round() as i32;
                let lh = (f64::from(h) / self.scale).round() as i32;
                let entry = (x, 0, lw, lh);
                x += lw;
                entry
            })
            .collect()
    }
}

/// The directories of one isolated desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    /// Private `XDG_RUNTIME_DIR`: sockets only, so it stays short.
    pub runtime: PathBuf,
    /// Holds HOME and the XDG dirs, in the system temp dir (the runtime dir is a small tmpfs).
    pub base: PathBuf,
}

impl Dirs {
    pub fn new(runtime_parent: &Path, temp_parent: &Path, token: &str) -> Self {
        Self {
            runtime: runtime_parent.join(format!("gdm-{token}")),
            base: temp_parent.join(format!("gdm-{token}")),
        }
    }

    pub fn home(&self) -> PathBuf {
        self.base.join("home")
    }
    pub fn config(&self) -> PathBuf {
        self.base.join("cfg")
    }
    pub fn data(&self) -> PathBuf {
        self.base.join("data")
    }
    pub fn cache(&self) -> PathBuf {
        self.base.join("cache")
    }
    pub fn state(&self) -> PathBuf {
        self.base.join("state")
    }
    pub fn services(&self) -> PathBuf {
        self.base.join("services")
    }
    pub fn logs(&self) -> PathBuf {
        self.base.join("logs")
    }
    pub fn bus_socket(&self) -> PathBuf {
        self.runtime.join("bus")
    }
    pub fn extension(&self) -> PathBuf {
        self.data()
            .join("gnome-shell/extensions")
            .join(EXTENSION_UUID)
    }

    pub fn bus_address(&self) -> String {
        format!("unix:path={}", self.bus_socket().display())
    }

    /// Unix socket paths are limited to 108 bytes including the terminator.
    pub fn check_socket_paths(&self) -> Result<()> {
        let longest = self.runtime.as_os_str().len() + LONGEST_SOCKET.len();
        if longest > MAX_SOCKET_PATH {
            return Err(Error::StartupFailed(format!(
                "{} is too long for unix sockets ({longest} bytes, at most {MAX_SOCKET_PATH}); set XDG_RUNTIME_DIR to a shorter path",
                self.runtime.display()
            )));
        }
        Ok(())
    }
}

/// The environment of every process on the desktop. It starts empty and only gets
/// what is listed here.
pub fn child_env(
    inherit: impl Fn(&str) -> Option<String>,
    dirs: &Dirs,
    overrides: &[(String, String)],
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for key in INHERITED_ENV {
        if let Some(value) = inherit(key) {
            env.insert(key.to_owned(), value);
        }
    }
    let mut set = |key: &str, value: &Path| {
        env.insert(key.to_owned(), value.display().to_string());
    };
    set("HOME", &dirs.home());
    set("XDG_CONFIG_HOME", &dirs.config());
    set("XDG_DATA_HOME", &dirs.data());
    set("XDG_CACHE_HOME", &dirs.cache());
    set("XDG_STATE_HOME", &dirs.state());
    set("XDG_RUNTIME_DIR", &dirs.runtime);
    env.insert("GSETTINGS_BACKEND".into(), "keyfile".into());
    env.insert("DBUS_SESSION_BUS_ADDRESS".into(), dirs.bus_address());
    // The portals pick their backend from this.
    env.insert("XDG_CURRENT_DESKTOP".into(), "GNOME".into());
    env.insert("XDG_SESSION_TYPE".into(), "wayland".into());
    for (k, v) in overrides {
        env.insert(k.clone(), v.clone());
    }
    env
}

/// Config of the private session bus. Only the allowlisted services can be started.
pub fn bus_config(dirs: &Dirs) -> String {
    format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{address}</listen>
  <auth>EXTERNAL</auth>
  <servicedir>{services}</servicedir>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
        address = dirs.bus_address(),
        services = dirs.services().display(),
    )
}

/// The variable that makes an isolated Shell load the helper extension although its
/// `shell-version` does not list the version of the Shell. Only the weekly test of newer
/// GNOME releases sets it. It has no counterpart in the tools or the CLI, and it is read
/// only when an isolated desktop is written, so it cannot reach the extension of a real
/// session.
pub const SKIP_VERSION_CHECK_VAR: &str = "GDM_TEST_SKIP_EXTENSION_VERSION_CHECK";

/// dconf keyfile with only the keys the desktop needs. `skip_version_check` is for tests of
/// newer GNOME releases, see [`SKIP_VERSION_CHECK_VAR`].
pub fn keyfile(layouts: &[String], notifications: bool, skip_version_check: bool) -> String {
    let sources: Vec<String> = layouts.iter().map(|l| format!("('xkb', '{l}')")).collect();
    let version_check = if skip_version_check {
        "disable-extension-version-validation=true\n"
    } else {
        ""
    };
    format!(
        "[org/gnome/shell]\n\
         enabled-extensions=['{EXTENSION_UUID}']\n\
         welcome-dialog-last-shown-version='999'\n\
         {version_check}\
         \n\
         [org/gnome/desktop/interface]\n\
         toolkit-accessibility=true\n\
         enable-animations=false\n\
         cursor-blink=false\n\
         enable-hot-corners=false\n\
         \n\
         [org/gnome/desktop/notifications]\n\
         show-banners={notifications}\n\
         \n\
         [org/gnome/desktop/input-sources]\n\
         sources=[{}]\n",
        sources.join(", ")
    )
}

/// `monitors.xml`, so the virtual monitors get the requested scale and positions.
pub fn monitors_xml(options: &DesktopOptions) -> String {
    let mut out = String::from(
        "<monitors version=\"2\">\n  <configuration>\n    <layoutmode>logical</layoutmode>\n",
    );
    for (i, ((x, y, _, _), (w, h))) in options
        .logical_layout()
        .into_iter()
        .zip(&options.monitors)
        .enumerate()
    {
        let primary = if i == 0 { "yes" } else { "no" };
        out.push_str(&format!(
            "    <logicalmonitor>\n\
             \x20     <x>{x}</x>\n      <y>{y}</y>\n      <scale>{scale}</scale>\n\
             \x20     <primary>{primary}</primary>\n\
             \x20     <monitor>\n\
             \x20       <monitorspec>\n\
             \x20         <connector>Meta-{i}</connector>\n\
             \x20         <vendor>MetaVendor</vendor>\n\
             \x20         <product>MetaVirtualMonitor</product>\n\
             \x20         <serial>0x{i:02x}</serial>\n\
             \x20       </monitorspec>\n\
             \x20       <mode>\n\
             \x20         <width>{w}</width>\n          <height>{h}</height>\n\
             \x20         <rate>60.000</rate>\n\
             \x20       </mode>\n\
             \x20     </monitor>\n\
             \x20   </logicalmonitor>\n",
            scale = options.scale,
        ));
    }
    out.push_str("  </configuration>\n</monitors>\n");
    out
}

pub fn shell_args(wayland_display: &str, options: &DesktopOptions) -> Vec<String> {
    let mut args = vec![
        "--headless".to_owned(),
        "--no-x11".to_owned(),
        format!("--wayland-display={wayland_display}"),
    ];
    for (w, h) in &options.monitors {
        args.push("--virtual-monitor".to_owned());
        args.push(format!("{w}x{h}"));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs() -> Dirs {
        Dirs::new(Path::new("/run/user/1000"), Path::new("/tmp"), "ab12cd34")
    }

    #[test]
    fn dirs_use_the_token_and_split_runtime_from_base() {
        let d = dirs();
        assert_eq!(d.runtime, Path::new("/run/user/1000/gdm-ab12cd34"));
        assert_eq!(d.base, Path::new("/tmp/gdm-ab12cd34"));
        assert_eq!(d.bus_address(), "unix:path=/run/user/1000/gdm-ab12cd34/bus");
        assert!(
            d.extension()
                .ends_with("data/gnome-shell/extensions/gnome-desktop-mcp@dusansimic.dev")
        );
    }

    #[test]
    fn socket_paths_must_fit() {
        assert!(dirs().check_socket_paths().is_ok());
        let long = Dirs::new(
            Path::new(&format!("/{}", "a".repeat(90))),
            Path::new("/tmp"),
            "t",
        );
        assert_eq!(
            long.check_socket_paths().unwrap_err().code(),
            "startup_failed"
        );
    }

    #[test]
    fn env_starts_empty_and_only_has_listed_variables() {
        let outer = |key: &str| match key {
            "PATH" => Some("/usr/bin".to_owned()),
            "LANG" => Some("en_US.UTF-8".to_owned()),
            // Everything below must not reach the children.
            "DBUS_SESSION_BUS_ADDRESS" => Some("unix:path=/run/user/1000/bus".to_owned()),
            "DISPLAY" | "WAYLAND_DISPLAY" | "XAUTHORITY" | "SSH_AUTH_SOCK" | "HOME" => {
                Some("real".to_owned())
            }
            _ => None,
        };
        let env = child_env(outer, &dirs(), &[]);
        assert_eq!(env["PATH"], "/usr/bin");
        assert_eq!(env["HOME"], "/tmp/gdm-ab12cd34/home");
        assert_eq!(env["XDG_RUNTIME_DIR"], "/run/user/1000/gdm-ab12cd34");
        assert_eq!(
            env["DBUS_SESSION_BUS_ADDRESS"],
            "unix:path=/run/user/1000/gdm-ab12cd34/bus"
        );
        assert_eq!(env["GSETTINGS_BACKEND"], "keyfile");
        for leaked in ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", "SSH_AUTH_SOCK"] {
            assert!(!env.contains_key(leaked), "{leaked} leaked");
        }
        let keys: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "DBUS_SESSION_BUS_ADDRESS",
                "GSETTINGS_BACKEND",
                "HOME",
                "LANG",
                "PATH",
                "XDG_CACHE_HOME",
                "XDG_CONFIG_HOME",
                "XDG_CURRENT_DESKTOP",
                "XDG_DATA_HOME",
                "XDG_RUNTIME_DIR",
                "XDG_SESSION_TYPE",
                "XDG_STATE_HOME",
            ]
        );
    }

    #[test]
    fn overrides_win_over_inherited_values() {
        let outer = |key: &str| (key == "LANG").then(|| "de_DE.UTF-8".to_owned());
        let env = child_env(outer, &dirs(), &[("LANG".into(), "C.UTF-8".into())]);
        assert_eq!(env["LANG"], "C.UTF-8");
    }

    #[test]
    fn bus_config_lists_only_the_private_socket_and_service_dir() {
        let xml = bus_config(&dirs());
        assert!(xml.contains("<listen>unix:path=/run/user/1000/gdm-ab12cd34/bus</listen>"));
        assert!(xml.contains("<servicedir>/tmp/gdm-ab12cd34/services</servicedir>"));
        assert_eq!(
            xml.matches("<servicedir>").count(),
            1,
            "no system service dirs"
        );
        assert!(!xml.contains("standard_session_servicedirs"));
    }

    #[test]
    fn allowlist_has_no_keyring_accounts_or_calendar() {
        for name in ALLOWED_SERVICES {
            for banned in [
                "keyring",
                "secret",
                "OnlineAccounts",
                "evolution",
                "Calendar",
            ] {
                assert!(!name.contains(banned), "{name}");
            }
        }
    }

    #[test]
    fn keyfile_enables_the_extension_and_sets_layouts() {
        let text = keyfile(&["rs".into(), "us".into()], false, false);
        assert!(text.contains("enabled-extensions=['gnome-desktop-mcp@dusansimic.dev']"));
        assert!(text.contains("sources=[('xkb', 'rs'), ('xkb', 'us')]"));
        assert!(text.contains("enable-hot-corners=false"));
        // A blinking text cursor would keep the screen from ever being still.
        assert!(text.contains("cursor-blink=false"));
        assert!(text.contains("show-banners=false"));
        assert!(keyfile(&["us".into()], true, false).contains("show-banners=true"));
        assert!(!text.contains("version-validation"));
        assert!(
            text.lines().filter(|l| l.contains('=')).count() <= 10,
            "trimmed"
        );
    }

    #[test]
    fn the_version_check_is_off_only_when_asked() {
        let off = keyfile(&["us".into()], false, true);
        assert!(off.contains("[org/gnome/shell]\n"));
        assert!(off.contains("disable-extension-version-validation=true\n"));
        // It belongs to the Shell group, before the next one starts.
        let shell = off.split("\n\n").next().unwrap();
        assert!(
            shell.contains("disable-extension-version-validation"),
            "{off}"
        );
    }

    #[test]
    fn monitors_are_laid_out_left_to_right_in_logical_pixels() {
        let options = DesktopOptions {
            monitors: vec![(1280, 800), (1024, 768)],
            scale: 2.0,
            ..Default::default()
        };
        assert_eq!(
            options.logical_layout(),
            vec![(0, 0, 640, 400), (640, 0, 512, 384)]
        );
        let xml = monitors_xml(&options);
        assert!(xml.contains("<x>640</x>"));
        assert!(xml.contains("<scale>2</scale>"));
        assert!(xml.contains("<connector>Meta-1</connector>"));
        assert!(xml.contains("<serial>0x01</serial>"));
        assert_eq!(xml.matches("<logicalmonitor>").count(), 2);
    }

    #[test]
    fn fractional_scale_rounds_logical_width_for_placement() {
        let options = DesktopOptions {
            monitors: vec![(1280, 800), (1280, 800)],
            scale: 1.5,
            ..Default::default()
        };
        assert_eq!(options.logical_layout()[1].0, 853);
        assert!(monitors_xml(&options).contains("<scale>1.5</scale>"));
    }

    #[test]
    fn shell_gets_one_virtual_monitor_per_size() {
        let options = DesktopOptions {
            monitors: vec![(1280, 800), (800, 600)],
            ..Default::default()
        };
        assert_eq!(
            shell_args("gdm-x", &options),
            [
                "--headless",
                "--no-x11",
                "--wayland-display=gdm-x",
                "--virtual-monitor",
                "1280x800",
                "--virtual-monitor",
                "800x600"
            ]
        );
    }

    #[test]
    fn variables_that_tie_a_desktop_to_its_own_session_cannot_be_set() {
        let env = |k: &str, v: &str| vec![(k.to_owned(), v.to_owned())];
        assert!(check_env(&env("LANG", "C.UTF-8")).is_ok());
        assert!(check_env(&env("XDG_DATA_DIRS", "/opt/share")).is_ok());
        for name in PROTECTED_ENV {
            let e = check_env(&env(name, "x")).unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{name}");
            assert!(e.to_string().contains(name));
        }
        for bad in [("", "x"), ("A=B", "x"), ("A", "x\0y"), ("A\0", "x")] {
            assert!(check_env(&env(bad.0, bad.1)).is_err(), "{bad:?}");
        }
        let options = DesktopOptions {
            env: env("WAYLAND_DISPLAY", "wayland-0"),
            ..Default::default()
        };
        assert!(options.validate().is_err());
    }

    #[test]
    fn options_are_validated() {
        assert!(DesktopOptions::default().validate().is_ok());
        let bad = [
            DesktopOptions {
                monitors: vec![],
                ..Default::default()
            },
            DesktopOptions {
                monitors: vec![(10, 10)],
                ..Default::default()
            },
            DesktopOptions {
                scale: 0.5,
                ..Default::default()
            },
            DesktopOptions {
                keyboard_layouts: vec![],
                ..Default::default()
            },
            DesktopOptions {
                keyboard_layouts: vec!["us'; evil".into()],
                ..Default::default()
            },
        ];
        for options in bad {
            assert_eq!(
                options.validate().unwrap_err().code(),
                "invalid_argument",
                "{options:?}"
            );
        }
    }
}
