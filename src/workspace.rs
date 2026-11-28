//! Workspace discovery, including transparent sharing from Git linked worktrees.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use crate::store::StoreError;

const TODOGRAPH_DIR: &str = ".agents/todograph";

/// The `.agents/todograph` directory below an explicit project directory.
#[must_use]
pub fn project_workspace_dir(project: &Path) -> PathBuf {
    project.join(TODOGRAPH_DIR)
}

/// Resolves an automatic workspace for reads and MCP. A linked worktree uses the main
/// worktree's workspace even when that directory does not exist yet. Outside a linked worktree,
/// the nearest existing ancestor workspace wins, with `start` as the initialization fallback.
pub fn resolve_workspace_dir(start: &Path) -> Result<PathBuf, StoreError> {
    if let Some(primary) = linked_worktree_primary(start)? {
        return Ok(project_workspace_dir(&primary));
    }
    Ok(find_local_workspace_dir(start).unwrap_or_else(|| project_workspace_dir(start)))
}

/// Resolves the directory that automatic `init` creates. Only linked worktrees redirect it;
/// elsewhere `init` keeps operating below the current directory.
pub fn init_workspace_dir(start: &Path) -> Result<PathBuf, StoreError> {
    Ok(linked_worktree_primary(start)?.map_or_else(
        || project_workspace_dir(start),
        |primary| project_workspace_dir(&primary),
    ))
}

/// Finds the automatic workspace only when it exists. Linked worktrees consider the main
/// worktree instead of a workspace private to the linked checkout.
pub fn find_workspace_dir(start: &Path) -> Result<Option<PathBuf>, StoreError> {
    if let Some(primary) = linked_worktree_primary(start)? {
        let workspace = project_workspace_dir(&primary);
        return Ok(workspace.is_dir().then_some(workspace));
    }
    Ok(find_local_workspace_dir(start))
}

fn find_local_workspace_dir(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .map(project_workspace_dir)
        .find(|candidate| candidate.is_dir())
}

/// Returns the main worktree when `start` belongs to a linked worktree. Standard linked-worktree
/// metadata also identifies the main worktree when the Git executable is unavailable.
fn linked_worktree_primary(start: &Path) -> Result<Option<PathBuf>, StoreError> {
    let marker = linked_worktree_marker(start);
    let linked_admin = match &marker {
        WorktreeMarker::Linked(admin) => Some(admin),
        WorktreeMarker::NotLinked | WorktreeMarker::Unusable(_) => None,
    };
    let output = Command::new("git")
        .arg("-C")
        .arg(start)
        .args(["worktree", "list", "--porcelain", "-z"])
        .output();
    if let Ok(output) = output
        && output.status.success()
    {
        let primary = primary_from_git(start, &output.stdout);
        if primary.is_some() || linked_admin.is_none() {
            return Ok(primary);
        }
    }
    match marker {
        WorktreeMarker::Linked(admin) => primary_from_metadata(start, &admin).map(Some),
        WorktreeMarker::Unusable(reason) => Err(StoreError::WorkspaceResolution {
            start: start.to_path_buf(),
            reason,
        }),
        WorktreeMarker::NotLinked => Ok(None),
    }
}

/// Parses Git's worktree records. The first record names the main worktree; `-z` keeps paths
/// unquoted and unambiguous.
fn primary_from_git(start: &Path, output: &[u8]) -> Option<PathBuf> {
    let mut worktrees = output
        .split(|byte| *byte == 0)
        .filter_map(|field| field.strip_prefix(b"worktree "))
        .map(|path| path_from_bytes(path.to_vec()))
        .filter_map(|path| fs::canonicalize(path).ok());
    let primary = worktrees.next()?;
    let start = fs::canonicalize(start).ok()?;
    let current = worktrees
        .filter(|path| start.starts_with(path))
        .max_by_key(|path| path.components().count());
    let current = match current {
        // The main worktree can contain nested worktrees, so select the deepest containing root.
        Some(current) => current,
        None if start.starts_with(&primary) => primary.clone(),
        None => return None,
    };
    (current != primary).then_some(primary)
}

enum WorktreeMarker {
    NotLinked,
    Linked(PathBuf),
    Unusable(String),
}

/// Finds linked-worktree administrative metadata without invoking Git. A primary worktree with a
/// separate Git directory has no `commondir` and is not below `worktrees`, so it keeps local
/// discovery. Once a marker identifies a linked worktree, missing metadata stays an error.
fn linked_worktree_marker(start: &Path) -> WorktreeMarker {
    for root in start.ancestors() {
        let marker = root.join(".git");
        if marker.is_dir() {
            return WorktreeMarker::NotLinked;
        }
        if !marker.is_file() {
            continue;
        }
        let text = match fs::read_to_string(&marker) {
            Ok(text) => text,
            Err(error) => {
                return WorktreeMarker::Unusable(format!(
                    "cannot read Git marker `{}`: {error}",
                    marker.display()
                ));
            },
        };
        let gitdir = text
            .trim()
            .strip_prefix("gitdir:")
            .map(str::trim)
            .filter(|gitdir| !gitdir.is_empty());
        let Some(gitdir) = gitdir else {
            return WorktreeMarker::Unusable(format!(
                "Git marker `{}` does not contain a gitdir path",
                marker.display()
            ));
        };
        let admin = root.join(gitdir);
        let is_worktree_admin = admin
            .parent()
            .is_some_and(|parent| parent.file_name().is_some_and(|name| name == "worktrees"));
        if is_worktree_admin || admin.join("commondir").is_file() {
            return WorktreeMarker::Linked(admin);
        }
        return WorktreeMarker::NotLinked;
    }
    WorktreeMarker::NotLinked
}

/// Standard worktrees keep the common directory at `<main>/.git`. Layouts that do not identify
/// the main checkout this way require Git or an explicit `--dir`, never a private fallback.
fn primary_from_metadata(start: &Path, admin: &Path) -> Result<PathBuf, StoreError> {
    let resolve = |reason: String| StoreError::WorkspaceResolution {
        start: start.to_path_buf(),
        reason,
    };
    let common = fs::read_to_string(admin.join("commondir"))
        .map_err(|error| resolve(format!("cannot read worktree commondir: {error}")))?;
    let common = fs::canonicalize(admin.join(common.trim()))
        .map_err(|error| resolve(format!("cannot resolve worktree commondir: {error}")))?;
    if common.file_name().is_some_and(|name| name == ".git")
        && let Some(primary) = common.parent()
    {
        return Ok(primary.to_path_buf());
    }
    Err(resolve(format!(
        "common Git directory `{}` does not identify the main worktree; Git metadata resolution \
         also failed",
        common.display()
    )))
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    OsString::from_vec(bytes).into()
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    String::from_utf8_lossy(&bytes).into_owned().into()
}
