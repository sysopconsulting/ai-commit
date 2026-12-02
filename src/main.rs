use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use futures::StreamExt;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod config;
pub mod diff;
pub mod git;
pub mod hook;
pub mod llm;
pub mod prompt;
pub mod scope;
pub mod setup;
pub mod token;
pub mod ui;

#[cfg(test)]
mod testutil;

#[derive(Parser)]
#[command(name = "acm", about = "AI commit message generator", version)]
struct Cli {
    /// Commit without asking; stages everything first when nothing is staged
    #[arg(short = 'y', long)]
    yes: bool,

    /// Provide context hint for the LLM
    #[arg(short, long)]
    context: Option<String>,

    /// Print the message but do not commit (never stages anything)
    #[arg(long)]
    dry_run: bool,

    /// Push after committing, without asking
    #[arg(long, conflicts_with = "dry_run")]
    push: bool,

    /// Do not show the staged diff before generating
    #[arg(long)]
    no_pager: bool,

    /// Internal: used by prepare-commit-msg hook
    #[arg(long, hide = true)]
    hook: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Configure acm
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Guided setup: pick provider, model, test connection
    Setup,
    /// Manage git hook
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Set a config value (e.g. model=llama3)
    Set {
        /// Key=value pair
        pair: String,
    },
    /// Remove a config value so its default applies again
    Unset {
        /// Config key
        key: String,
    },
    /// Show current config (file values plus ACM_* overrides)
    Show,
    /// Print the config file path
    Path,
}

#[derive(Subcommand)]
enum HookAction {
    /// Install prepare-commit-msg git hook
    Install {
        /// Keep an existing hook and run it before acm
        #[arg(long)]
        chain: bool,
    },
    /// Remove prepare-commit-msg hook (restores a chained hook)
    Uninstall,
}

/// How a generation run behaves.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// Pager, streaming, action menu.
    Interactive,
    /// `-y`: commit without any prompt.
    Yes,
    /// `--dry-run`: print only; never stages, never commits.
    DryRun,
    /// `--hook <file>`: write the message file for git; never fails the commit.
    Hook,
}

fn mode_of(cli: &Cli) -> Mode {
    if cli.hook.is_some() {
        Mode::Hook
    } else if cli.dry_run {
        Mode::DryRun
    } else if cli.yes {
        Mode::Yes
    } else {
        Mode::Interactive
    }
}

/// Smallest diff budget worth sending; context-length retries stop here.
const MIN_DIFF_BUDGET: usize = 256;
/// Temperature added per [r]egenerate, so a retry is not the same answer.
const REGENERATE_STEP: f64 = 0.3;

/// Tokens left for the diff once the fixed prompt parts are paid for.
/// `max_input_tokens` budgets the whole prompt, not just the diff.
fn diff_budget(max_input_tokens: usize, fixed_parts: &[&str]) -> usize {
    let fixed: usize = fixed_parts.iter().map(|p| token::estimate_tokens(p)).sum();
    // Message framing and the blank-line joins.
    let overhead = 32;
    max_input_tokens
        .saturating_sub(fixed + overhead)
        .max(MIN_DIFF_BUDGET)
}

/// stdout carries the machine-readable result; the live stream goes to stderr.
///
/// When either stream is not a terminal (stdout piped or redirected, or
/// stderr hidden with `2>/dev/null`), the cleaned message is always written
/// to stdout, so consumers get exactly one complete, validated message and a
/// user who hid the stream still sees it. When both are the same terminal
/// the user already watched it stream, so it is reprinted only when cleaning
/// changed it.
fn should_print_final_to_stdout(
    stdout_is_terminal: bool,
    stderr_is_terminal: bool,
    displayed: &str,
    cleaned: &str,
) -> bool {
    !(stdout_is_terminal && stderr_is_terminal) || cleaned != displayed.trim()
}

fn print_final(displayed: &str, message: &str) {
    if should_print_final_to_stdout(
        std::io::stdout().is_terminal(),
        std::io::stderr().is_terminal(),
        displayed,
        message,
    ) {
        println!("{message}");
    }
}

