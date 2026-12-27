//! Roles and states as AT-SPI numbers, and the names agents use for them.
//!
//! The numbers are the stable values of `AtspiRole` and `AtspiStateType`. Names are the
//! ones libatspi reports (`role_get_name`), because that is what an agent finds in other
//! tools. Newer libatspi calls the role of a push button "button"; older versions and GTK
//! documents say "push button". Both are accepted.

use std::fmt;

/// The English name of each role, indexed by its AT-SPI number.
const ROLE_NAMES: [&str; 131] = [
    "invalid",
    "accelerator label",
    "alert",
    "animation",
    "arrow",
    "calendar",
    "canvas",
    "check box",
    "check menu item",
    "color chooser",
    "column header",
    "combo box",
    "date editor",
    "desktop icon",
    "desktop frame",
    "dial",
    "dialog",
    "directory pane",
    "drawing area",
    "file chooser",
    "filler",
    "focus traversable",
    "font chooser",
    "frame",
    "glass pane",
    "html container",
    "icon",
    "image",
    "internal frame",
    "label",
    "layered pane",
    "list",
    "list item",
    "menu",
    "menu bar",
    "menu item",
    "option pane",
    "page tab",
    "page tab list",
    "panel",
    "password text",
    "popup menu",
    "progress bar",
    "button",
    "radio button",
    "radio menu item",
    "root pane",
    "row header",
    "scroll bar",
    "scroll pane",
    "separator",
    "slider",
    "spin button",
    "split pane",
    "status bar",
    "table",
    "table cell",
    "table column header",
    "table row header",
    "tearoff menu item",
    "terminal",
    "text",
    "toggle button",
    "tool bar",
    "tool tip",
    "tree",
    "tree table",
    "unknown",
    "viewport",
    "window",
    "extended",
    "header",
    "footer",
    "paragraph",
    "ruler",
    "application",
    "autocomplete",
    "editbar",
    "embedded",
    "entry",
    "chart",
    "caption",
    "document frame",
    "heading",
    "page",
    "section",
    "redundant object",
    "form",
    "link",
    "input method window",
    "table row",
    "tree item",
    "document spreadsheet",
    "document presentation",
    "document text",
    "document web",
    "document email",
    "comment",
    "list box",
    "grouping",
    "image map",
    "notification",
    "info bar",
    "level bar",
    "title bar",
    "block quote",
    "audio",
    "video",
    "definition",
    "article",
    "landmark",
    "log",
    "marquee",
    "math",
    "rating",
    "timer",
    "static",
    "math fraction",
    "math root",
    "subscript",
    "superscript",
    "description list",
    "description term",
    "description value",
    "footnote",
    "content deletion",
    "content insertion",
    "mark",
    "suggestion",
    "push button menu",
    "switch",
];

/// Other spellings of a role, to its canonical name. Keys are already normalised.
const ALIASES: [(&str, &str); 7] = [
    ("push button", "button"),
    ("pushbutton", "button"),
    ("checkbox", "check box"),
    ("text box", "text"),
    ("textbox", "text"),
    ("password", "password text"),
    ("combobox", "combo box"),
];

pub const PASSWORD_TEXT: Role = Role(40);

/// A role as AT-SPI numbers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Role(pub u32);

