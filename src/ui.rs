use anyhow::{Context, Result, bail};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use futures::StreamExt;
use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::git;
use crate::llm::TokenStream;

#[derive(Debug, PartialEq)]
pub enum Action {
    Commit,
    Edit,
    Regenerate,
    Hint,
    Cancel,
}

struct RawModeGuard;

impl RawModeGuard {
    fn enable() -> Result<Self> {
        enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

/// Read one line without echo (API keys). Falls back to a plain line read
/// when stdin is not a terminal. Ctrl-C aborts.
pub fn read_secret() -> Result<String> {
    if !io::stdin().is_terminal() {
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        return Ok(line.trim().to_string());
    }
    let mut secret = String::new();
    {
        let _raw = RawModeGuard::enable()?;
        loop {
            if let Event::Key(key) = read()?
                && key.kind == KeyEventKind::Press
            {
                match (key.code, key.modifiers) {
                    (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                        drop(_raw);
                        eprintln!();
                        bail!("cancelled");
                    }
                    (KeyCode::Enter, _) => break,
                    (KeyCode::Backspace, _) => {
                        secret.pop();
                    }
                    (KeyCode::Char(c), _) => secret.push(c),
                    _ => {}
                }
            }
        }
    }
    eprintln!();
    Ok(secret.trim().to_string())
}

pub fn print_summary(files: usize, insertions: usize, deletions: usize) {
    let file_word = if files == 1 { "file" } else { "files" };
    if insertions > 0 || deletions > 0 {
        eprintln!(
            "  Staged: {} {} (+{}, -{})",
            files, file_word, insertions, deletions
        );
    } else {
        eprintln!("  Staged: {} {}", files, file_word);
    }
}

/// A streamed provider response: `raw` is everything the model sent,
/// `displayed` is what the user actually saw (reasoning spans filtered).
pub struct StreamedMessage {
    pub raw: String,
    pub displayed: String,
}

/// Stateful display filter that suppresses `<think>...</think>` spans in a
/// token stream. Tags split across chunk boundaries are held in `pending`
/// until enough bytes arrive to decide.
struct ThinkFilter {
    depth: usize,
    placeholder_emitted: bool,
    pending: String,
}

/// A partial tag candidate longer than this is flushed as literal text.
const MAX_PENDING_TAG: usize = 64;

impl ThinkFilter {
    fn new() -> Self {
        Self {
            depth: 0,
            placeholder_emitted: false,
            pending: String::new(),
        }
    }

    /// Feed a chunk; returns (visible text, whether suppression just started
    /// for the first time — the caller may show a placeholder).
    fn push(&mut self, chunk: &str) -> (String, bool) {
        let mut buf = std::mem::take(&mut self.pending);
        buf.push_str(chunk);
        let mut visible = String::new();
        let mut placeholder = false;
        let mut i = 0;

        while i < buf.len() {
            let Some(off) = buf[i..].find('<') else {
                if self.depth == 0 {
                    visible.push_str(&buf[i..]);
                }
                break;
            };
            let pos = i + off;
            if self.depth == 0 {
                visible.push_str(&buf[i..pos]);
            }
            if let Some((len, closing)) = crate::prompt::think_tag_at(&buf[pos..]) {
                if closing {
                    self.depth = self.depth.saturating_sub(1);
                } else {
                    if self.depth == 0 && !self.placeholder_emitted {
                        placeholder = true;
                        self.placeholder_emitted = true;
                    }
                    self.depth += 1;
                }
                i = pos + len;
            } else if buf.len() - pos < MAX_PENDING_TAG
                && crate::prompt::could_be_think_tag_prefix(&buf[pos..])
            {
                // Might be a tag split across chunks — hold and decide later.
                self.pending = buf[pos..].to_string();
                return (visible, placeholder);
            } else {
                if self.depth == 0 {
                    visible.push('<');
                }
                i = pos + 1;
            }
        }
        (visible, placeholder)
    }

    /// Stream ended: any held partial tag is literal text (unless we are
    /// inside a think span, where it is reasoning).
    fn flush(&mut self) -> String {
        let pending = std::mem::take(&mut self.pending);
        if self.depth == 0 {
            pending
        } else {
            String::new()
        }
    }
}

/// Stream the provider response to **stderr** as live progress.
///
/// stderr, not stdout: stdout carries only the final cleaned and validated
/// message (see `main`). That split is what guarantees a consumer piping
/// stdout can never receive partially-filtered or unvalidated text, and it is
/// why this display filter only has to be good enough to look right — it is
/// not load-bearing for correctness.
pub async fn stream_message(
    stream: &mut TokenStream,
    show_thinking_placeholder: bool,
) -> Result<StreamedMessage> {
    let mut raw = String::new();
    let mut displayed = String::new();
    let mut filter = ThinkFilter::new();
    let stderr = io::stderr();
    let mut out = stderr.lock();

    while let Some(token) = stream.next().await {
        // Terminate the partial line first, so a provider error is not
        // appended to the half-written candidate.
        let token = match token {
            Ok(t) => t,
            Err(e) => {
                let _ = writeln!(out);
                let _ = out.flush();
                return Err(e);
            }
        };
        raw.push_str(&token);
        let (visible, thinking_started) = filter.push(&token);
        if thinking_started && show_thinking_placeholder {
            writeln!(out, "  (thinking…)")?;
        }
        if !visible.is_empty() {
            out.write_all(visible.as_bytes())?;
            out.flush()?;
            displayed.push_str(&visible);
        }
    }
    let tail = filter.flush();
    if !tail.is_empty() {
        out.write_all(tail.as_bytes())?;
        displayed.push_str(&tail);
    }

    writeln!(out)?;
    out.flush()?;

    Ok(StreamedMessage { raw, displayed })
}

/// Next key *press*. Windows reports key releases as separate events; acting
/// on those would let one keypress answer two consecutive prompts (for
/// example confirm the commit and then the push).
fn read_key_press() -> Result<(KeyCode, KeyModifiers)> {
    loop {
        if let Event::Key(key) = read()?
            && key.kind == KeyEventKind::Press
        {
            return Ok((key.code, key.modifiers));
        }
    }
}

/// Read one key in raw mode and map it with `decide` until it returns Some.
fn ask_key<T>(prompt: &str, decide: impl Fn(KeyCode, KeyModifiers) -> Option<T>) -> Result<T> {
    eprint!("{prompt}");
    io::stderr().flush()?;
    let raw_mode = RawModeGuard::enable()?;
    let answer = loop {
        let (code, modifiers) = read_key_press()?;
        if let Some(answer) = decide(code, modifiers) {
            break answer;
        }
    };
    drop(raw_mode);
    eprintln!();
    Ok(answer)
}

fn is_ctrl_c(code: KeyCode, modifiers: KeyModifiers) -> bool {
    code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL)
}

/// The action menu after a message was generated. When the message failed
/// validation, committing it is not offered.
pub fn prompt_action(valid: bool) -> Result<Action> {
    if !io::stdin().is_terminal() {
        bail!(
            "no terminal to confirm the commit; use -y to commit without asking or --dry-run to only print the message"
        );
    }
    let menu = if valid {
        "  [y]es  [e]dit  [r]egenerate  [h]int  [n]o  > "
    } else {
        "  [e]dit  [r]egenerate  [h]int  [n]o  > "
    };
    ask_key(menu, |code, modifiers| {
        if is_ctrl_c(code, modifiers) {
            return Some(Action::Cancel);
        }
        match code {
            KeyCode::Char('y') | KeyCode::Enter if valid => Some(Action::Commit),
            KeyCode::Char('e') => Some(Action::Edit),
            KeyCode::Char('r') => Some(Action::Regenerate),
            KeyCode::Char('h') => Some(Action::Hint),
            KeyCode::Char('n') | KeyCode::Esc => Some(Action::Cancel),
            _ => None,
        }
    })
}

/// Ask user whether to stage all changes. Returns true if yes.
/// Returns false silently if not running in a TTY.
pub fn prompt_stage() -> Result<bool> {
    if !io::stdin().is_terminal() {
        return Ok(false);
    }
    ask_key("  Stage all changes? [y/n] > ", |code, modifiers| {
        if is_ctrl_c(code, modifiers) {
            return Some(false);
        }
        match code {
            KeyCode::Char('y') | KeyCode::Enter => Some(true),
            KeyCode::Char('n') | KeyCode::Esc => Some(false),
            _ => None,
        }
    })
}

/// Ask user whether to push after commit. Returns true if yes.
/// Returns false silently if not running in a TTY.
pub fn prompt_push() -> Result<bool> {
    if !io::stdin().is_terminal() {
        return Ok(false);
    }
    ask_key("  Push? [y/n] > ", |code, modifiers| {
        if is_ctrl_c(code, modifiers) {
            return Some(false);
        }
        match code {
            KeyCode::Char('y') => Some(true),
            KeyCode::Char('n') | KeyCode::Enter | KeyCode::Esc => Some(false),
            _ => None,
        }
    })
}

/// One line of extra guidance for the next generation. `None` when empty.
pub fn read_hint() -> Result<Option<String>> {
    eprint!("  Hint for the model: ");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let line = line.trim();
    Ok((!line.is_empty()).then(|| line.to_string()))
}

/// Print `--stat` output for files about to be staged, indented.
pub fn print_unstaged_stat(stat: &str) {
    if stat.is_empty() {
        return;
    }
    eprintln!();
    for line in stat.lines() {
        eprintln!("  {line}");
    }
    eprintln!();
}

/// A command line interpreted the way git interprets `core.pager` and
/// `core.editor`: by the shell, with `args` appended.
fn shell_command(command_line: &str, args: &[&OsStr]) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("{command_line} \"$@\""))
            .arg(command_line)
            .args(args);
        cmd
    }
    #[cfg(not(unix))]
    {
        let mut parts = command_line.split_whitespace();
        let mut cmd = Command::new(parts.next().unwrap_or("notepad"));
        cmd.args(parts).args(args);
        cmd
    }
}

