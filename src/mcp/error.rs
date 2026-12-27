//! Tool failures: a stable code, what went wrong, and what to try next.

use serde::Serialize;
use serde_json::{Value, json};

use crate::error::Error;

/// The structured content of a result with `isError: true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolError {
    pub code: String,
    pub message: String,
    /// The next step to try.
    pub hint: String,
}

impl From<&Error> for ToolError {
    fn from(error: &Error) -> Self {
        Self {
            code: error.code().to_owned(),
            message: error.to_string(),
            hint: hint(error.code()).to_owned(),
        }
    }
}

impl ToolError {
    pub fn to_json(&self) -> Value {
        json!({ "code": self.code, "message": self.message, "hint": self.hint })
    }

    /// For clients that only show the text of a result.
    pub fn to_text(&self) -> String {
        format!("{}: {} Next: {}", self.code, self.message, self.hint)
    }
}

/// The next step for each code. Stays here, next to the tool names it mentions.
pub fn hint(code: &str) -> &'static str {
    match code {
        "unknown_desktop" => {
            "Call desktop_open to get a desktop_id; ids are lost when the server restarts."
        }
        "desktop_closed" => {
            "The desktop has ended, for example because its Shell crashed. Call desktop_close to free it, then desktop_open for a new one. On a live desktop it means that the user pressed stop in the top bar or locked the screen: ask the user before you open it again."
        }
        "desktop_locked" => {
            "Ask the user to unlock the screen, then call desktop_close and desktop_open again. Never try to unlock it yourself."
        }
        "live_not_allowed" => {
            "Live mode is off. Only the user can turn it on, by starting the server with `gnome-desktop-mcp serve --allow-live`. Do not add the flag yourself and do not look for a way around it: use an isolated desktop, or ask the user."
        }
        "live_already_open" => {
            "Only one live desktop can be open at a time. Use the open one, or call desktop_close on it first."
        }
        "monitors_changed" => {
            "A monitor was plugged in or out, or its scale or layout changed. Call desktop_close, then desktop_open again, so that coordinates match the new layout."
        }
        "accessibility_off" => {
            "ui_find cannot see widgets while accessibility is off. Screenshots and input still work. Ask the user to turn it on (Settings, Accessibility) and to restart the apps. Do not change the setting yourself."
        }
        "too_many_desktops" => {
            "Call desktop_close on a desktop you no longer need, then try again."
        }
        "startup_failed" => {
            "Read the log lines in the message. Run `gnome-desktop-mcp doctor` on the machine to check what is missing."
        }
        "cancelled" => "The call was cancelled before it finished; nothing needs cleaning up.",
        "out_of_bounds" => {
            "Call desktop_status for the monitor sizes, or take a screenshot and pass its shot_id with pixels of the image."
        }
        "pointer_mismatch" => {
            "Take a screenshot to see what is on screen, then try the move again."
        }
        "invalid_key" => {
            "Use key names such as Return, Escape, Tab, F5, or chords such as ctrl+shift+s."
        }
        "key_unavailable" => {
            "Use type_text with method paste, which does not need the key on the layout. On a live desktop method auto never pastes, because the clipboard is the user's: ask the user first."
        }
        "clipboard_failed" => {
            "Click a text field so it has focus, then try again, or use method keys."
        }
        "clipboard_would_be_lost" => {
            "Nothing was changed. Use method keys (it needs characters of the active layout), or ask the user to copy the content elsewhere or clear the clipboard first."
        }
        "capture_failed" => {
            "Try again. If it keeps failing, call desktop_status to see if the desktop is still alive."
        }
        "unknown_shot" => "Take a new screenshot; only the 32 newest are remembered.",
        "window_not_found" => "Call desktop_status to list the windows.",
        "desktop_busy" => {
            "A recipe runs on this desktop. Call recipe_status to watch it, or recipe_cancel to stop it. Reading tools such as screenshot and ui_find still work."
        }
        "invalid_recipe" => {
            "Fix the problems in the message, one per line with the step and the line number, and try again. recipe_validate lists them without running anything."
        }
        "unknown_run" => {
            "Run ids are lost when the server restarts, and only the 16 newest finished runs are kept. The files of a run stay in its output folder."
        }
        "assertion_failed" => {
            "Read the failure screenshot in recipe_status, or the one in the output folder, to see what the screen showed."
        }
        "step_late" => {
            "Give the step more time (a later at, a longer after or every), or use on_late: run."
        }
        "recording_active" => {
            "Call record_stop for the running recording of this monitor, or record another monitor."
        }
        "unknown_recording" => {
            "Call desktop_status to list recordings that were not collected yet."
        }
        "file_exists" => "Choose another path, or leave out path to get a new file name.",
        "app_not_found" => {
            "Use a desktop file id such as org.gnome.TextEditor, or start the program with command."
        }
        "launch_failed" => {
            "Check the command or the desktop file. The log file of the app may say more."
        }
        "accessibility_failed" => {
            "Call desktop_status to see if the desktop is still alive. Apps that do not support accessibility cannot be searched; use screenshots and coordinates for them."
        }
        "element_not_found" => {
            "Call ui_find with fewer filters to see what the window has, or take a screenshot. A widget that is not on screen is only found with include_hidden."
        }
        "element_ambiguous" => {
            "Add a window_id, role or more of the name to the query, or use the id of one candidate from ui_find."
        }
        "element_gone" => "Call ui_find again for a new id. Ids last only while the widget exists.",
        "element_not_clickable" => {
            "Call screenshot to see why. Scroll it into view, close what covers it, or activate its window with window_activate; then try again."
        }
        "extension_failed" => "Call desktop_status. If that says desktop_closed, the Shell died.",
        "invalid_argument" => {
            "Fix the argument named in the message. The input schema of the tool lists what is allowed."
        }
        "timeout" => {
            "Try again. If it keeps timing out, call desktop_status to see if the desktop is still alive."
        }
        "dbus_error" | "io_error" => {
            "Try again. If it keeps failing, call desktop_status to see if the desktop is still alive."
        }
        _ => "Call desktop_status to see the state of the desktop.",
    }
}