fn validate_generated_message(message: &str) -> Result<()> {
    let message = message.trim();
    if message.is_empty() {
        anyhow::bail!("provider returned an empty commit message");
    }
    if !prompt::is_conventional_commit_message(message) {
        let first_line = message.lines().next().unwrap_or_default();
        anyhow::bail!("provider returned a non-conventional commit message: {first_line}");
    }
    Ok(())
}

/// Advisory: an over-long header is still a usable commit, so this warns
/// rather than failing.
fn warn_if_subject_too_long(message: &str) {
    if prompt::first_line_too_long(message) {
        let n = message.lines().next().unwrap_or_default().chars().count();
        eprintln!(
            "  warning: header line is {n} characters (conventional limit is {}).",
            prompt::MAX_SUBJECT_CHARS
        );
    }
}

/// `--context` plus an interactive hint, one per line.
fn join_context(base: Option<&str>, hint: Option<&str>) -> Option<String> {
    match (base, hint) {
        (Some(b), Some(h)) => Some(format!("{b}\n{h}")),
        (Some(x), None) | (None, Some(x)) => Some(x.to_string()),
        (None, None) => None,
    }
}

/// Content for git's message file in hook mode: the generated message above
/// whatever git (or a chained hook) put there, so git's comment block and
/// `commit.verbose` diff stay intact.
fn hook_message_file(message: &str, original: &str) -> String {
    if original.is_empty() || original.starts_with('\n') {
        format!("{message}\n{original}")
    } else {
        format!("{message}\n\n{original}")
    }
}

/// Everything one generation run needs, prepared once.
struct Session {
    cfg: config::Config,
    repo: PathBuf,
    staged: git::Staged,
    scope: Option<String>,
    provider: Arc<llm::Provider>,
    show_progress: bool,
}

impl Session {
    /// Load config and the staged changes. `None` when there is nothing to
    /// do (hook mode with nothing staged).
    fn prepare(mode: Mode) -> Result<Option<Session>> {
        let cfg = config::load()?;
        let repo = git::repo_root()?;

        let mut files = git::staged_files(&repo)?;
        if files.is_empty() {
            match mode {
                Mode::Hook => return Ok(None),
                Mode::DryRun => anyhow::bail!(
                    "nothing staged; --dry-run never stages. Stage files with \"git add\" first."
                ),
                Mode::Interactive | Mode::Yes => {}
            }
            if !git::has_unstaged_changes(&repo) {
                anyhow::bail!("nothing to commit");
            }
            eprintln!("  No staged changes, but unstaged changes detected.");
            if let Ok(stat) = git::unstaged_stat(&repo) {
                ui::print_unstaged_stat(&stat);
            }
            if mode == Mode::Yes || ui::prompt_stage()? {
                git::stage_all(&repo)?;
                files = git::staged_files(&repo)?;
            } else {
                anyhow::bail!("no staged changes. Stage files with \"git add\" first.");
            }
        }

        if matches!(mode, Mode::Interactive | Mode::Yes) {
            let (file_count, ins, del) = git::staged_summary(&repo)?;
            ui::print_summary(file_count, ins, del);
        }

        let staged = git::load_staged(&repo, &cfg.exclude)?;
        let secrets = staged.withheld_paths(git::WITHHELD_SECRET);
        if !secrets.is_empty() {
            eprintln!(
                "  warning: staged files look like secrets; their content is not sent to the model: {}",
                secrets.join(", ")
            );
        }

        let provider = Arc::new(llm::Provider::from_config(&cfg)?);
        Ok(Some(Session {
            scope: scope::detect_scope(&files),
            cfg,
            repo,
            staged,
            provider,
            show_progress: mode == Mode::Interactive,
        }))
    }

    fn prompts(&self) -> (String, String) {
        (
            prompt::build_system_prompt(&self.cfg, self.scope.as_deref()),
            prompt::build_trailing_instruction(&self.cfg, self.scope.as_deref()),
        )
    }

    fn initial_budget(&self, context: Option<&str>) -> usize {
        let (system, trailing) = self.prompts();
        diff_budget(
            self.cfg.max_input_tokens,
            &[&system, &trailing, context.unwrap_or_default()],
        )
    }