/// Show the staged diff in git's pager (`git var GIT_PAGER`: `GIT_PAGER`,
/// `core.pager`, `PAGER`, then `less`). The pager writes to stderr, keeping
/// stdout for the commit message. A missing pager is a warning, not an error.
pub fn page_staged_diff(repo: &Path) -> Result<()> {
    let diff = git::git_cmd(repo)
        .args(["diff", "--cached", "--color=always"])
        .output()
        .context("failed to run git diff --cached")?;
    if !diff.status.success() {
        eprintln!("  warning: could not show the staged diff");
        return Ok(());
    }
    let pager = git::git_var(repo, "GIT_PAGER")
        .or_else(|| std::env::var("PAGER").ok())
        .unwrap_or_else(|| "less".to_string());
    let pager = pager.trim();
    if pager.is_empty() || pager == "cat" {
        io::stderr().write_all(&diff.stdout)?;
        return Ok(());
    }

    let mut cmd = shell_command(pager, &[]);
    // The defaults git itself sets for its pager: quit if the diff fits on
    // one screen, keep colours, do not clear the screen.
    if std::env::var_os("LESS").is_none() {
        cmd.env("LESS", "FRX");
    }
    if std::env::var_os("LV").is_none() {
        cmd.env("LV", "-c");
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::from(io::stderr()));
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!("  warning: cannot start pager \"{pager}\": {e}");
            return Ok(());
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        // The user may quit before reading everything; that is not an error.
        let _ = stdin.write_all(&diff.stdout);
    }
    let status = child.wait()?;
    // 126/127: the shell could not find or run the pager.
    if matches!(status.code(), Some(126 | 127)) {
        eprintln!("  warning: pager \"{pager}\" not found; showing the diff inline");
        io::stderr().write_all(&diff.stdout)?;
    }
    Ok(())
}

