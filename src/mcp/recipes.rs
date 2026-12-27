//! The recipe tools: arguments, results and handlers in one place. The work is done by
//! [`crate::recipe`]; this converts between it and JSON.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rmcp::model::ContentBlock;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::handlers::Cx;
use super::results::Output;
use crate::error::{Error, Result};
use crate::recipe::manager::StartRequest;
use crate::recipe::plan::{InvalidOut, plan};
use crate::recipe::{self};

/// The longest `recipe_status` waits.
pub const MAX_STATUS_WAIT: f64 = 25.0;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecipeValidateArgs {
    /// Path of a recipe file. Give this or `recipe`.
    pub path: Option<String>,
    /// The text of a recipe. Give this or `path`.
    pub recipe: Option<String>,
    /// Values for the variables of the recipe. They replace the values in the file.
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecipeRunArgs {
    /// Path of a recipe file. Give this or `recipe`.
    pub path: Option<String>,
    /// The text of a recipe. Give this or `path`.
    pub recipe: Option<String>,
    /// Values for the variables of the recipe. They replace the values in the file.
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    /// Run on this open desktop. Default: open a new one, and close it when the run ends.
    pub desktop_id: Option<String>,
    /// Absolute path of a folder for the files of the run. It must not hold a former run.
    /// Default: a new folder in the Videos directory.
    pub output_dir: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecipeStatusArgs {
    /// Id from recipe_run.
    pub run_id: String,
    /// Seconds to wait for the run to end, 0 to 25. Default 0.
    #[serde(default)]
    #[schemars(range(min = 0, max = 25))]
    pub wait: f64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecipeCancelArgs {
    /// Id from recipe_run.
    pub run_id: String,
}

/// The text of the recipe: from the file, or as given.
fn source(path: Option<&str>, inline: Option<&str>) -> Result<String> {
    match (path, inline) {
        (Some(_), Some(_)) => Err(Error::InvalidArgument(
            "give path or recipe, not both".into(),
        )),
        (None, None) => Err(Error::InvalidArgument("give path or recipe".into())),
        (None, Some(text)) => Ok(text.to_owned()),
        (Some(path), None) => recipe::read_file(&PathBuf::from(path)),
    }
}

/// A recipe may say `mode: live` only if the server was started with `--allow-live`.
fn permissions(cx: &Cx) -> recipe::ParseOptions {
    recipe::ParseOptions {
        allow_live: cx.registry.live_policy().is_allowed(),
    }
}

pub async fn recipe_validate(cx: Cx, args: RecipeValidateArgs) -> Result<Output> {
    let text = source(args.path.as_deref(), args.recipe.as_deref())?;
    Ok(
        match recipe::parse_with(&text, &args.vars, &permissions(&cx)) {
            Ok(recipe) => Output::data(&plan(&recipe)),
            Err(problems) => Output::data(&InvalidOut {
                valid: false,
                problems: problems.0,
            }),
        },
    )
}

#[derive(Debug, Serialize)]
pub struct RunStartedOut {
    pub run_id: String,
    pub status: &'static str,
    pub output_dir: String,
}

pub async fn recipe_run(cx: Cx, args: RecipeRunArgs) -> Result<Output> {
    let text = source(args.path.as_deref(), args.recipe.as_deref())?;
    let out = match args.output_dir {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            if !dir.is_absolute() {
                return Err(Error::InvalidArgument(
                    "output_dir must be an absolute path".into(),
                ));
            }
            Some(dir)
        }
        None => None,
    };
    let recipe = recipe::parse_with(&text, &args.vars, &permissions(&cx))
        .map_err(|problems| Error::InvalidRecipe(problems.to_string()))?;
    let run = cx.runs.start(StartRequest {
        recipe,
        desktop_id: args.desktop_id,
        out,
        observer: None,
    })?;
    Ok(Output::data(&RunStartedOut {
        run_id: run.id.clone(),
        status: run.status().name(),
        output_dir: run.dir.display().to_string(),
    }))
}

pub async fn recipe_status(cx: Cx, args: RecipeStatusArgs) -> Result<Output> {
    if !(args.wait.is_finite() && (0.0..=MAX_STATUS_WAIT).contains(&args.wait)) {
        return Err(Error::InvalidArgument(
            "wait must be between 0 and 25 seconds".into(),
        ));
    }
    let run = cx.runs.get(&args.run_id)?;
    if args.wait > 0.0 {
        run.wait_finished(Duration::from_secs_f64(args.wait)).await;
    }
    let snapshot = run.snapshot();
    // The picture of the screen at the failure, so that an agent sees why it failed.
    let mut after = Vec::new();
    if let Some(file) = snapshot
        .failure
        .as_ref()
        .and_then(|f| f.screenshot.as_ref())
        && let Ok(bytes) = std::fs::read(run.dir.join(file))
    {
        after.push(ContentBlock::image(STANDARD.encode(bytes), "image/png"));
    }
    Ok(Output::with_content(&snapshot, Vec::new(), after))
}

pub async fn recipe_cancel(cx: Cx, args: RecipeCancelArgs) -> Result<Output> {
    let snapshot = cx.runs.cancel(&args.run_id).await?;
    Ok(Output::data(&snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_one_source_is_needed() {
        assert!(source(None, None).is_err());
        assert!(source(Some("a"), Some("b")).is_err());
        assert_eq!(source(None, Some("x")).unwrap(), "x");
    }

    #[test]
    fn a_missing_file_is_an_invalid_argument() {
        let e = source(Some("/nonexistent/recipe.yaml"), None).unwrap_err();
        assert_eq!(e.code(), "invalid_argument");
    }
}
