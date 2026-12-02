use std::fmt;

use crate::git::{FileChange, Staged};
use crate::token;

// ---------------------------------------------------------------------------
// DiffMode
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DiffMode {
    Full,
    Compact,
    Budgeted,
    Stat,
}

impl fmt::Display for DiffMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiffMode::Full => write!(f, "full"),
            DiffMode::Compact => write!(f, "compact"),
            DiffMode::Budgeted => write!(f, "budgeted"),
            DiffMode::Stat => write!(f, "stat"),
        }
    }
}

impl std::str::FromStr for DiffMode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "full" => Ok(DiffMode::Full),
            "compact" => Ok(DiffMode::Compact),
            "budgeted" => Ok(DiffMode::Budgeted),
            "stat" => Ok(DiffMode::Stat),
            _ => Err(()),
        }
    }
}

/// `diff_mode` config value → forced mode (`None` for `auto`).
pub fn forced_mode(config_value: &str) -> Option<DiffMode> {
    config_value.parse().ok()
}

// ---------------------------------------------------------------------------
// Stat header
// ---------------------------------------------------------------------------

/// Ranked file list. The summary line comes first so truncation (which cuts
/// from the end) drops the least relevant files, never the totals.
pub fn stat_text(staged: &Staged) -> String {
    let files = &staged.files;
    if files.is_empty() {
        return String::new();
    }
    let names: Vec<String> = files
        .iter()
        .map(|f| match &f.old_path {
            Some(old) => format!("{old} => {}", f.path),
            None => f.path.clone(),
        })
        .collect();
    let name_w = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    let total_w = files
        .iter()
        .map(|f| f.lines_changed().to_string().len())
        .max()
        .unwrap_or(1);
    let tot_ins: usize = files.iter().map(|f| f.added).sum();
    let tot_del: usize = files.iter().map(|f| f.removed).sum();

    let mut out = format!(
        " {} file{} changed, {} insertion{}(+), {} deletion{}(-)\n",
        files.len(),
        if files.len() == 1 { "" } else { "s" },
        tot_ins,
        if tot_ins == 1 { "" } else { "s" },
        tot_del,
        if tot_del == 1 { "" } else { "s" },
    );
    for (f, name) in files.iter().zip(&names) {
        let total = f.lines_changed();
        let mut marker = String::new();
        if f.is_low_signal() {
            marker.push_str(" (low-signal)");
        }
        if f.withheld.is_some() {
            marker.push_str(" (withheld)");
        }
        let pad = name_w - name.chars().count();
        out.push_str(&format!(
            " {name}{:pad$} | {total:>total_w$}  (+{} -{}){marker}\n",
            "", f.added, f.removed
        ));
    }
    out.trim_end().to_string()
}

/// Wrap a diff body with a ranked stat header so the model always sees the
/// list of changed files (even if the body gets truncated downstream).
pub fn format_with_stat_header(stat: &str, diff_body: &str) -> String {
    if stat.is_empty() {
        return diff_body.to_string();
    }
    if diff_body.is_empty() {
        return stat.to_string();
    }
    format!(
        "Files changed (ranked by relevance):\n{stat}\n\n--- diff (most relevant first) ---\n{diff_body}"
    )
}

fn stat_only(stat: &str, max_tokens: usize) -> String {
    token::truncate_to_tokens(
        &format!("Files changed (ranked by relevance):\n{stat}"),
        max_tokens,
    )
}

// ---------------------------------------------------------------------------
// Budgeted diff builder (pure)
// ---------------------------------------------------------------------------

/// Minimum per-file budget worth spending: below this, a file's hunks carry
/// too little content to inform the message.
const FLOOR_TOKENS: usize = 120;
/// Reserved up front for the trailing omission summary line.
const OMISSION_RESERVE: usize = 24;
const TRUNCATION_MARKER: &str = "... [hunks truncated]";

fn budgeted_header(stat: &str) -> String {
    format!(
        "Files changed (ranked by relevance):\n{stat}\n\n--- diff (hunks by relevance; some truncated or omitted) ---\n"
    )
}

/// Cost of emitting a section, including its joining newline.
fn section_cost(diff: &str) -> usize {
    token::estimate_tokens(diff) + 1
}

