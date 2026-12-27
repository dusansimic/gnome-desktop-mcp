//! JSON Schemas of tool arguments. Short on purpose: every tool costs the agent context.

use std::sync::Arc;

use rmcp::model::JsonObject;
use schemars::generate::SchemaSettings;
use schemars::transform::RecursiveTransform;
use schemars::{JsonSchema, Schema};

/// Removes what only adds weight for the agent.
fn trim(schema: &mut Schema) {
    // `format: double` and the like say nothing the type does not.
    schema.remove("format");
    schema.remove("title");
    // An `Option` field is already optional; a null value would only invite errors.
    if let Some(serde_json::Value::Array(types)) = schema.get("type").cloned() {
        let kept: Vec<_> = types.into_iter().filter(|t| t != "null").collect();
        match kept.as_slice() {
            [one] => schema.insert("type".into(), one.clone()),
            _ => schema.insert("type".into(), kept.into()),
        };
    }
}

/// The input schema of a tool: one flat object with `additionalProperties: false`, no
/// `$ref`s, and `Option` fields that are plain optional properties (not `["x", "null"]`).
pub fn input<T: JsonSchema>() -> Arc<JsonObject> {
    let settings = SchemaSettings::draft2020_12()
        .with(|s| {
            s.inline_subschemas = true;
        })
        .with_transform(RecursiveTransform(trim));
    let schema = settings.into_generator().into_root_schema_for::<T>();
    let serde_json::Value::Object(mut object) =
        serde_json::to_value(schema).expect("a schema serialises")
    else {
        panic!("a tool input is an object");
    };
    object.remove("$schema");
    assert_eq!(
        object.get("type"),
        Some(&serde_json::json!("object")),
        "a tool input must be an object"
    );
    Arc::new(object)
}
