//! Two-phase validation and checkpointed application of worktree changes back
//! into the parent workspace.

use super::{
    ApplyOutcome, ChangedFile, FileChangeKind, IsolatedWorktree, WorktreeError,
    WorktreeFileCheckpoint,
    git::{resolve_head, short_sha},
    safety::{
        ensure_within_size_cap, validate_path_no_symlinks, validate_safe_relative_path,
        validate_worktree_regular_file,
    },
};
use anyhow::Result;
use std::fs;

impl IsolatedWorktree {
    /// Apply all changes captured in this worktree back to the parent
    /// repository through `workspace`, which must be the parent workspace.
    ///
    /// The apply has two phases. First every touched file is validated, and
    /// nothing is written until all of them pass: drift, path confinement
    /// (symlinks, `..`, absolute and protected paths), the workspace's own
    /// policy and size cap, and the `PreToolUse` hooks, which see each file as
    /// the `write_file` call it amounts to. Any refusal leaves the parent
    /// untouched and the error lists every file refused.
    ///
    /// Then each file is written on its own: its pre-apply backup is taken,
    /// its content is written through temp-and-rename, and its undo record is
    /// passed to `record` before the next file starts, so a crash partway
    /// leaves a record for every file already changed. If a write or `record`
    /// fails the apply stops there; nothing is rolled back.
    pub async fn apply_to_parent(
        &self,
        workspace: &builder_tools::Workspace,
        record: &mut dyn FnMut(&WorktreeFileCheckpoint) -> Result<()>,
    ) -> ApplyOutcome {
        let mut outcome = ApplyOutcome::default();
        let changes = match self.changed_files() {
            Ok(changes) => changes,
            Err(error) => {
                outcome.error = Some(error);
                return outcome;
            }
        };
        if changes.is_empty() {
            return outcome;
        }
        let planned = match self.validate_all(&changes, workspace).await {
            Ok(planned) => planned,
            Err(error) => {
                outcome.error = Some(error);
                return outcome;
            }
        };
        for (file, workspace_path) in changes.into_iter().zip(planned) {
            let checkpoint =
                match self.apply_file(&file, &workspace_path, workspace, &mut outcome.warnings) {
                    Ok(checkpoint) => checkpoint,
                    Err(error) => {
                        outcome.error =
                            Some(error.context(format!("Failed to apply `{}`", file.path)));
                        break;
                    }
                };
            let recorded = record(&checkpoint);
            let path = file.path.clone();
            outcome.applied.push(file);
            if let Err(error) = recorded {
                outcome.error = Some(error.context(format!(
                    "`{path}` was applied but its undo record could not be saved, so /undo will not restore it"
                )));
                break;
            }
        }
        outcome
    }

    /// Check every change before any is applied, and return each file's path
    /// relative to the parent workspace root, which is the path its undo
    /// record uses. A moved parent `HEAD` refuses everything at once; any
    /// other refusal is collected per file so all of them are reported.
    async fn validate_all(
        &self,
        changes: &[ChangedFile],
        workspace: &builder_tools::Workspace,
    ) -> Result<Vec<String>> {
        let parent_head = resolve_head(&self.repo_root)?;
        if parent_head != self.base_commit {
            return Err(WorktreeError::ParentDrift {
                path: "HEAD".into(),
                reason: format!(
                    "parent HEAD moved from {} to {}",
                    short_sha(&self.base_commit),
                    short_sha(&parent_head)
                ),
            }
            .into());
        }

        let mut workspace_paths = Vec::with_capacity(changes.len());
        let mut refused = Vec::new();
        for file in changes {
            match self.validate_file(file, workspace).await {
                Ok(workspace_path) => workspace_paths.push(workspace_path),
                Err(error) => refused.push((file.path.clone(), error)),
            }
        }
        if refused.is_empty() {
            Ok(workspace_paths)
        } else {
            Err(WorktreeError::Refused(refused).into())
        }
    }