const EDIT_HELP: &str = "# Edit the commit message. Lines starting with '#' are ignored;\n\
                         # an empty message cancels the commit.\n";

/// Edit `message` in git's editor (`git var GIT_EDITOR`: `GIT_EDITOR`,
/// `core.editor`, `VISUAL`, `EDITOR`, then `vi`) using a file named
/// `COMMIT_EDITMSG`, so editors apply commit-message syntax. Comment lines
/// are stripped like git does.
pub fn edit_message(repo: &Path, message: &str) -> Result<String> {
    let editor = git::git_var(repo, "GIT_EDITOR")
        .or_else(|| std::env::var("EDITOR").ok())
        .unwrap_or_else(|| "vi".to_string());
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("COMMIT_EDITMSG");
    std::fs::write(&file, format!("{message}\n\n{EDIT_HELP}"))?;
    run_editor(&editor, &file)?;
    let content = std::fs::read_to_string(&file)?;
    Ok(strip_comments(repo, &content))
}

fn run_editor(editor: &str, file: &Path) -> Result<()> {
    let status = shell_command(editor, &[file.as_os_str()])
        .status()
        .with_context(|| format!("failed to start editor \"{editor}\""))?;
    if !status.success() {
        bail!("editor exited with status: {status}");
    }
    Ok(())
}

