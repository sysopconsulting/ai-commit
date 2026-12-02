use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A `git` command. Under `cfg(test)` the developer's global and system git
/// config are ignored so tests are hermetic.
fn base_git() -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new("git");
    #[cfg(test)]
    {
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        cmd.env("GIT_CONFIG_GLOBAL", null)
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    cmd
}

/// A `git` command running in `dir`.
pub(crate) fn git_cmd(dir: &Path) -> Command {
    let mut cmd = base_git();
    cmd.current_dir(dir);
    cmd
}

/// Run `git` with `args` in `dir`. Returns trimmed stdout on success.
/// On failure, returns an error containing stderr.
fn git_in(dir: &Path, args: &[&str]) -> Result<String> {
    let raw = git_in_raw(dir, args)?;
    Ok(String::from_utf8_lossy(&raw).trim().to_string())
}

fn git_in_raw(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git_cmd(dir)
        .args(args)
        .output()
        .with_context(|| format!("Failed to run: git {}", args.join(" ")))?;

    if output.status.success() {
        Ok(output.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("git {}: {}", args.join(" "), stderr)
    }
}

/// Options shared by every diff whose text reaches the model: no external
/// diff drivers or colour codes (either would corrupt the prompt) and
/// explicit rename detection regardless of `diff.renames`.
const DIFF_FLAGS: &[&str] = &["--no-ext-diff", "--no-color", "-M"];

/// Returns the staged file paths (post-image). Empty when nothing is staged.
pub fn staged_files(repo: &Path) -> Result<Vec<String>> {
    let raw = git_in_raw(repo, &["diff", "--cached", "--name-only", "-z"])?;
    Ok(String::from_utf8_lossy(&raw)
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect())
}

/// One `git diff --numstat` record.
#[derive(Debug, Clone, PartialEq)]
pub struct NumstatEntry {
    pub added: usize,
    pub removed: usize,
    pub path: String,
    pub old_path: Option<String>,
}

fn diff_args<'a>(base: &[&'a str], pathspecs: &'a [String]) -> Vec<&'a str> {
    let mut args: Vec<&str> = base.to_vec();
    if !pathspecs.is_empty() {
        args.push("--");
        args.extend(pathspecs.iter().map(String::as_str));
    }
    args
}

/// Per-file staged numstat. Binary files report `0, 0` (their numstat is
/// `-`); renames carry the pre-image path in `old_path`.
pub fn staged_numstat(repo: &Path, pathspecs: &[String]) -> Result<Vec<NumstatEntry>> {
    let mut base = vec!["diff", "--cached", "--numstat", "-z"];
    base.extend_from_slice(DIFF_FLAGS);
    let output = git_in_raw(repo, &diff_args(&base, pathspecs))?;
    Ok(parse_numstat_z(&String::from_utf8_lossy(&output)))
}

fn parse_numstat_z(output: &str) -> Vec<NumstatEntry> {
    let mut entries = Vec::new();
    let mut fields = output.split_terminator('\0');
    while let Some(record) = fields.next() {
        let parts: Vec<&str> = record.splitn(3, '\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let added: usize = parts[0].parse().unwrap_or(0);
        let removed: usize = parts[1].parse().unwrap_or(0);
        // A rename/copy record has an empty path field followed by the old
        // and new paths as separate NUL-terminated fields.
        let (path, old_path) = if parts[2].is_empty() {
            let old = fields.next().unwrap_or_default();
            let new = fields.next().unwrap_or_default();
            (new.to_string(), Some(old.to_string()))
        } else {
            (parts[2].to_string(), None)
        };
        if !path.is_empty() {
            entries.push(NumstatEntry {
                added,
                removed,
                path,
                old_path,
            });
        }
    }
    entries
}

/// Returns `(file_count, total_insertions, total_deletions)` for everything staged.
pub fn staged_summary(repo: &Path) -> Result<(usize, usize, usize)> {
    let entries = staged_numstat(repo, &[])?;
    let insertions = entries.iter().map(|e| e.added).sum();
    let deletions = entries.iter().map(|e| e.removed).sum();
    Ok((entries.len(), insertions, deletions))
}

/// True for files whose diff content is near-certain noise for commit-message
/// purposes: lockfiles, minified assets, source maps, and vendored dependency
/// directories. Matching is conservative — exact lockfile basenames, specific
/// extensions, and `node_modules`/`vendor` as directory components only (a
/// root-level file literally named `vendor` is not demoted).
pub fn is_low_signal_path(path: &str) -> bool {
    const LOCKFILES: &[&str] = &[
        "Cargo.lock",
        "package-lock.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "bun.lockb",
        "go.sum",
        "composer.lock",
        "Gemfile.lock",
        "poetry.lock",
        "uv.lock",
    ];
    let p = Path::new(path);
    let Some(basename) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return false;
    };
    if LOCKFILES.contains(&basename.as_str()) {
        return true;
    }
    let lower = basename.to_lowercase();
    if lower.ends_with(".min.js") || lower.ends_with(".min.css") || lower.ends_with(".map") {
        return true;
    }
    if let Some(parent) = p.parent() {
        for component in parent.components() {
            let c = component.as_os_str().to_string_lossy();
            if c == "node_modules" || c == "vendor" {
                return true;
            }
        }
    }
    false
}