/// Render one file's diff within `cap`: whole if it fits, otherwise truncated
/// with a marker. `None` when even a truncated section is not worth emitting.
fn render_section(diff: &str, cap: usize) -> Option<String> {
    if diff.trim().is_empty() {
        return None;
    }
    if section_cost(diff) <= cap {
        return Some(diff.to_string());
    }
    let marker_cost = token::estimate_tokens(TRUNCATION_MARKER) + 1;
    if cap <= marker_cost + 1 {
        return None;
    }
    // -1 for the section's joining newline.
    let truncated = token::truncate_to_tokens(diff, cap - marker_cost - 1);
    if truncated.trim().is_empty() {
        return None;
    }
    Some(format!("{}\n{}", truncated.trim_end(), TRUNCATION_MARKER))
}

/// Water-filling allocation over `order` (indices into `costs`): cheapest
/// first, each file gets `min(cost, max(FLOOR, remaining / left))`, so small
/// files are included whole and whatever they do not use flows to the larger
/// ones. A file that would get less than FLOOR (and less than its cost) gets
/// nothing.
fn allocate(order: &[usize], costs: &[usize], remaining: &mut usize, alloc: &mut [usize]) {
    let mut sorted = order.to_vec();
    sorted.sort_by_key(|&i| costs[i]);
    let mut left = sorted.len();
    for i in sorted {
        let share = *remaining / left.max(1);
        let cap = share.max(FLOOR_TOKENS).min(*remaining);
        let give = costs[i].min(cap);
        left -= 1;
        if give < costs[i] && give < FLOOR_TOKENS {
            continue;
        }
        alloc[i] = give;
        *remaining -= give;
    }
}

