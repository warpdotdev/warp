use std::path::{Component, PathBuf};

use anyhow::bail;

/// A hook directory inside a repository: relative, with no parent, root, or prefix components.
/// `.` is the repository root.
pub fn hook_repository_path(path: &str) -> anyhow::Result<PathBuf> {
    if path.is_empty() || path.trim() != path || path.contains('\0') {
        bail!("hook directory {path:?} is not an unambiguous relative path");
    }
    let path = PathBuf::from(path);
    if path
        .components()
        .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        bail!(
            "hook directory {} must stay within its repository",
            path.display()
        );
    }
    Ok(path)
}
