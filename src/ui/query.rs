//! What to look for: a query of filters, or the id of an element that was found before.
//!
//! The types derive serde so that recipes (a later phase) can use them as they are.

use serde::{Deserialize, Serialize};

use super::roles::Role;
use super::tree::Filter;
use crate::error::{Error, Result};

/// The most results one search returns.
pub const MAX_RESULTS: usize = 100;
pub const DEFAULT_RESULTS: usize = 20;

/// Filters. An element matches if it passes every filter that is set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    /// A window id from `desktop_status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u64>,
    /// A role as AT-SPI names it, such as `button`, `text`, `label`, `check box`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Part of the accessible name, ignoring case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Part of the text of a text field or label, ignoring case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

fn invalid<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::InvalidArgument(message.into()))
}

impl Query {
    /// Checks the filters and turns them into what the search uses. `include_hidden`
    /// also finds elements that are not showing.
    pub fn compile(&self, include_hidden: bool) -> Result<Filter> {
        for (what, value) in [("name", &self.name), ("text", &self.text)] {
            if value.as_deref() == Some("") {
                return invalid(format!("the {what} filter is empty"));
            }
        }
        let role = match self.role.as_deref() {
            None => None,
            Some(name) => match Role::parse(name) {
                Some(role) => Some(role),
                None => {
                    return invalid(format!(
                        "{name:?} is not a role. Use names such as button, text, label, check box, menu item, list item"
                    ));
                }
            },
        };
        Ok(Filter {
            role,
            name: self.name.as_ref().map(|n| n.to_lowercase()),
            text: self.text.as_ref().map(|t| t.to_lowercase()),
            include_hidden,
        })
    }

    /// A search needs a filter, or it returns the first elements of the tree.
    pub fn validate_for_search(&self) -> Result<()> {
        if self.window_id.is_none()
            && self.role.is_none()
            && self.name.is_none()
            && self.text.is_none()
        {
            return invalid("give at least one of window_id, role, name and text");
        }
        Ok(())
    }

    /// A target that is a query must say something about the element itself. A window
    /// alone matches everything in it.
    pub fn validate_for_target(&self) -> Result<()> {
        if self.role.is_none() && self.name.is_none() && self.text.is_none() {
            return invalid("an element query needs at least one of role, name and text");
        }
        self.compile(false).map(drop)
    }

    /// A short description for messages. It quotes what the caller wrote.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(role) = &self.role {
            parts.push(format!("role {role:?}"));
        }
        if let Some(name) = &self.name {
            parts.push(format!("name {name:?}"));
        }
        if let Some(text) = &self.text {
            parts.push(format!("text {text:?}"));
        }
        if let Some(window) = self.window_id {
            parts.push(format!("in window {window}"));
        }
        if parts.is_empty() {
            "anything".to_owned()
        } else {
            parts.join(", ")
        }
    }
}

/// An element: by the id that a search returned, or by a query that is evaluated when the
/// element is used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Target {
    Id(String),
    Query(Query),
}

