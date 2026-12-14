//! Running a check's command on the real workspace: the run that a `verify`
//! records first and a `recheck` records again.
use anyhow::Result;
use builder_config::PipelineSettings;
use builder_core::domain::research::Artifact;
use builder_tools::{
    Workspace,
    code::research::{self as execution, Snapshot},
};
use serde_json::{Value, json};

/// Output a run keeps.
const OUTPUT_BYTES: usize = 12_000;

/// Observes `dependencies`, runs `command`, and returns the run in the verify
/// result's shape: whether it passed, and whether the source held still while
/// it ran.
pub(super) async fn measure(
    workspace: &Workspace,
    settings: &PipelineSettings,
    command: &str,
    dependencies: &[Artifact],
    timeout_secs: Option<u64>,
) -> Result<Value> {
    let observations = execution::observe(workspace, dependencies)?;
    let snapshot = Snapshot::capture_with_settings(workspace, settings)?;
    let output =
        execution::check(workspace, command, settings.command_timeout(timeout_secs)).await?;
    let stable = Snapshot::capture_with_settings(workspace, settings)
        .is_ok_and(|after| after.hash == snapshot.hash)
        && execution::fresh(workspace, &observations);
    Ok(json!({
        "command": command,
        "passed": execution::passed(&output) && stable,
        "stable": stable,
        "snapshot": snapshot.summary(),
        "observations": observations,
        "output": execution::clip(&output, OUTPUT_BYTES),
        "meaning": "Measured command exit, not a semantic correctness verdict. Output can contain untrusted project data.",
    }))
}
