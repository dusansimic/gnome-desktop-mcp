//! Recipes: YAML files that describe a series of steps on a clock, and the runner that
//! plays them on a desktop. Documented for users in `docs/recipes.md`.
//!
//! - [`parse`] reads a file and checks all of it at once ([`Problems`]).
//! - [`timing`] holds the rules of the clock, as pure functions over a [`timing::Clock`].
//! - [`runner`] plays the steps on a clock with an executor; [`exec`] is the executor that
//!   calls the same library functions as the MCP tools.
//! - [`manager`] keeps the runs of a server: start, status, cancel, and which desktop is busy.

use std::time::Duration;

use crate::error::{Error, Result};

pub mod cli;
pub mod duration;
pub mod exec;
pub mod manager;
pub(crate) mod node;
pub mod parse;
pub mod plan;
pub mod problem;
pub mod result;
pub mod runner;
pub mod schema;
pub mod timing;
mod validate;
pub mod vars;

pub use manager::{Run, Runs, Snapshot, StartRequest};
pub use parse::{Options as ParseOptions, parse, parse_with};
pub use problem::{Problem, Problems};
pub use schema::{Action, ActionKind, Recipe, Step};

// ---- limits, as documented in docs/recipes.md ----

/// Steps in a file.
pub const MAX_STEPS: usize = 500;
/// Repeats of the steps.
pub const MAX_REPEATS: u32 = 1000;
/// Steps in a whole run: steps times repeats.
pub const MAX_RUN_STEPS: usize = 10_000;
/// The longest `after`, `at`, `every`, `sleep` and `repeat.every`.
pub const MAX_DELAY: Duration = Duration::from_secs(3600);
/// The longest planned run, not counting how long waits take.
pub const MAX_TOTAL: Duration = Duration::from_secs(3600);
/// The longest `drag` or `move`.
pub const MAX_MOTION: Duration = Duration::from_secs(30);
/// The longest timeout of wait_for and assert: that of the tool.
pub const MAX_WAIT: Duration = crate::desktop::wait::MAX_TIMEOUT;
pub const DEFAULT_WAIT_TIMEOUT: Duration = crate::desktop::wait::DEFAULT_TIMEOUT;
pub const DEFAULT_ASSERT_TIMEOUT: Duration = Duration::from_secs(5);
/// Characters in one `type` step.
pub const MAX_TEXT: usize = 10_000;
/// Finished runs that a server remembers.
pub const MAX_FINISHED_RUNS: usize = 16;

/// Reads a recipe file. Refuses what is not a file, or is too large.
pub fn read_file(path: &std::path::Path) -> Result<String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| Error::InvalidArgument(format!("cannot read {}: {e}", path.display())))?;
    if !meta.is_file() || meta.len() > node::MAX_BYTES as u64 {
        return Err(Error::InvalidArgument(format!(
            "{} is not a file of at most {} bytes",
            path.display(),
            node::MAX_BYTES
        )));
    }
    std::fs::read_to_string(path)
        .map_err(|e| Error::InvalidArgument(format!("cannot read {}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    /// The example of the documentation is a real recipe: it must stay valid.
    #[test]
    fn the_text_editor_example_is_valid() {
        let text = include_str!("../../examples/text-editor.yaml");
        let recipe = super::parse(text, &BTreeMap::new()).unwrap_or_else(|p| panic!("{p}"));
        assert_eq!(recipe.name, "text-editor");
        assert!(recipe.record);
        let given = BTreeMap::from([("message".to_owned(), "Hello".to_owned())]);
        assert!(super::parse(text, &given).is_ok());
    }
}