    /// Everything that can be known about one change before it is applied.
    /// Returns the file's path relative to the parent workspace root.
    async fn validate_file(
        &self,
        file: &ChangedFile,
        workspace: &builder_tools::Workspace,
    ) -> Result<String> {
        validate_safe_relative_path(&file.path)?;
        validate_path_no_symlinks(&self.repo_root, &file.path, "parent")?;
        let parent_file = self.repo_root.join(&file.path);
        // A change outside the workspace root could not be undone.
        let workspace_path = parent_file
            .strip_prefix(workspace.root())
            .map_err(|_| WorktreeError::UnsafePath {
                path: file.path.clone(),
                reason: "outside the parent workspace, so /undo could not cover it".into(),
            })?
            .to_string_lossy()
            .replace('\\', "/");
        // The workspace's own containment and protected-path policy.
        workspace.validate_restore_target(&workspace_path)?;

        let mut hook_content = String::new();
        match file.kind {
            FileChangeKind::Added => {
                if parent_file.symlink_metadata().is_ok() {
                    return Err(WorktreeError::ParentDrift {
                        path: file.path.clone(),
                        reason: "file already exists in parent workspace".into(),
                    }
                    .into());
                }
            }
            FileChangeKind::Modified | FileChangeKind::Deleted => {
                self.verify_parent_matches_baseline(&file.path, &parent_file)?;
                // The backup that precedes the change is bounded.
                ensure_within_size_cap(&parent_file, "parent file")?;
            }
        }
        if file.kind != FileChangeKind::Deleted {
            validate_worktree_regular_file(&self.worktree_path, &file.path)?;
            let source = self.worktree_path.join(&file.path);
            ensure_within_size_cap(&source, "worktree file")?;
            hook_content = String::from_utf8_lossy(&fs::read(&source).map_err(WorktreeError::Io)?)
                .into_owned();
        }
        // A deletion is gated as the write that empties the file.
        workspace
            .gate(&builder_tools::Action::WriteFile {
                path: workspace_path.clone(),
                content: hook_content,
            })
            .await?;
        Ok(workspace_path)
    }

    /// Apply one validated change to the parent and return its undo record.
    /// Fails without changing the file when the backup or the write fails.
    /// Matching the child's file mode is best effort: when it cannot be set the
    /// content is still applied and the failure is added to `warnings`.
    fn apply_file(
        &self,
        file: &ChangedFile,
        workspace_path: &str,
        workspace: &builder_tools::Workspace,
        warnings: &mut Vec<String>,
    ) -> Result<WorktreeFileCheckpoint> {
        // Re-verify parent symlink invariants immediately before mutation.
        validate_path_no_symlinks(&self.repo_root, &file.path, "parent")?;
        let parent_file = self.repo_root.join(&file.path);
        let worktree_file = self.worktree_path.join(&file.path);
        let backup = match file.kind {
            FileChangeKind::Added => None,
            FileChangeKind::Modified | FileChangeKind::Deleted => {
                Some(workspace.create_file_backup(workspace_path)?)
            }
        };
        let after_sha256 = match file.kind {
            FileChangeKind::Added | FileChangeKind::Modified => {
                let bytes = fs::read(&worktree_file).map_err(WorktreeError::Io)?;
                warnings.extend(workspace.restore_file_bytes(workspace_path, &bytes)?);
                let permissions = fs::metadata(&worktree_file).map(|meta| meta.permissions());
                if let Err(error) =
                    permissions.and_then(|mode| fs::set_permissions(&parent_file, mode))
                {
                    warnings.push(format!(
                        "`{}` was applied but its file mode could not be matched to the worktree's: {error}",
                        file.path
                    ));
                }
                Some(builder_core::domain::memory::digest(&bytes))
            }
            FileChangeKind::Deleted => {
                workspace.remove_created_file(workspace_path)?;
                None
            }
        };
        // The parent has not read this content, so it must not count as observed.
        workspace.forget_observed(&parent_file);
        let (backup_path, before_sha256) = match backup {
            Some((path, sha)) => (Some(path), Some(sha)),
            None => (None, None),
        };
        Ok(WorktreeFileCheckpoint {
            path: workspace_path.to_owned(),
            existed: backup_path.is_some(),
            backup_path,
            before_sha256,
            after_sha256,
        })
    }
}
