use std::fs;
use std::path::{Path, PathBuf};

use super::STATE_DIR;

/// FNV-1a, used for stable namespace hashes independent of the Rust version.
struct Fnv1a(u64);

impl Fnv1a {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

/// Stable namespace for a project path and git branch.
///
/// Two worktrees or two branches of the same repository hash differently, and
/// repeated calls with the same inputs are identical.
pub fn namespace_for(project_root: &Path, branch: Option<&str>) -> String {
    let canonical = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let mut hash = Fnv1a::new();
    hash.write(canonical.to_string_lossy().as_bytes());
    if let Some(branch) = branch {
        hash.write(b"\0");
        hash.write(branch.as_bytes());
    }
    format!("{:016x}", hash.finish())
}

/// Detects the current git branch, falling back to `git rev-parse`.
pub fn detect_branch(project_root: &Path) -> Option<String> {
    read_git_head(project_root).or_else(|| git_branch(project_root))
}

fn read_git_head(project_root: &Path) -> Option<String> {
    let dot_git = project_root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let contents = fs::read_to_string(&dot_git).ok()?;
        let path = contents.trim().strip_prefix("gitdir:")?.trim();
        let path = PathBuf::from(path);
        if path.is_absolute() {
            path
        } else {
            project_root.join(path)
        }
    } else {
        return None;
    };

    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref:") {
        let reference = reference.trim();
        return reference
            .strip_prefix("refs/heads/")
            .map(str::to_string)
            .or_else(|| Some(reference.to_string()));
    }
    // Detached HEAD: use the short commit id so the namespace stays distinct.
    (!head.is_empty()).then(|| head.chars().take(12).collect())
}

fn git_branch(project_root: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!branch.is_empty() && branch != "HEAD").then_some(branch)
}

/// Path of the namespace state file.
pub fn state_path(project_root: &Path, namespace: &str) -> PathBuf {
    project_root
        .join(STATE_DIR)
        .join(format!("{namespace}.json"))
}

/// Path of the namespace SQLite fallback database.
pub fn sqlite_path(project_root: &Path, namespace: &str) -> PathBuf {
    project_root
        .join(STATE_DIR)
        .join(format!("{namespace}.sqlite"))
}
