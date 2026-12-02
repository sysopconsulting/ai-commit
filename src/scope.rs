use std::path::Path;

/// First path components that name a container rather than a module.
const KNOWN_PREFIXES: &[&str] = &["src", "pkg", "libs", "apps", "lib", "packages", "crates"];
/// Layout directories that say nothing about what changed.
const LAYOUT_SEGMENTS: &[&str] = &["src", "lib"];
/// Longer scopes eat into the 72-character header budget.
const MAX_SCOPE_SEGMENTS: usize = 2;

/// Auto-detect commit scope from staged file paths.
///
/// Returns `None` if:
/// - `files` is empty
/// - any file is at the root level (no directory component)
/// - there is no common directory prefix after stripping
///
/// The common directory prefix loses a leading container (`src`, `pkg`,
/// `lib`, `libs`, `apps`, `packages`, `crates`), then any `src`/`lib`
/// layout segment, and is capped at two segments:
/// `apps/web/src/components/*` → `web/components`,
/// `crates/core/src/*` → `core`.
pub fn detect_scope(files: &[String]) -> Option<String> {
    if files.is_empty() {
        return None;
    }

    // Collect directory components for every file (filename is excluded).
    let dir_parts: Vec<Vec<String>> = files
        .iter()
        .map(|f| match Path::new(f).parent() {
            None => vec![],
            Some(p) if p == Path::new("") => vec![],
            Some(p) => p
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect(),
        })
        .collect();

    // If any file is at the root (no directory), return None.
    if dir_parts.iter().any(|parts| parts.is_empty()) {
        return None;
    }

    // Find the common directory prefix across all files.
    let first = &dir_parts[0];
    let common_len = dir_parts.iter().skip(1).fold(first.len(), |acc, parts| {
        let shared = first
            .iter()
            .zip(parts.iter())
            .take_while(|(a, b)| a == b)
            .count();
        acc.min(shared)
    });

    let mut parts: Vec<&str> = first[..common_len].iter().map(String::as_str).collect();
    if parts.first().is_some_and(|c| KNOWN_PREFIXES.contains(c)) {
        parts.remove(0);
    }
    parts.retain(|p| !LAYOUT_SEGMENTS.contains(p));
    parts.truncate(MAX_SCOPE_SEGMENTS);

    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(strs: &[&str]) -> Vec<String> {
        strs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn empty_files_returns_none() {
        assert_eq!(detect_scope(&[]), None);
    }

    #[test]
    fn root_files_returns_none() {
        assert_eq!(detect_scope(&s(&["README.md", "Cargo.toml"])), None);
    }

    #[test]
    fn single_file_in_src_subdir() {
        assert_eq!(
            detect_scope(&s(&["src/auth/login.rs"])),
            Some("auth".into())
        );
    }

    #[test]
    fn multiple_files_same_subdir() {
        assert_eq!(
            detect_scope(&s(&["src/auth/login.rs", "src/auth/middleware.rs"])),
            Some("auth".into())
        );
    }

    #[test]
    fn files_in_different_subdirs_under_src() {
        assert_eq!(
            detect_scope(&s(&["src/auth/login.rs", "src/config/mod.rs"])),
            None
        );
    }

    #[test]
    fn nested_scope() {
        assert_eq!(
            detect_scope(&s(&["src/llm/ollama.rs", "src/llm/openai.rs"])),
            Some("llm".into())
        );
    }

    #[test]
    fn strips_pkg_prefix() {
        assert_eq!(
            detect_scope(&s(&["pkg/api/handler.go", "pkg/api/routes.go"])),
            Some("api".into())
        );
    }

    #[test]
    fn mixed_root_and_subdir_returns_none() {
        assert_eq!(detect_scope(&s(&["src/auth/login.rs", "README.md"])), None);
    }

    #[test]
    fn only_src_returns_none() {
        assert_eq!(detect_scope(&s(&["src/main.rs"])), None);
    }

    #[test]
    fn apps_monorepo_prefix() {
        assert_eq!(
            detect_scope(&s(&["apps/web/index.ts", "apps/web/layout.ts"])),
            Some("web".into())
        );
    }

    #[test]
    fn deeply_nested_scope() {
        assert_eq!(
            detect_scope(&s(&[
                "src/llm/providers/ollama.rs",
                "src/llm/providers/openai.rs"
            ])),
            Some("llm/providers".into())
        );
    }

    #[test]
    fn strips_layout_segments_and_caps_depth() {
        assert_eq!(
            detect_scope(&s(&[
                "apps/web/src/components/Button.tsx",
                "apps/web/src/components/Card.tsx"
            ])),
            Some("web/components".into())
        );
        assert_eq!(
            detect_scope(&s(&["crates/core/src/a.rs", "crates/core/src/b.rs"])),
            Some("core".into())
        );
        assert_eq!(
            detect_scope(&s(&["a/b/c/d/x.txt", "a/b/c/d/y.txt"])),
            Some("a/b".into())
        );
    }

    #[test]
    fn non_ascii_paths_are_used_as_is() {
        assert_eq!(
            detect_scope(&s(&["src/auth/ü.rs", "src/auth/ä.rs"])),
            Some("auth".into())
        );
    }
}
