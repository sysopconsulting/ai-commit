//! Test helpers: hermetic git repositories.
//!
//! Every git process goes through `git::git_cmd`, which under `cfg(test)`
//! ignores the developer's global and system git config (signing, hooksPath,
//! diff drivers), so tests behave the same on every machine.

use std::fs;
use std::path::Path;
use tempfile::{TempDir, tempdir};

/// Run git in `dir`, panic with stderr on failure, return stdout.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = crate::git::git_cmd(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("failed to spawn git");
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// Write `content` to `dir/name`, creating parent directories.
pub fn write(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

/// Write and stage a file with `lines` numbered lines.
pub fn stage_lines(dir: &Path, name: &str, lines: usize) {
    let content: String = (0..lines)
        .map(|i| format!("line {i} of {name}\n"))
        .collect();
    write(dir, name, &content);
    git(dir, &["add", "--", name]);
}

/// A fresh repository on `main` with one commit (README.md).
pub fn init_repo() -> TempDir {
    let dir = tempdir().expect("failed to create temp dir");
    let path = dir.path();
    git(path, &["init", "-q", "-b", "main"]);
    git(path, &["config", "user.email", "test@example.com"]);
    git(path, &["config", "user.name", "Test User"]);
    write(path, "README.md", "# Test\n");
    git(path, &["add", "README.md"]);
    git(path, &["commit", "-q", "-m", "init"]);
    dir
}