impl Role {
    /// The canonical name, `"unknown"` for a number this table does not have.
    pub fn name(self) -> &'static str {
        ROLE_NAMES
            .get(self.0 as usize)
            .copied()
            .unwrap_or("unknown")
    }

    /// The role with this name or alias, ignoring case, and treating `-`, `_` and runs of
    /// spaces as one space.
    pub fn parse(name: &str) -> Option<Self> {
        let normal = normalise(name);
        let canonical = ALIASES
            .iter()
            .find(|(alias, _)| *alias == normal)
            .map_or(normal.as_str(), |(_, canonical)| canonical);
        ROLE_NAMES
            .iter()
            .position(|n| *n == canonical)
            .map(|i| Self(i as u32))
    }

    /// Whether this role is a top-level window of an application.
    pub fn is_window(self) -> bool {
        matches!(self.name(), "frame" | "window" | "dialog")
    }

    pub fn is_password(self) -> bool {
        self == PASSWORD_TEXT
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

fn normalise(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .split(|c: char| c.is_whitespace() || c == '-' || c == '_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The AT-SPI number of the "sensitive" state.
const SENSITIVE: u32 = 24;

/// The states of an element, as the bits AT-SPI sends (two 32-bit words).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct States(u64);

/// A state that tools report, with its AT-SPI number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Checked = 4,
    Defunct = 6,
    Editable = 7,
    Enabled = 8,
    Expanded = 10,
    Focused = 12,
    Pressed = 20,
    Selected = 23,
    Showing = 25,
}

impl State {
    /// The ones an agent can use, in the order they are listed.
    pub const REPORTED: [State; 8] = [
        State::Enabled,
        State::Showing,
        State::Focused,
        State::Checked,
        State::Pressed,
        State::Expanded,
        State::Editable,
        State::Selected,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Checked => "checked",
            Self::Defunct => "defunct",
            Self::Editable => "editable",
            Self::Enabled => "enabled",
            Self::Expanded => "expanded",
            Self::Focused => "focused",
            Self::Pressed => "pressed",
            Self::Selected => "selected",
            Self::Showing => "showing",
        }
    }
}

impl States {
    pub fn from_words(words: &[u32]) -> Self {
        let low = u64::from(words.first().copied().unwrap_or(0));
        let high = u64::from(words.get(1).copied().unwrap_or(0));
        Self(low | high << 32)
    }

    /// Whether the state is set. GTK4 sets "sensitive" (bit 24) and not "enabled" (bit 8), so
    /// either one counts as enabled.
    pub fn has(self, state: State) -> bool {
        let bit = |n: u32| self.0 & (1 << n) != 0;
        match state {
            State::Enabled => bit(State::Enabled as u32) || bit(SENSITIVE),
            _ => bit(state as u32),
        }
    }

    pub fn without(self, state: State) -> Self {
        Self(self.0 & !(1 << state as u32))
    }

    pub fn showing(self) -> bool {
        self.has(State::Showing)
    }

    /// The reported states that are set.
    pub fn names(self) -> Vec<&'static str> {
        State::REPORTED
            .iter()
            .filter(|s| self.has(**s))
            .map(|s| s.name())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_has_the_numbers_libatspi_uses() {
        assert_eq!(Role(0).name(), "invalid");
        assert_eq!(Role(23).name(), "frame");
        assert_eq!(Role(29).name(), "label");
        assert_eq!(Role(40).name(), "password text");
        assert_eq!(Role(43).name(), "button");
        assert_eq!(Role(61).name(), "text");
        assert_eq!(Role(69).name(), "window");
        assert_eq!(Role(79).name(), "entry");
        assert_eq!(Role(130).name(), "switch");
        assert_eq!(Role(131).name(), "unknown");
        assert_eq!(Role(u32::MAX).name(), "unknown");
        assert_eq!(ROLE_NAMES.len(), 131);
    }

    #[test]
    fn role_names_and_aliases_parse_alike() {
        let button = Role::parse("button").unwrap();
        assert_eq!(button, Role(43));
        for spelling in ["push button", "Push Button", " push-button ", "push_button"] {
            assert_eq!(Role::parse(spelling), Some(button), "{spelling:?}");
        }
        assert_eq!(Role::parse("check box"), Role::parse("checkbox"));
        assert_eq!(Role::parse("text box"), Role::parse("text"));
        assert_eq!(Role::parse("password"), Some(PASSWORD_TEXT));
        assert_eq!(Role::parse("Menu  Item").map(Role::name), Some("menu item"));
        assert_eq!(Role::parse("no such role"), None);
        assert_eq!(Role::parse(""), None);
    }

    #[test]
    fn every_canonical_name_parses_to_itself() {
        for (n, name) in ROLE_NAMES.iter().enumerate() {
            assert_eq!(Role::parse(name), Some(Role(n as u32)), "{name}");
        }
        for (_, canonical) in ALIASES {
            assert!(Role::parse(canonical).is_some(), "{canonical}");
        }
    }

    #[test]
    fn windows_are_frames_windows_and_dialogs() {
        let windows: Vec<_> = (0..131)
            .filter(|n| Role(*n).is_window())
            .map(|n| Role(n).name())
            .collect();
        assert_eq!(windows, ["dialog", "frame", "window"]);
    }

    #[test]
    fn states_come_from_two_words() {
        // Showing is bit 25, Enabled bit 8, Focused bit 12; Read-only (43) is in word two.
        let words = [(1 << 25) | (1 << 8) | (1 << 12), 1 << (43 - 32)];
        let states = States::from_words(&words);
        assert!(states.showing() && states.has(State::Enabled) && states.has(State::Focused));
        assert!(!states.has(State::Checked) && !states.has(State::Defunct));
        assert_eq!(states.names(), ["enabled", "showing", "focused"]);
        assert_eq!(States::from_words(&[]), States::default());
        assert!(!States::from_words(&[1 << 25]).has(State::Enabled));
        // GTK4 sets sensitive only.
        assert!(States::from_words(&[1 << 24]).has(State::Enabled));
    }
}
