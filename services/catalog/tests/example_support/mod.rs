//! The committed examples of requests and answers.

use std::path::PathBuf;

use serde_json::Value;

/// Compares a body with its committed example in a directory of `docs/examples`. `UPDATE_EXAMPLES=1` writes the file instead.
#[expect(
    clippy::disallowed_methods,
    reason = "the switch belongs to the test run and is not process configuration"
)]
pub(crate) fn assert_example(
    directory: &str,
    name: &str,
    body: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples")
        .join(directory)
        .join(format!("{name}.json"));
    let rendered = format!("{}\n", serde_json::to_string_pretty(body)?);
    if std::env::var("UPDATE_EXAMPLES").is_ok() {
        std::fs::write(&path, &rendered)?;
    }
    assert_eq!(
        std::fs::read_to_string(&path)?,
        rendered,
        "{name}: run the test with UPDATE_EXAMPLES=1 and review the change"
    );
    Ok(())
}