    fn messages(
        &self,
        context: Option<&str>,
        budget: usize,
        forced: Option<diff::DiffMode>,
    ) -> Vec<llm::Message> {
        let (system, trailing) = self.prompts();
        let (diff_text, _mode) = diff::fit(&self.staged, budget, forced);
        let mut user = diff_text;
        if let Some(ctx) = context {
            user = format!("Context: {ctx}\n\n{user}");
        }
        // The format spec goes LAST, after the diff: local models drop
        // system-prompt rules across a long diff, and recency is what makes
        // them comply. Joined with a blank line because a truncated or stat
        // diff is not guaranteed to end in a newline.
        let user = format!("{}\n\n{trailing}", user.trim_end());
        vec![
            llm::Message {
                role: llm::Role::System,
                content: system,
            },
            llm::Message {
                role: llm::Role::User,
                content: user,
            },
        ]
    }

    fn options(&self, temperature: f64) -> llm::GenOptions {
        llm::GenOptions {
            temperature,
            ..llm::GenOptions::from_config(&self.cfg)
        }
    }

    /// Start the first request in the background and buffer its tokens.
    /// Used while the pager is open, so generation overlaps reading the diff.
    fn spawn_request(&self, context: Option<&str>, temperature: f64) -> llm::TokenStream {
        let provider = Arc::clone(&self.provider);
        let messages = self.messages(
            context,
            self.initial_budget(context),
            diff::forced_mode(&self.cfg.diff_mode),
        );
        let options = self.options(temperature);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<String>>();
        tokio::spawn(async move {
            match provider.chat_stream(messages, &options).await {
                Ok(mut stream) => {
                    while let Some(item) = stream.next().await {
                        let stop = item.is_err();
                        if tx.send(item).is_err() || stop {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            }
        });
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }

    /// Generate one message, streaming it to stderr. A context-length error
    /// (at request time or mid-stream) halves the diff budget and retries in
    /// auto mode; halving always terminates at [`MIN_DIFF_BUDGET`].
    async fn generate(
        &self,
        context: Option<&str>,
        temperature: f64,
        mut prefetched: Option<llm::TokenStream>,
    ) -> Result<ui::StreamedMessage> {
        let mut budget = self.initial_budget(context);
        let mut forced = diff::forced_mode(&self.cfg.diff_mode);
        let options = self.options(temperature);
        loop {
            let attempt = async {
                let mut stream = match prefetched.take() {
                    Some(stream) => stream,
                    None => {
                        self.provider
                            .chat_stream(self.messages(context, budget, forced), &options)
                            .await?
                    }
                };
                ui::stream_message(&mut stream, self.show_progress).await
            }
            .await;
            match attempt {
                Ok(streamed) => return Ok(streamed),
                Err(e)
                    if llm::is_context_length_error(&format!("{e:#}"))
                        && budget / 2 >= MIN_DIFF_BUDGET =>
                {
                    eprintln!("  prompt too long for the model; retrying with a smaller diff");
                    budget /= 2;
                    forced = None;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn push_after_commit(repo: &Path) -> Result<()> {
    git::push(repo).context("the commit was created, but pushing failed")
}

fn maybe_push(cli: &Cli, repo: &Path) -> Result<()> {
    if cli.push || ui::prompt_push()? {
        push_after_commit(repo)?;
    }
    Ok(())
}

async fn interactive(cli: &Cli, session: &Session) -> Result<()> {
    // Fail before spending a generation when nobody can answer the menu.
    if !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "no terminal to confirm the commit; use -y to commit without asking or --dry-run to only print the message"
        );
    }
    let mut temperature = session.cfg.temperature;
    let mut hint: Option<String> = None;
    let mut prefetched = None;

    let show_diff = session.cfg.show_diff && !cli.no_pager && std::io::stderr().is_terminal();
    if show_diff {
        // Generation overlaps the pager only when the model runs on this
        // machine: a remote request (including an Ollama :cloud tag served
        // through the local daemon) must not leave before the user has seen,
        // and had the chance to abort on, the diff.
        if session.provider.stays_local() {
            prefetched = Some(session.spawn_request(cli.context.as_deref(), temperature));
        }
        let repo = session.repo.clone();
        tokio::task::spawn_blocking(move || ui::page_staged_diff(&repo))
            .await
            .context("pager task failed")??;
    }

    loop {
        let context = join_context(cli.context.as_deref(), hint.as_deref());
        let streamed = session
            .generate(context.as_deref(), temperature, prefetched.take())
            .await?;
        let message = prompt::finalize_message(&streamed.raw, &session.cfg);
        let valid = match validate_generated_message(&message) {
            Ok(()) => {
                warn_if_subject_too_long(&message);
                print_final(&streamed.displayed, &message);
                true
            }
            Err(e) => {
                eprintln!("  {e}");
                false
            }
        };

        match ui::prompt_action(valid)? {
            ui::Action::Commit => {
                git::commit(&session.repo, &message)?;
                return maybe_push(cli, &session.repo);
            }
            ui::Action::Edit => {
                let edited = ui::edit_message(&session.repo, &message)?;
                if edited.is_empty() {
                    eprintln!("  empty message; nothing committed");
                    return Ok(());
                }
                git::commit(&session.repo, &edited)?;
                return maybe_push(cli, &session.repo);
            }
            ui::Action::Regenerate => {
                temperature = (temperature + REGENERATE_STEP).min(1.0);
                eprintln!();
            }
            ui::Action::Hint => {
                if let Some(h) = ui::read_hint()? {
                    hint = Some(h);
                }
                eprintln!();
            }
            ui::Action::Cancel => return Ok(()),
        }
    }
}

async fn run(cli: &Cli) -> Result<()> {
    let mode = mode_of(cli);
    let Some(session) = Session::prepare(mode)? else {
        return Ok(());
    };
    match mode {
        Mode::Interactive => interactive(cli, &session).await,
        Mode::Yes | Mode::DryRun => {
            let streamed = session
                .generate(cli.context.as_deref(), session.cfg.temperature, None)
                .await?;
            let message = prompt::finalize_message(&streamed.raw, &session.cfg);
            validate_generated_message(&message)?;
            warn_if_subject_too_long(&message);
            print_final(&streamed.displayed, &message);
            if mode == Mode::Yes {
                git::commit(&session.repo, &message)?;
                if cli.push {
                    push_after_commit(&session.repo)?;
                }
            }
            Ok(())
        }
        Mode::Hook => unreachable!("hook mode is handled by run_hook"),
    }
}

/// prepare-commit-msg mode: write the generated message above git's
/// default content.
async fn run_hook(cli: &Cli, message_file: &Path) -> Result<()> {
    let Some(session) = Session::prepare(Mode::Hook)? else {
        return Ok(());
    };
    let streamed = session
        .generate(cli.context.as_deref(), session.cfg.temperature, None)
        .await?;
    let message = prompt::finalize_message(&streamed.raw, &session.cfg);
    validate_generated_message(&message)?;
    warn_if_subject_too_long(&message);
    let original = std::fs::read_to_string(message_file).unwrap_or_default();
    std::fs::write(message_file, hook_message_file(&message, &original))
        .with_context(|| format!("cannot write {}", message_file.display()))?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match &cli.command {
        Some(Command::Config { action }) => match action {
            ConfigAction::Set { pair } => {
                let (key, value) = pair.split_once('=').context("expected key=value format")?;
                let key = key.trim();
                let note = config::set_value(&config::config_path()?, key, value)?;
                eprintln!("set {key} = {}", config::display_value(key, value));
                if let Some(note) = note {
                    eprintln!("{note}");
                }
            }
            ConfigAction::Unset { key } => {
                let key = key.trim();
                if config::unset_value(&config::config_path()?, key)? {
                    eprintln!("unset {key}");
                } else {
                    eprintln!("{key} was not set");
                }
            }
            ConfigAction::Path => {
                println!("{}", config::config_path()?.display());
            }
            ConfigAction::Show => {
                let cfg = config::load()?;
                println!("{}", config::display(&cfg));
            }
        },
        Some(Command::Setup) => setup::run().await?,
        Some(Command::Hook { action }) => match action {
            HookAction::Install { chain } => hook::install(*chain)?,
            HookAction::Uninstall => hook::uninstall()?,
        },
        None => match &cli.hook {
            // A prepare-commit-msg hook that exits non-zero aborts the commit
            // (and --no-verify does not skip it). Older installed hook scripts
            // call `acm --hook` without `|| true`, so the binary itself never
            // fails in hook mode: git's default message is kept instead.
            Some(path) => {
                if let Err(e) = run_hook(&cli, Path::new(path)).await {
                    eprintln!("acm: no message generated ({e:#}); keeping git's default message");
                }
            }
            None => run(&cli).await?,
        },
    }

    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("acm").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn cli_exposes_package_version() {
        assert_eq!(
            Cli::command().get_version(),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn modes_are_resolved_with_dry_run_winning_over_yes() {
        assert_eq!(mode_of(&parse(&[])), Mode::Interactive);
        assert_eq!(mode_of(&parse(&["-y"])), Mode::Yes);
        assert_eq!(mode_of(&parse(&["--dry-run", "-y"])), Mode::DryRun);
        assert_eq!(mode_of(&parse(&["--hook", "f"])), Mode::Hook);
    }

    #[test]
    fn push_conflicts_with_dry_run() {
        assert!(
            Cli::try_parse_from(["acm", "--dry-run", "--push"]).is_err(),
            "--push with --dry-run must be rejected"
        );
        assert!(parse(&["-y", "--push"]).push);
    }

    #[test]
    fn hook_install_accepts_chain() {
        let cli = parse(&["hook", "install", "--chain"]);
        assert!(matches!(
            cli.command,
            Some(Command::Hook {
                action: HookAction::Install { chain: true }
            })
        ));
    }

    #[test]
    fn unchanged_streamed_message_is_not_printed_again_on_a_terminal() {
        assert!(!should_print_final_to_stdout(
            true,
            true,
            "feat(.): ignore target and .codex files\n",
            "feat(.): ignore target and .codex files"
        ));
    }

    #[test]
    fn cleaned_message_is_reprinted_on_a_terminal_when_it_differs() {
        assert!(should_print_final_to_stdout(
            true,
            true,
            "Here is the message:\nfeat: add x",
            "feat: add x"
        ));
    }

    #[test]
    fn piped_stdout_always_receives_the_final_message() {
        assert!(should_print_final_to_stdout(
            false,
            true,
            "feat: add x",
            "feat: add x"
        ));
    }

    #[test]
    fn hidden_stream_still_shows_the_message_on_stdout() {
        // `acm --dry-run 2>/dev/null` on a terminal.
        assert!(should_print_final_to_stdout(
            true,
            false,
            "feat: add x",
            "feat: add x"
        ));
    }

    #[test]
    fn generated_message_must_be_non_empty_conventional_commit() {
        assert!(validate_generated_message("").is_err());
        assert!(validate_generated_message("update the readme").is_err());
        assert!(validate_generated_message("fix: handle empty provider output").is_ok());
    }

    #[test]
    fn diff_budget_subtracts_the_fixed_prompt_parts() {
        let system = "x".repeat(3200); // 1000 tokens
        assert_eq!(diff_budget(4096, &[&system]), 4096 - 1000 - 32);
        assert_eq!(diff_budget(600, &[&system]), MIN_DIFF_BUDGET);
    }

    #[test]
    fn context_and_hint_are_joined() {
        assert_eq!(join_context(None, None), None);
        assert_eq!(join_context(Some("a"), None).as_deref(), Some("a"));
        assert_eq!(join_context(None, Some("b")).as_deref(), Some("b"));
        assert_eq!(join_context(Some("a"), Some("b")).as_deref(), Some("a\nb"));
    }

    #[test]
    fn hook_message_goes_above_git_template() {
        let git_default = "\n# Please enter the commit message for your changes.\n";
        assert_eq!(
            hook_message_file("feat: x", git_default),
            format!("feat: x\n{git_default}")
        );
        assert_eq!(hook_message_file("feat: x", ""), "feat: x\n");
        // Content from a chained hook is kept, separated by a blank line.
        assert_eq!(
            hook_message_file("feat: x", "ABC-1\n# c\n"),
            "feat: x\n\nABC-1\n# c\n"
        );
    }
}