/// True for files that commonly hold credentials. Their content is never
/// sent to a model, whatever the provider.
pub fn is_sensitive_path(path: &str) -> bool {
    let Some(name) = Path::new(path).file_name().map(|n| n.to_string_lossy()) else {
        return false;
    };
    let lower = name.to_lowercase();
    if lower == ".env" {
        return true;
    }
    if let Some(suffix) = lower.strip_prefix(".env.") {
        return !matches!(
            suffix,
            "example" | "sample" | "template" | "dist" | "defaults"
        );
    }
    const EXACT: &[&str] = &[
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        ".netrc",
        ".pgpass",
        ".npmrc",
        ".pypirc",
    ];
    const EXTENSIONS: &[&str] = &[".pem", ".key", ".p12", ".pfx", ".jks", ".keystore", ".kdbx"];
    EXACT.contains(&lower.as_str()) || EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

/// One staged file as the prompt sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct FileChange {
    pub path: String,
    pub old_path: Option<String>,
    pub added: usize,
    pub removed: usize,
    /// Patch with git's default context.
    pub full: String,
    /// Patch with zero context lines.
    pub compact: String,
    /// Why the content was replaced by a placeholder, if it was.
    pub withheld: Option<&'static str>,
}

impl FileChange {
    pub fn lines_changed(&self) -> usize {
        self.added + self.removed
    }

    pub fn is_low_signal(&self) -> bool {
        is_low_signal_path(&self.path)
    }
}

/// Snapshot of the staged changes, ranked by relevance.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Staged {
    pub files: Vec<FileChange>,
}

impl Staged {
    pub fn withheld_paths(&self, reason: &str) -> Vec<&str> {
        self.files
            .iter()
            .filter(|f| f.withheld == Some(reason))
            .map(|f| f.path.as_str())
            .collect()
    }
}

pub const WITHHELD_SECRET: &str = "possible secret";
pub const WITHHELD_EXCLUDED: &str = "excluded by config";

/// Split `git diff` output into one section per `diff --git` header, merging
/// adjacent sections with an identical header: a type change (file ↔ symlink)
/// is printed as a deletion plus a creation, but numstat reports one record.
fn split_sections(patch: &str) -> Vec<String> {
    let mut sections: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            if let Some(done) = current.take() {
                sections.push(done);
            }
            current = Some(line.to_string());
        } else if let Some(cur) = current.as_mut() {
            cur.push('\n');
            cur.push_str(line);
        }
    }
    if let Some(done) = current {
        sections.push(done);
    }

    let mut merged: Vec<String> = Vec::with_capacity(sections.len());
    for section in sections {
        let header = section.lines().next().unwrap_or_default();
        match merged.last_mut() {
            Some(prev) if prev.lines().next().unwrap_or_default() == header => {
                prev.push('\n');
                prev.push_str(&section);
            }
            _ => merged.push(section),
        }
    }
    merged
}