impl Target {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Id(id) if id.is_empty() => invalid("the element id is empty"),
            Self::Id(_) => Ok(()),
            Self::Query(query) => query.validate_for_target(),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Id(id) => format!("id {id:?}"),
            Self::Query(query) => query.describe(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindOptions {
    /// Also elements that are not showing.
    pub include_hidden: bool,
    /// At most this many; 1 to [`MAX_RESULTS`].
    pub limit: usize,
}

impl Default for FindOptions {
    fn default() -> Self {
        Self {
            include_hidden: false,
            limit: DEFAULT_RESULTS,
        }
    }
}

impl FindOptions {
    pub fn validate(&self) -> Result<()> {
        if (1..=MAX_RESULTS).contains(&self.limit) {
            Ok(())
        } else {
            invalid(format!("limit must be between 1 and {MAX_RESULTS}"))
        }
    }
}

/// What every path of an application's accessible object starts with. Ids leave it out.
const PATH_PREFIX: &str = "/org/a11y/atspi/accessible/";

/// An element id: the desktop's token, the bus name of the app and the object path. The
/// token keeps an id of one desktop from naming another desktop's element when both
/// happen to have an app with the same bus name.
pub fn format_id(token: &str, bus: &str, path: &str) -> String {
    match path.strip_prefix(PATH_PREFIX) {
        Some(rest) => format!("{token}@{bus}~{rest}"),
        None => format!("{token}@{bus}{path}"),
    }
}

/// The bus name and path of an id made by [`format_id`] with this token.
pub fn parse_id(token: &str, id: &str) -> Option<(String, String)> {
    let rest = id.strip_prefix(token)?.strip_prefix('@')?;
    let at = rest.find(['/', '~'])?;
    let (bus, path) = rest.split_at(at);
    let path = match path.strip_prefix('~') {
        Some(short) => format!("{PATH_PREFIX}{short}"),
        None => path.to_owned(),
    };
    let named = bus.starts_with(':') && bus.len() > 1;
    (named && path.len() > 1 && !path.ends_with('/')).then(|| (bus.to_owned(), path))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn query(value: serde_json::Value) -> Query {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_query_becomes_a_lower_case_filter() {
        let filter = query(json!({"role": "Push Button", "name": "PRESS", "text": "Ab"}))
            .compile(false)
            .unwrap();
        assert_eq!(filter.role, Role::parse("button"));
        assert_eq!(filter.name.as_deref(), Some("press"));
        assert_eq!(filter.text.as_deref(), Some("ab"));
        assert!(!filter.include_hidden);
        assert!(
            query(json!({"name": "x"}))
                .compile(true)
                .unwrap()
                .include_hidden
        );
    }

    #[test]
    fn bad_queries_are_invalid_arguments() {
        for bad in [
            json!({"role": "no such role"}),
            json!({"name": ""}),
            json!({"text": ""}),
        ] {
            assert_eq!(
                query(bad.clone()).compile(false).unwrap_err().code(),
                "invalid_argument",
                "{bad}"
            );
        }
        let message = query(json!({"role": "buton"}))
            .compile(false)
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("\"buton\"") && message.contains("check box"),
            "{message}"
        );
    }

    #[test]
    fn a_search_needs_a_filter_and_a_target_needs_one_about_the_element() {
        assert!(Query::default().validate_for_search().is_err());
        assert!(query(json!({"window_id": 3})).validate_for_search().is_ok());
        assert!(
            query(json!({"window_id": 3}))
                .validate_for_target()
                .is_err()
        );
        assert!(
            query(json!({"role": "button"}))
                .validate_for_target()
                .is_ok()
        );
        assert!(query(json!({"role": "bad"})).validate_for_target().is_err());
        assert!(Target::Id(String::new()).validate().is_err());
        assert!(Target::Id("x".into()).validate().is_ok());
    }

    #[test]
    fn targets_read_as_an_id_or_a_query_and_unknown_keys_are_refused() {
        let id: Target = serde_json::from_value(json!("t@:1.2/a/b")).unwrap();
        assert_eq!(id, Target::Id("t@:1.2/a/b".into()));
        let q: Target = serde_json::from_value(json!({"role": "button", "name": "OK"})).unwrap();
        assert_eq!(
            q,
            Target::Query(Query {
                role: Some("button".into()),
                name: Some("OK".into()),
                ..Default::default()
            })
        );
        assert!(serde_json::from_value::<Target>(json!({"colour": "red"})).is_err());
        // And back, without the filters that are not set.
        assert_eq!(
            serde_json::to_value(&q).unwrap(),
            json!({"role": "button", "name": "OK"})
        );
    }

    #[test]
    fn queries_are_described_with_what_the_caller_wrote() {
        let q = query(json!({"window_id": 4, "role": "button", "name": "OK"}));
        assert_eq!(q.describe(), "role \"button\", name \"OK\", in window 4");
        assert_eq!(Query::default().describe(), "anything");
        assert_eq!(Target::Id("x".into()).describe(), "id \"x\"");
    }

    #[test]
    fn limits_are_checked() {
        assert!(FindOptions::default().validate().is_ok());
        for limit in [0, MAX_RESULTS + 1] {
            let options = FindOptions {
                limit,
                ..Default::default()
            };
            assert!(options.validate().is_err(), "{limit}");
        }
        assert!(
            FindOptions {
                limit: MAX_RESULTS,
                include_hidden: true
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn ids_round_trip_and_belong_to_one_desktop() {
        let id = format_id(
            "ab12cd34",
            ":1.23",
            "/org/a11y/atspi/accessible/d5d407ef_5f9f",
        );
        assert_eq!(id, "ab12cd34@:1.23~d5d407ef_5f9f");
        assert_eq!(
            parse_id("ab12cd34", &id),
            Some((
                ":1.23".into(),
                "/org/a11y/atspi/accessible/d5d407ef_5f9f".into()
            ))
        );
        // A path of another shape is kept whole.
        let odd = format_id("ab12cd34", ":1.2", "/some/other/42");
        assert_eq!(
            parse_id("ab12cd34", &odd),
            Some((":1.2".into(), "/some/other/42".into()))
        );
        assert_eq!(parse_id("ffffffff", &id), None, "another desktop's token");
        for bad in [
            "",
            "ab12cd34",
            "ab12cd34@",
            "ab12cd34@:1.2",
            "ab12cd34@1.2/x",
            "ab12cd34@:/x",
            "ab12cd34@:1.2/",
            "ab12cd34@:1.2~",
        ] {
            assert_eq!(parse_id("ab12cd34", bad), None, "{bad:?}");
        }
    }
}