/// Build a budgeted diff from relevance-ranked per-file compact diffs.
///
/// High-signal files share the budget first (water-filling, see
/// [`allocate`]); low-signal files (lockfiles, generated assets) only get
/// what is left. Sections are emitted in relevance order. Files whose hunks
/// were dropped entirely are counted in a trailing omission line. Returns
/// `None` when the stat header leaves no usable budget for any hunks —
/// callers should fall back to stat.
pub fn build_budgeted(stat: &str, files: &[FileChange], max_tokens: usize) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let header = budgeted_header(stat);
    let fixed = token::estimate_tokens(&header) + OMISSION_RESERVE;
    let mut remaining = max_tokens.checked_sub(fixed)?;
    if remaining < FLOOR_TOKENS {
        return None;
    }

    let costs: Vec<usize> = files
        .iter()
        .map(|f| {
            if f.compact.trim().is_empty() {
                0
            } else {
                section_cost(&f.compact)
            }
        })
        .collect();
    let (low, signal): (Vec<usize>, Vec<usize>) = (0..files.len())
        .filter(|&i| costs[i] > 0)
        .partition(|&i| files[i].is_low_signal());

    let mut alloc = vec![0usize; files.len()];
    allocate(&signal, &costs, &mut remaining, &mut alloc);
    allocate(&low, &costs, &mut remaining, &mut alloc);

    let mut sections: Vec<String> = Vec::new();
    let mut omitted = 0usize;
    for (i, f) in files.iter().enumerate() {
        match (alloc[i] > 0)
            .then(|| render_section(&f.compact, alloc[i]))
            .flatten()
        {
            Some(s) => sections.push(s),
            None => omitted += 1,
        }
    }

    if sections.is_empty() {
        return None;
    }
    let mut out = header;
    out.push_str(&sections.join("\n"));
    if omitted > 0 {
        out.push_str(&format!(
            "\n[hunks omitted for {omitted} of {} files — see file list above]",
            files.len()
        ));
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Fitting
// ---------------------------------------------------------------------------

fn join_sections<'a>(sections: impl Iterator<Item = &'a str>) -> String {
    sections
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Choose the diff text for the prompt.
///
/// * `forced = Some(Full | Compact)`: that text, whatever its size.
/// * `forced = Some(Budgeted)`: budgeted, or truncated stat if not viable.
/// * `forced = Some(Stat)`: truncated stat.
/// * `forced = None` (auto): the first of full → compact → budgeted → stat
///   that fits `max_tokens`.
///
/// Returns the text and the mode actually produced.
pub fn fit(staged: &Staged, max_tokens: usize, forced: Option<DiffMode>) -> (String, DiffMode) {
    let stat = stat_text(staged);
    let full = || {
        format_with_stat_header(
            &stat,
            &join_sections(staged.files.iter().map(|f| f.full.as_str())),
        )
    };
    let compact = || {
        format_with_stat_header(
            &stat,
            &join_sections(staged.files.iter().map(|f| f.compact.as_str())),
        )
    };
    let budgeted_or_stat = || match build_budgeted(&stat, &staged.files, max_tokens) {
        Some(text) => (text, DiffMode::Budgeted),
        None => (stat_only(&stat, max_tokens), DiffMode::Stat),
    };

    match forced {
        Some(DiffMode::Full) => (full(), DiffMode::Full),
        Some(DiffMode::Compact) => (compact(), DiffMode::Compact),
        Some(DiffMode::Budgeted) => budgeted_or_stat(),
        Some(DiffMode::Stat) => (stat_only(&stat, max_tokens), DiffMode::Stat),
        None => {
            let full = full();
            if token::estimate_tokens(&full) <= max_tokens {
                return (full, DiffMode::Full);
            }
            let compact = compact();
            if token::estimate_tokens(&compact) <= max_tokens {
                return (compact, DiffMode::Compact);
            }
            budgeted_or_stat()
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::load_staged;
    use crate::testutil::{git, init_repo, stage_lines, write};
    use crate::token;

    fn change(path: &str, lines: usize) -> FileChange {
        let mut d = format!("diff --git a/{path} b/{path}\n@@ -0,0 +1,{lines} @@\n");
        for i in 0..lines {
            d.push_str(&format!("+content line {i} in {path}\n"));
        }
        FileChange {
            path: path.to_string(),
            old_path: None,
            added: lines,
            removed: 0,
            full: d.clone(),
            compact: d,
            withheld: None,
        }
    }

    #[test]
    fn budgeted_mode_parses() {
        assert_eq!("budgeted".parse::<DiffMode>(), Ok(DiffMode::Budgeted));
        assert_eq!(DiffMode::Budgeted.to_string(), "budgeted");
        assert_eq!(forced_mode("auto"), None);
        assert_eq!(forced_mode("stat"), Some(DiffMode::Stat));
    }

    #[test]
    fn budgeted_none_when_header_exceeds_budget() {
        let stat = " some-file.rs | 999 (+999 -0)\n".repeat(200);
        assert_eq!(build_budgeted(&stat, &[change("src/a.rs", 50)], 100), None);
    }

    #[test]
    fn budgeted_none_when_no_files() {
        assert_eq!(build_budgeted("stat", &[], 4096), None);
    }

    #[test]
    fn budgeted_output_fits_budget_and_marks_truncation() {
        let files = vec![change("src/a.rs", 2000)];
        let out = build_budgeted(" src/a.rs | 2000", &files, 600).expect("viable");
        assert!(token::estimate_tokens(&out) <= 600);
        assert!(out.contains(TRUNCATION_MARKER), "{out}");
        assert!(out.contains("content line 0 in src/a.rs"));
    }

    #[test]
    fn budgeted_gives_unused_budget_to_the_dominant_file() {
        // One big file plus nine tiny ones: the tiny ones are included whole
        // and the big one gets nearly all of the rest.
        let mut files = vec![change("src/big.rs", 2000)];
        files.extend((0..9).map(|i| change(&format!("src/t{i}.rs"), 1)));
        let max = 4096;
        let out = build_budgeted(" x", &files, max).expect("viable");
        let used = token::estimate_tokens(&out);
        assert!(used <= max, "{used} > {max}");
        assert!(
            used > max * 9 / 10,
            "budget must not be stranded: used {used} of {max}"
        );
        for i in 0..9 {
            assert!(out.contains(&format!("content line 0 in src/t{i}.rs")));
        }
        // Emission order stays relevance order (big file first).
        assert!(out.find("src/big.rs").unwrap() < out.find("src/t0.rs").unwrap());
    }

    #[test]
    fn budgeted_signal_files_win_over_bigger_lockfile() {
        let files = vec![
            change("src/a.rs", 100),
            change("src/b.rs", 100),
            change("Cargo.lock", 3000),
        ];
        let out = build_budgeted(" x", &files, 800).expect("viable");
        assert!(out.contains("content line 0 in src/a.rs"));
        assert!(out.contains("content line 0 in src/b.rs"));
        if !out.contains("content line 0 in Cargo.lock") {
            assert!(out.contains("[hunks omitted for 1 of 3 files"), "{out}");
        }
        assert!(token::estimate_tokens(&out) <= 800);
    }

    #[test]
    fn budgeted_all_low_signal_diff_still_gets_hunks() {
        let out = build_budgeted(" Cargo.lock", &[change("Cargo.lock", 50)], 2048).expect("viable");
        assert!(out.contains("content line 0 in Cargo.lock"), "{out}");
    }

    #[test]
    fn budgeted_reports_omitted_files() {
        let files: Vec<FileChange> = (0..8)
            .map(|i| change(&format!("src/f{i}.rs"), 2000))
            .collect();
        let out = build_budgeted(" x", &files, 500).expect("viable");
        assert!(token::estimate_tokens(&out) <= 500);
        assert!(
            out.contains("[hunks omitted for") && out.contains("of 8 files"),
            "{out}"
        );
    }

    #[test]
    fn budgeted_fits_across_many_budgets() {
        let mut files = vec![change("src/big.rs", 900), change("src/mid.rs", 120)];
        files.extend((0..20).map(|i| change(&format!("src/s{i}.rs"), 3)));
        files.push(change("Cargo.lock", 400));
        for max in [300, 512, 777, 1024, 2048, 4096, 9000] {
            if let Some(out) = build_budgeted(" x", &files, max) {
                assert!(token::estimate_tokens(&out) <= max, "max {max}");
            }
        }
    }

    #[test]
    fn stat_lists_summary_first_and_marks_files() {
        let lock = change("Cargo.lock", 30);
        let mut renamed = change("new.rs", 1);
        renamed.old_path = Some("old.rs".into());
        let mut env = change(".env", 1);
        env.withheld = Some(crate::git::WITHHELD_SECRET);
        let staged = Staged {
            files: vec![renamed, env, lock],
        };
        let stat = stat_text(&staged);
        assert!(stat.starts_with(" 3 files changed"), "{stat}");
        assert!(stat.contains("old.rs => new.rs"));
        assert!(stat.contains("(low-signal)"));
        assert!(stat.contains("(withheld)"));
    }

    #[test]
    fn fit_picks_full_for_small_changes() {
        let repo = init_repo();
        write(repo.path(), "change.txt", "hello from fit test\n");
        git(repo.path(), &["add", "change.txt"]);
        let staged = load_staged(repo.path(), &[]).unwrap();

        let (diff, mode) = fit(&staged, 4096, None);
        assert_eq!(mode, DiffMode::Full);
        assert!(diff.contains("hello from fit test"));
        assert!(diff.starts_with("Files changed (ranked by relevance):"));
    }

    #[test]
    fn fit_forced_stat() {
        let repo = init_repo();
        stage_lines(repo.path(), "forced.txt", 3);
        let staged = load_staged(repo.path(), &[]).unwrap();
        let (diff, mode) = fit(&staged, 4096, Some(DiffMode::Stat));
        assert_eq!(mode, DiffMode::Stat);
        assert!(diff.contains("forced.txt"));
        assert!(!diff.contains("line 0 of forced.txt"));
    }

    #[test]
    fn fit_auto_picks_budgeted_when_compact_too_big() {
        let repo = init_repo();
        stage_lines(repo.path(), "big.txt", 2000);
        let staged = load_staged(repo.path(), &[]).unwrap();
        let (diff, mode) = fit(&staged, 600, None);
        assert_eq!(mode, DiffMode::Budgeted, "{diff}");
        assert!(token::estimate_tokens(&diff) <= 600);
        assert!(diff.contains("line 0 of big.txt"));
    }

    #[test]
    fn forced_budgeted_falls_back_to_truncated_stat_when_not_viable() {
        let repo = init_repo();
        stage_lines(repo.path(), "a.txt", 30);
        let staged = load_staged(repo.path(), &[]).unwrap();
        let (diff, mode) = fit(&staged, 20, Some(DiffMode::Budgeted));
        assert_eq!(mode, DiffMode::Stat);
        assert!(token::estimate_tokens(&diff) <= 20);
    }

    #[test]
    fn fit_ranks_largest_first() {
        let repo = init_repo();
        stage_lines(repo.path(), "a_small.txt", 1);
        stage_lines(repo.path(), "z_big.txt", 40);
        let staged = load_staged(repo.path(), &[]).unwrap();
        let (diff, mode) = fit(&staged, 8192, None);
        assert_eq!(mode, DiffMode::Full);
        assert!(diff.find("z_big.txt").unwrap() < diff.find("a_small.txt").unwrap());
    }

    #[test]
    fn format_with_stat_header_combines_in_order() {
        let result = format_with_stat_header("STAT-LINE", "DIFF-BODY");
        assert!(result.find("STAT-LINE").unwrap() < result.find("DIFF-BODY").unwrap());
        assert_eq!(format_with_stat_header("", "DIFF"), "DIFF");
    }
}