/// Makes a serde error readable for an agent: it names the field, and drops the position
/// in the JSON text, which means nothing to a caller of a tool.
pub fn clean_serde_message(message: &str) -> String {
    match message.rfind(" at line ") {
        Some(at)
            if message[at..]
                .split_whitespace()
                .all(|w| matches!(w, "at" | "line" | "column") || w.parse::<u64>().is_ok()) =>
        {
            message[..at].to_owned()
        }
        _ => message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_has_a_hint_of_its_own() {
        let generic = hint("no-such-code");
        for (error, code) in crate::error::examples() {
            let hint = hint(code);
            assert_ne!(hint, generic, "{code} has only the generic hint");
            assert!(hint.ends_with('.'), "{code}: {hint}");
            let tool_error = ToolError::from(&error);
            assert_eq!(tool_error.code, code);
            assert_eq!(tool_error.message, error.to_string());
            assert_eq!(tool_error.hint, hint);
        }
    }

    #[test]
    fn the_hints_that_matter_most_name_the_next_tool() {
        assert!(hint("unknown_desktop").contains("desktop_open"));
        let closed = hint("desktop_closed");
        assert!(closed.contains("desktop_close") && closed.contains("desktop_open"));
        assert!(hint("too_many_desktops").contains("desktop_close"));
    }

    #[test]
    fn an_error_is_json_and_text() {
        let e = ToolError::from(&Error::UnknownDesktop("d-1".into()));
        assert_eq!(
            e.to_json(),
            json!({
                "code": "unknown_desktop",
                "message": "there is no desktop \"d-1\"",
                "hint": hint("unknown_desktop"),
            })
        );
        let text = e.to_text();
        assert!(text.starts_with("unknown_desktop: there is no desktop"));
        assert!(text.contains("Next: Call desktop_open"));
    }

    #[test]
    fn serde_messages_lose_their_position() {
        assert_eq!(
            clean_serde_message("missing field `x` at line 1 column 42"),
            "missing field `x`"
        );
        assert_eq!(
            clean_serde_message("unknown field `y`, expected one of `x`, `y2` at line 1 column 9"),
            "unknown field `y`, expected one of `x`, `y2`"
        );
        // A message that only looks similar stays whole.
        assert_eq!(
            clean_serde_message("invalid value: the text \"at line breaks\""),
            "invalid value: the text \"at line breaks\""
        );
        assert_eq!(clean_serde_message("plain"), "plain");
    }
}