fn staged_patch(repo: &Path, unified: Option<u32>, pathspecs: &[String]) -> Result<String> {
    let mut base = vec!["diff", "--cached"];
    base.extend_from_slice(DIFF_FLAGS);
    let unified_arg = unified.map(|n| format!("--unified={n}"));
    if let Some(arg) = unified_arg.as_deref() {
        base.push(arg);
    }
    let raw = git_in_raw(repo, &diff_args(&base, pathspecs))?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

/// Literal pathspecs for one entry: the post-image path, plus the pre-image
/// path for a rename so git can still pair them.
fn literal_pathspecs(entry: &NumstatEntry) -> Vec<String> {
    let mut specs = vec![format!(":(literal){}", entry.path)];
    if let Some(old) = &entry.old_path {
        specs.push(format!(":(literal){old}"));
    }
    specs
}

/// Pathspecs that keep everything except the `exclude` patterns.
fn exclude_pathspecs(excludes: &[String]) -> Vec<String> {
    if excludes.is_empty() {
        return Vec::new();
    }
    let mut specs = vec![".".to_string()];
    specs.extend(excludes.iter().map(|p| format!(":(exclude){p}")));
    specs
}

fn placeholder(section: &str, reason: &str) -> String {
    let header = section.lines().next().unwrap_or("diff --git");
    format!("{header}\n[content withheld: {reason}]")
}

/// Load the staged changes once: numstat for paths and counts, plus one full
/// and one zero-context patch, paired by position (both come from the same
/// diff queue). Files matching `excludes` are left out; if that leaves
/// nothing, every file is kept with its content replaced by a placeholder so
/// the model still sees the file list.
pub fn load_staged(repo: &Path, excludes: &[String]) -> Result<Staged> {
    let pathspecs = exclude_pathspecs(excludes);
    let mut staged = load_with_pathspecs(repo, &pathspecs)?;
    if staged.files.is_empty() && !pathspecs.is_empty() {
        staged = load_with_pathspecs(repo, &[])?;
        for f in &mut staged.files {
            f.full = placeholder(&f.full, WITHHELD_EXCLUDED);
            f.compact = placeholder(&f.compact, WITHHELD_EXCLUDED);
            f.withheld = Some(WITHHELD_EXCLUDED);
        }
    }
    Ok(staged)
}

fn load_with_pathspecs(repo: &Path, pathspecs: &[String]) -> Result<Staged> {
    let entries = staged_numstat(repo, pathspecs)?;
    if entries.is_empty() {
        return Ok(Staged::default());
    }
    let full = split_sections(&staged_patch(repo, None, pathspecs)?);
    let compact = split_sections(&staged_patch(repo, Some(0), pathspecs)?);

    let pairs: Vec<(String, String)> =
        if full.len() == entries.len() && compact.len() == entries.len() {
            full.into_iter().zip(compact).collect()
        } else {
            // Positional pairing failed: fetch each entry on its own.
            entries
                .iter()
                .map(|e| {
                    let specs = literal_pathspecs(e);
                    Ok((
                        split_sections(&staged_patch(repo, None, &specs)?).join("\n"),
                        split_sections(&staged_patch(repo, Some(0), &specs)?).join("\n"),
                    ))
                })
                .collect::<Result<_>>()?
        };

    let mut files: Vec<FileChange> = entries
        .into_iter()
        .zip(pairs)
        .map(|(e, (full, compact))| {
            let sensitive = is_sensitive_path(&e.path);
            FileChange {
                full: if sensitive {
                    placeholder(&full, WITHHELD_SECRET)
                } else {
                    full
                },
                compact: if sensitive {
                    placeholder(&compact, WITHHELD_SECRET)
                } else {
                    compact
                },
                withheld: sensitive.then_some(WITHHELD_SECRET),
                path: e.path,
                old_path: e.old_path,
                added: e.added,
                removed: e.removed,
            }
        })
        .collect();
    rank_files(&mut files);
    Ok(Staged { files })
}

/// Sort by relevance: high-signal files first (by lines changed, descending),
/// then low-signal files (same order). Ties break alphabetically.
fn rank_files(files: &mut [FileChange]) {
    files.sort_by(|a, b| {
        a.is_low_signal()
            .cmp(&b.is_low_signal())
            .then_with(|| b.lines_changed().cmp(&a.lines_changed()))
            .then_with(|| a.path.cmp(&b.path))
    });
}

/// `git diff --stat` for unstaged changes, plus untracked files.
pub fn unstaged_stat(repo: &Path) -> Result<String> {
    let mut output = git_in(repo, &["diff", "--stat", "--no-color"])?;
    let untracked = git_in(repo, &["ls-files", "--others", "--exclude-standard"])?;
    if !untracked.is_empty() {
        if !output.is_empty() {
            output.push('\n');
        }
        for file in untracked.lines() {
            output.push_str(&format!(" {file} | untracked\n"));
        }
        output = output.trim_end().to_string();
    }
    Ok(output)
}

/// Returns true if there are unstaged or untracked changes in the working tree.
pub fn has_unstaged_changes(repo: &Path) -> bool {
    git_in(repo, &["status", "--porcelain"])
        .map(|out| !out.is_empty())
        .unwrap_or(false)
}

/// Stage all changes (tracked + untracked) in the repo.
pub fn stage_all(repo: &Path) -> Result<()> {
    git_in(repo, &["add", "-A"])?;
    Ok(())
}

/// A child's stdout redirected to our stderr: stdout carries only the commit
/// message, while git's own output (and hook output) should still be seen.
fn stdout_to_stderr() -> Stdio {
    Stdio::from(std::io::stderr())
}

/// Create the commit. The message goes through stdin (`-F -`); git's output
/// and any hook output are shown on stderr as they happen.
pub fn commit(repo: &Path, message: &str) -> Result<()> {
    let mut child = git_cmd(repo)
        .args(["commit", "-F", "-"])
        .env("ACM_SKIP_HOOK", "1")
        .stdin(Stdio::piped())
        .stdout(stdout_to_stderr())
        .stderr(Stdio::inherit())
        .spawn()
        .context("Failed to run: git commit")?;
    {
        let mut stdin = child.stdin.take().context("git commit has no stdin")?;
        stdin.write_all(message.as_bytes())?;
    }
    let status = child.wait().context("Failed to wait for git commit")?;
    if !status.success() {
        bail!("git commit failed ({status})");
    }
    Ok(())
}

/// Remote for a branch without an upstream: `remote.pushDefault`, else
/// `origin`, else the only remote.
fn push_remote(repo: &Path) -> Result<String> {
    if let Ok(remote) = git_in(repo, &["config", "--get", "remote.pushDefault"])
        && !remote.is_empty()
    {
        return Ok(remote);
    }
    let remotes = git_in(repo, &["remote"])?;
    let remotes: Vec<&str> = remotes.lines().collect();
    if remotes.contains(&"origin") {
        return Ok("origin".to_string());
    }
    if let [only] = remotes.as_slice() {
        return Ok(only.to_string());
    }
    bail!(
        "the current branch has no upstream and there is no single remote to push to; \
         run git push --set-upstream <remote> HEAD"
    )
}

/// Push the current branch. A branch without an upstream is pushed with
/// `--set-upstream`. Output (progress, credential prompts) is shown.
pub fn push(repo: &Path) -> Result<()> {
    let has_upstream = git_in(
        repo,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .is_ok();
    let mut args: Vec<String> = vec!["push".into()];
    if !has_upstream {
        args.extend(["--set-upstream".into(), push_remote(repo)?, "HEAD".into()]);
    }
    let status = git_cmd(repo)
        .args(&args)
        .stdout(stdout_to_stderr())
        .status()
        .context("Failed to run: git push")?;
    if !status.success() {
        bail!("git push failed ({status})");
    }
    Ok(())
}

/// `git var <name>` (e.g. `GIT_PAGER`, `GIT_EDITOR`), `None` if unset/failed.
pub fn git_var(repo: &Path, name: &str) -> Option<String> {
    git_in(repo, &["var", name]).ok().filter(|v| !v.is_empty())
}

/// Returns the root of the current git repository.
pub fn repo_root() -> Result<PathBuf> {
    let output = base_git()
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("Failed to run: git rev-parse --show-toplevel")?;

    if output.status.success() {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(PathBuf::from(path))
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("git rev-parse --show-toplevel: {}", stderr)
    }
}

/// Resolve a path inside Git's private directory, including linked worktrees.
pub fn git_path(repo: &Path, pathspec: &str) -> Result<PathBuf> {
    let output = git_in(repo, &["rev-parse", "--git-path", pathspec])?;
    let path = PathBuf::from(output);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(repo.join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{git, init_repo, stage_lines, write};

    fn load(path: &Path) -> Staged {
        load_staged(path, &[]).unwrap()
    }

    #[test]
    fn no_staged_files_is_empty() {
        let repo = init_repo();
        assert!(staged_files(repo.path()).unwrap().is_empty());
        assert!(load(repo.path()).files.is_empty());
    }

    #[test]
    fn staged_files_lists_files_unquoted() {
        let repo = init_repo();
        let path = repo.path();
        write(path, "a.txt", "a\n");
        write(path, "src/auth/ü.rs", "u\n");
        write(path, "sp ace.txt", "s\n");
        git(path, &["add", "."]);

        let files = staged_files(path).unwrap();
        assert!(files.contains(&"a.txt".to_string()));
        assert!(files.contains(&"src/auth/ü.rs".to_string()), "{files:?}");
        assert!(files.contains(&"sp ace.txt".to_string()), "{files:?}");
    }

    #[test]
    fn load_staged_pairs_full_and_compact_patches() {
        let repo = init_repo();
        let path = repo.path();
        write(path, "five.txt", "line1\nline2\nline3\nline4\nline5\n");
        git(path, &["add", "five.txt"]);
        git(path, &["commit", "-q", "-m", "add five"]);
        write(
            path,
            "five.txt",
            "line1\nline2\nLINE3_CHANGED\nline4\nline5\n",
        );
        git(path, &["add", "five.txt"]);

        let staged = load(path);
        assert_eq!(staged.files.len(), 1);
        let f = &staged.files[0];
        assert_eq!(f.path, "five.txt");
        assert!(f.full.contains(" line2"), "full has context: {}", f.full);
        assert!(f.compact.contains("LINE3_CHANGED"));
        assert!(
            !f.compact.lines().any(|l| l.starts_with(' ')),
            "compact has no context lines: {}",
            f.compact
        );
    }

    #[test]
    fn renames_are_reported_as_renames() {
        let repo = init_repo();
        let path = repo.path();
        stage_lines(path, "old.txt", 200);
        git(path, &["commit", "-q", "-m", "add old"]);
        git(path, &["mv", "old.txt", "new.txt"]);

        let staged = load(path);
        assert_eq!(staged.files.len(), 1, "{staged:?}");
        let f = &staged.files[0];
        assert_eq!(f.path, "new.txt");
        assert_eq!(f.old_path.as_deref(), Some("old.txt"));
        assert!(f.full.contains("rename from old.txt"), "{}", f.full);
        assert!(f.full.contains("rename to new.txt"), "{}", f.full);
        assert!(!f.full.contains("new file mode"), "{}", f.full);
    }

    #[cfg(unix)]
    #[test]
    fn typechange_keeps_patches_aligned_with_numstat() {
        let repo = init_repo();
        let path = repo.path();
        write(path, "typ.txt", "a\n");
        write(path, "after.txt", "z\n");
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", "base"]);
        std::fs::remove_file(path.join("typ.txt")).unwrap();
        std::os::unix::fs::symlink("README.md", path.join("typ.txt")).unwrap();
        write(path, "after.txt", "z\nz2\n");
        git(path, &["add", "-A"]);

        let staged = load(path);
        assert_eq!(staged.files.len(), 2, "{staged:?}");
        let typ = staged.files.iter().find(|f| f.path == "typ.txt").unwrap();
        let after = staged.files.iter().find(|f| f.path == "after.txt").unwrap();
        assert!(typ.full.contains("deleted file mode") && typ.full.contains("new file mode"));
        assert!(after.full.contains("+z2"), "{}", after.full);
        assert!(!after.full.contains("typ.txt"), "{}", after.full);
    }

    #[test]
    fn split_sections_merges_identical_adjacent_headers() {
        let patch =
            "diff --git a/x b/x\ndeleted\ndiff --git a/x b/x\nnew\ndiff --git a/y b/y\nbody\n";
        let s = split_sections(patch);
        assert_eq!(s.len(), 2);
        assert!(s[0].contains("deleted") && s[0].contains("new"));
    }

    #[test]
    fn sensitive_files_are_withheld() {
        let repo = init_repo();
        let path = repo.path();
        write(path, ".env", "API_TOKEN=supersecret\n");
        write(path, "certs/server.pem", "-----BEGIN PRIVATE KEY-----\n");
        write(path, ".env.example", "API_TOKEN=\n");
        write(path, "main.rs", "fn main() {}\n");
        git(path, &["add", "."]);

        let staged = load(path);
        let all: String = staged
            .files
            .iter()
            .map(|f| f.full.clone() + &f.compact)
            .collect();
        assert!(!all.contains("supersecret"), "{all}");
        assert!(!all.contains("BEGIN PRIVATE KEY"), "{all}");
        assert!(all.contains("fn main"));
        assert_eq!(
            staged.withheld_paths(WITHHELD_SECRET).len(),
            2,
            "{:?}",
            staged.withheld_paths(WITHHELD_SECRET)
        );
    }

    #[test]
    fn exclude_patterns_drop_files() {
        let repo = init_repo();
        let path = repo.path();
        write(path, "src/main.rs", "fn main() {}\n");
        write(path, "dist/bundle.js", "var x=1;\n");
        git(path, &["add", "."]);

        let staged = load_staged(path, &["dist/*".to_string()]).unwrap();
        let paths: Vec<&str> = staged.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["src/main.rs"]);
    }

    #[test]
    fn excluding_everything_keeps_names_without_content() {
        let repo = init_repo();
        let path = repo.path();
        write(path, "dist/bundle.js", "var secretish=1;\n");
        git(path, &["add", "."]);

        let staged = load_staged(path, &["dist/*".to_string()]).unwrap();
        assert_eq!(staged.files.len(), 1);
        assert_eq!(staged.files[0].withheld, Some(WITHHELD_EXCLUDED));
        assert!(!staged.files[0].full.contains("secretish"));
    }

    #[test]
    fn files_are_ranked_signal_first_then_by_size() {
        let repo = init_repo();
        let path = repo.path();
        stage_lines(path, "a_small.txt", 1);
        stage_lines(path, "z_big.txt", 50);
        stage_lines(path, "Cargo.lock", 500);

        let staged = load(path);
        let names: Vec<&str> = staged.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, vec!["z_big.txt", "a_small.txt", "Cargo.lock"]);
    }

    #[test]
    fn numstat_parses_renames() {
        let out = "1\t2\tsrc/a.rs\x000\t0\t\x00old.rs\x00new.rs\x00-\t-\tbin.dat\x00";
        let entries = parse_numstat_z(out);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1].path, "new.rs");
        assert_eq!(entries[1].old_path.as_deref(), Some("old.rs"));
        assert_eq!((entries[2].added, entries[2].removed), (0, 0));
    }

    #[test]
    fn unstaged_stat_includes_untracked_files() {
        let repo = init_repo();
        write(repo.path(), "untracked.txt", "new content\n");
        let stat = unstaged_stat(repo.path()).unwrap();
        assert!(stat.contains("untracked.txt"), "{stat:?}");
    }

    #[test]
    fn staged_summary_counts_correctly() {
        let repo = init_repo();
        stage_lines(repo.path(), "summary.txt", 2);
        let (files, insertions, deletions) = staged_summary(repo.path()).unwrap();
        assert_eq!((files, insertions, deletions), (1, 2, 0));
    }

    #[test]
    fn commit_creates_commit() {
        let repo = init_repo();
        let path = repo.path();
        stage_lines(path, "commit_test.txt", 1);
        commit(path, "my test commit message").unwrap();
        let log = git(path, &["log", "--oneline", "-1"]);
        assert!(log.contains("my test commit message"), "{log}");
    }

    #[test]
    fn low_signal_matches_lockfiles_by_basename() {
        assert!(is_low_signal_path("Cargo.lock"));
        assert!(is_low_signal_path("packages/foo/package-lock.json"));
        assert!(is_low_signal_path("a/b/yarn.lock"));
        assert!(is_low_signal_path("assets/app.min.js"));
        assert!(is_low_signal_path("dist/app.js.map"));
        assert!(is_low_signal_path("vendor/lib/util.go"));
        assert!(is_low_signal_path("pkg/node_modules/x/index.js"));
    }

    #[test]
    fn low_signal_does_not_match_regular_files() {
        assert!(!is_low_signal_path("src/main.rs"));
        assert!(!is_low_signal_path("Cargo.toml"));
        assert!(!is_low_signal_path("vendor"));
        assert!(!is_low_signal_path("src/locks.rs"));
        assert!(!is_low_signal_path("docs/minjs.md"));
    }

    #[test]
    fn sensitive_path_matching() {
        for p in [
            ".env",
            "app/.env.production",
            "id_ed25519",
            "certs/tls.key",
            "x/y.pem",
            ".npmrc",
        ] {
            assert!(is_sensitive_path(p), "{p}");
        }
        for p in [
            ".env.example",
            ".env.sample",
            "id_ed25519.pub",
            "src/keys.rs",
            "README.md",
            "environment.ts",
        ] {
            assert!(!is_sensitive_path(p), "{p}");
        }
    }

    #[test]
    fn commit_skips_acm_prepare_commit_msg_hook() {
        let repo = init_repo();
        let path = repo.path();
        let hooks_dir = path.join(".git/hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        std::fs::write(
            hooks_dir.join("prepare-commit-msg"),
            "#!/bin/sh\n[ \"$ACM_SKIP_HOOK\" = \"1\" ] || exit 42\n",
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let hook = hooks_dir.join("prepare-commit-msg");
            let mut perms = std::fs::metadata(&hook).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook, perms).unwrap();
        }

        stage_lines(path, "skip_hook.txt", 1);
        commit(path, "commit through acm").unwrap();
    }

    #[test]
    fn push_sets_upstream_when_missing() {
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        let repo = init_repo();
        let path = repo.path();
        git(
            path,
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
        );
        push(path).unwrap();
        let upstream = git(
            path,
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        );
        assert_eq!(upstream.trim(), "origin/main");
        // Second push goes through the upstream.
        stage_lines(path, "more.txt", 1);
        commit(path, "more").unwrap();
        push(path).unwrap();
        let remote_head = git(remote.path(), &["log", "--oneline", "-1", "main"]);
        assert!(remote_head.contains("more"), "{remote_head}");
    }

    #[test]
    fn push_without_remote_explains_what_to_do() {
        let repo = init_repo();
        let err = push(repo.path()).unwrap_err();
        assert!(err.to_string().contains("no upstream"), "{err}");
    }

    #[test]
    fn commit_message_keeps_hash_lines_and_body() {
        let repo = init_repo();
        let path = repo.path();
        stage_lines(path, "a.txt", 1);
        commit(path, "feat: x\n\n- fixes #12").unwrap();
        let body = git(path, &["log", "-1", "--format=%B"]);
        assert_eq!(body.trim(), "feat: x\n\n- fixes #12");
    }

    #[test]
    fn git_var_resolves_editor() {
        let repo = init_repo();
        git(repo.path(), &["config", "core.editor", "my-editor --wait"]);
        // GIT_EDITOR in the environment would win; only assert when unset.
        if std::env::var_os("GIT_EDITOR").is_none() {
            assert_eq!(
                git_var(repo.path(), "GIT_EDITOR").as_deref(),
                Some("my-editor --wait")
            );
        }
    }
}