/// `git stripspace --strip-comments` (honours `core.commentChar`), with a
/// plain `#` fallback.
fn strip_comments(repo: &Path, content: &str) -> String {
    let via_git = (|| -> Result<String> {
        let mut child = git::git_cmd(repo)
            .args(["stripspace", "--strip-comments"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .context("no stdin")?
            .write_all(content.as_bytes())?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("git stripspace failed");
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    })();
    via_git.unwrap_or_else(|_| {
        content
            .lines()
            .filter(|l| !l.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::{ThinkFilter, strip_comments};

    /// Feed chunks through a ThinkFilter and collect the displayed text and
    /// whether a placeholder was requested.
    fn run_filter(chunks: &[&str]) -> (String, bool) {
        let mut filter = ThinkFilter::new();
        let mut displayed = String::new();
        let mut placeholder = false;
        for chunk in chunks {
            let (visible, p) = filter.push(chunk);
            displayed.push_str(&visible);
            placeholder |= p;
        }
        displayed.push_str(&filter.flush());
        (displayed, placeholder)
    }

    #[test]
    fn filter_passes_plain_text_through() {
        let (out, placeholder) = run_filter(&["feat: add ", "login endpoint"]);
        assert_eq!(out, "feat: add login endpoint");
        assert!(!placeholder);
    }

    #[test]
    fn filter_suppresses_think_span_and_requests_placeholder() {
        let (out, placeholder) = run_filter(&[
            "<think>internal reasoning</think>",
            "fix: handle empty input",
        ]);
        assert_eq!(out, "fix: handle empty input");
        assert!(placeholder);
    }

    #[test]
    fn filter_handles_tag_split_across_chunks() {
        let (out, placeholder) =
            run_filter(&["<th", "ink>reason", "ing</th", "ink>", "feat: add retry"]);
        assert_eq!(out, "feat: add retry");
        assert!(placeholder);
    }

    #[test]
    fn filter_keeps_non_think_angle_brackets() {
        let (out, _) = run_filter(&["feat: support <T> generics ", "<div> too"]);
        assert_eq!(out, "feat: support <T> generics <div> too");
    }

    #[test]
    fn filter_unclosed_think_suppresses_to_end() {
        let (out, placeholder) = run_filter(&["<think>never closes ", "more reasoning"]);
        assert_eq!(out, "");
        assert!(placeholder);
    }

    #[test]
    fn filter_flushes_trailing_partial_non_tag() {
        let (out, _) = run_filter(&["fix: compare a ", "<themes"]);
        assert_eq!(out, "fix: compare a <themes");
    }

    #[cfg(unix)]
    #[test]
    fn editor_failure_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("COMMIT_EDITMSG");
        std::fs::write(&file, "x").unwrap();
        let err = super::run_editor("false", &file).unwrap_err();
        assert!(
            err.to_string().contains("editor exited with status"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn editor_command_line_is_interpreted_by_the_shell() {
        // An editor setting with arguments, as core.editor allows.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("COMMIT_EDITMSG");
        let source = dir.path().join("edited");
        std::fs::write(&file, "old").unwrap();
        std::fs::write(&source, "new").unwrap();
        let editor = format!("cp '{}'", source.display());
        super::run_editor(&editor, &file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), "new");
    }

    #[test]
    fn comment_lines_are_stripped() {
        let repo = crate::testutil::init_repo();
        let out = strip_comments(
            repo.path(),
            "feat: x\n\n- a\n\n# Edit the commit message.\n# ignored\n",
        );
        assert_eq!(out, "feat: x\n\n- a");
    }
}
