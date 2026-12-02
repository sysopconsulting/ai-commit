# acm

`acm` is a small Rust CLI that generates commit messages from your staged Git
diff using either a local Ollama model or an OpenAI-compatible API.

It is meant to be the fast, single-binary alternative to Node-based commit
message generators: no runtime, no package manager, no SDK sprawl.

## Highlights

- Single native binary, about 4 MB in release builds
- Works with Ollama by default; supports OpenAI-compatible APIs
- Streams the generated commit message live
- Lets you confirm, edit, regenerate, add a hint, cancel, or auto-commit
- Handles large diffs by progressively reducing detail within a token budget
- Never sends the content of likely secret files (`.env`, keys, certificates)
- Detects conventional-commit scopes from staged file paths
- Can install a `prepare-commit-msg` hook that never blocks a commit
- Includes `--dry-run`, `--push`, `--version`, and environment overrides

## Quick Start

If Ollama is running locally and has a model installed:

```bash
acm config set model=qwen3.6:35b-a3b-coding
git add src/main.rs
acm
```

For guided setup (lists the models installed in Ollama):

```bash
acm setup
```

## Installation

### From Source

Requires Rust 1.88 or newer.

```bash
cargo install --path .
```

### Manual Local Install

```bash
cargo build --release
cp target/release/acm ~/.local/bin/acm
acm --version
```

Make sure `~/.local/bin` is on your `PATH`.

### Release Binaries

Tagged releases publish Linux, macOS and Windows binaries plus a
`SHA256SUMS` file:

```bash
sha256sum -c SHA256SUMS --ignore-missing
```

## Usage

```bash
acm                          # generate a message for staged changes
acm -y                       # commit without any prompt
acm -y --push                # commit and push without any prompt
acm --dry-run                # print the message; never stages or commits
acm --no-pager               # skip the staged-diff preview
acm -c "migrated to v2 api"  # add extra context for the model
acm --version                # print version

acm setup                    # guided provider/model setup
acm config show              # print current config (file + ACM_* overrides)
acm config set model=llama3  # set one config value
acm config unset api_url     # remove a value so its default applies
acm config path              # print the config file location

acm hook install             # install prepare-commit-msg hook
acm hook install --chain     # keep an existing hook and run it first
acm hook uninstall           # remove acm's hook (restores a chained one)
```

## Interactive Workflow

With staged changes, `acm` shows the staged diff in Git's pager (the same one
`git diff` uses: `GIT_PAGER`, `core.pager`, `PAGER`, then `less`). When the
model runs on this machine (a loopback URL, and not an Ollama `:cloud` tag),
generation starts while the pager is open; for anything else nothing is sent
until you quit the pager. The message streams
to stderr, then the action prompt appears:

```text
$ acm
  Staged: 5 files (+142, -38)

# staged diff opens in the pager

feat(auth): add JWT token refresh endpoint
  [y]es  [e]dit  [r]egenerate  [h]int  [n]o  >
```

Actions:

- `y` or Enter: commit with the generated message
- `e`: edit the message in Git's editor (`GIT_EDITOR`, `core.editor`,
  `VISUAL`, `EDITOR`, then `vi`), then commit; lines starting with `#` are
  dropped and an empty message cancels
- `r`: regenerate; each round raises the temperature so the answer changes
- `h`: type a one-line hint for the model, then regenerate
- `n`, Esc, or Ctrl-C: cancel

If the model's answer is not a valid conventional commit, `acm` says why and
offers the same menu without `y`, so you can edit or regenerate instead of
starting over.

After a successful commit, `acm` asks whether to push (or pushes directly with
`--push`). A branch without an upstream is pushed with `--set-upstream` to
`remote.pushDefault`, `origin`, or the only remote.

`git commit` output and any commit hook output are shown as they happen.

## Auto-Staging

If nothing is staged but the working tree has changes, `acm` offers to stage all
changes (tracked and untracked). It prints a short preview first:

```text
$ acm
  No staged changes, but unstaged changes detected.

  .gitignore | 1 +
   1 file changed, 1 insertion(+)
   README.md | untracked

  Stage all changes? [y/n] >
```

With `-y` this staging step is automatic. `--dry-run` never stages: with
nothing staged it stops and tells you to `git add` first.

## Providers

| Provider | API | Default URL | Auth |
| --- | --- | --- | --- |
| `ollama` | `/api/chat` | `http://localhost:11434` | None |
| `openai` | `/chat/completions` | `https://api.openai.com` | Bearer token |

The `openai` provider is intentionally generic. It works with OpenAI and
OpenAI-compatible services such as Groq, DeepSeek, OpenRouter, LM Studio and
local proxies. Use the base URL from the provider's documentation:

- a URL that already contains a version segment (`https://openrouter.ai/api/v1`,
  `http://localhost:1234/v1`, `.../v1beta/openai`) gets `/chat/completions`
  appended;
- a URL without one (`https://api.openai.com`, `https://api.groq.com/openai`)
  gets `/v1/chat/completions`;
- a full `.../chat/completions` URL is used as is.

For Ollama, `api_url` is the server root; a trailing `/v1` or `/api` is
removed.

`acm` sends `temperature` and `max_tokens`. If the server rejects
`max_tokens`, it retries with `max_completion_tokens` (newer OpenAI models),
then without a limit; if it rejects `temperature`, it retries without it.

### Ollama

```bash
ollama pull qwen3.6:35b-a3b-coding
acm config set provider=ollama
acm config set model=qwen3.6:35b-a3b-coding
acm
```

### OpenAI

```bash
acm config set provider=openai
acm config set model=gpt-4o
acm config set api_key=sk-...
acm
```

Switching `provider` removes an `api_url` that was just the old provider's
default, so the requests do not keep going to the old server.

### Groq Example

```bash
acm config set provider=openai
acm config set api_url=https://api.groq.com/openai
acm config set model=llama-3.3-70b-versatile
acm config set api_key=gsk_...
```

## Configuration

The config file is `acm/config.toml` in the platform config directory
(`acm config path` prints it):

| OS | Path |
| --- | --- |
| Linux | `~/.config/acm/config.toml` |
| macOS | `~/Library/Application Support/acm/config.toml` |
| Windows | `%APPDATA%\acm\config.toml` |

`ACM_CONFIG` overrides the location. The file is written atomically with
owner-only permissions (it may hold an API key), and `acm config set` never
echoes the key.

Example:

```toml
provider = "ollama"
model = "qwen3.6:35b-a3b-coding"
max_input_tokens = 4096
emoji = false
one_line = false
language = "en"
diff_mode = "auto"
exclude = ["*.snap", "dist/*"]
```

For OpenAI-compatible providers, also set:

```toml
api_key = "sk-..."
```

### Config Values

| Key | Default | Description |
| --- | --- | --- |
| `provider` | `ollama` | `ollama` or `openai` |
| `model` | `llama3` | Model name sent to the provider |
| `api_url` | provider default | Base API URL (see Providers) |
| `api_key` | unset | Required for `openai` provider |
| `max_input_tokens` | `4096` | Budget for the whole prompt (system prompt, diff, instructions); at least 512 |
| `max_output_tokens` | `512` | Cap on generated tokens |
| `temperature` | `0.2` | Sampling temperature (0-2) |
| `timeout_secs` | `120` | Seconds to wait for the next streamed bytes before failing |
| `num_ctx` | unset | Ollama context window to request; unset keeps the server default |
| `emoji` | `false` | Ask for an emoji after the type (`feat: ✨ ...`) |
| `one_line` | `false` | Keep only the header line |
| `language` | `en` | Language hint for the message |
| `diff_mode` | `auto` | `auto`, `full`, `compact`, `budgeted`, or `stat` |
| `exclude` | `[]` | Git pathspec patterns whose changes are never sent |
| `show_diff` | `true` | Page the staged diff before generating |

`acm config set` converts the value by key: booleans accept
`true/false/1/0/yes/no/on/off`, `exclude` takes a comma-separated list, and
string keys stay strings even when they look like numbers. Invalid values are
rejected when the config is loaded or changed.

`num_ctx` is only needed when the server's default context is smaller than
`max_input_tokens` plus `max_output_tokens`. Setting it to a value different
from the one the model is loaded with makes Ollama reload the model.

### Environment Overrides

Every key can be overridden for one command with `ACM_<KEY>`:

```bash
ACM_MODEL=gemma4:12b acm --dry-run
ACM_PROVIDER=openai ACM_API_KEY=sk-... acm
ACM_DIFF_MODE=stat acm -c "large dependency update"
ACM_EXCLUDE="*.lock,dist/*" acm
```

`ACM_PROVIDER`, `ACM_MODEL`, `ACM_API_URL`, `ACM_API_KEY`,
`ACM_MAX_INPUT_TOKENS`, `ACM_MAX_OUTPUT_TOKENS`, `ACM_TEMPERATURE`,
`ACM_TIMEOUT_SECS`, `ACM_NUM_CTX`, `ACM_EMOJI`, `ACM_ONE_LINE`,
`ACM_LANGUAGE`, `ACM_DIFF_MODE`, `ACM_EXCLUDE`, `ACM_SHOW_DIFF`.

An empty variable is ignored. An invalid value is an error that names the
variable.

## What Is Sent to the Model

Only the staged diff, the file list and the instructions. Two filters apply
before anything is sent, whatever the provider:

- Files that commonly hold credentials (`.env` and `.env.*` except
  `.example`/`.sample`/`.template`/`.dist`, `*.pem`, `*.key`, `*.p12`,
  `*.pfx`, `*.jks`, `*.keystore`, `*.kdbx`, SSH private keys, `.netrc`,
  `.pgpass`, `.npmrc`, `.pypirc`) are listed by name with `(withheld)`; their
  content is replaced by a placeholder, and `acm` warns that they are staged.
- `exclude` patterns are Git pathspecs (`*.snap`, `dist/*`, `docs/**/*.svg`);
  matching files are left out entirely. If every staged file is excluded, the
  model sees the file names only.

## Git Hook

Install the hook:

```bash
acm hook install
```

Remove it:

```bash
acm hook uninstall
```

The hook runs during `git commit` and writes the generated message above Git's
own content in the commit message file, so the usual comment block (and the
`commit.verbose` diff) stays visible in the editor. It is intentionally
conservative:

- It never blocks a commit. Git aborts a commit when this hook fails, and
  `--no-verify` does not skip it, so if `acm` cannot produce a message
  (provider down, invalid output, timeout, binary missing) the hook prints a
  note and Git's default message is kept.
- It calls the `acm` binary that installed it, falling back to `acm` on
  `PATH`, so GUI Git clients with a different `PATH` still find it.
- It skips commits created by `acm` itself, avoiding recursive generation.
- It skips manual `git commit -m ...` messages.
- It skips merge, squash, template, and amend source messages.
- It resolves the hook path through Git, so linked worktrees and
  `core.hooksPath` are supported.
- It refuses to overwrite a non-`acm` hook. With `--chain` the existing hook
  is moved to `prepare-commit-msg.pre-acm` and runs first (its failure still
  aborts the commit, as before); `acm hook uninstall` puts it back.

## How Diff Selection Works

`max_input_tokens` budgets the whole prompt. What is left after the system
prompt, the instructions and any `-c` context goes to the diff, which is
reduced in stages so the model gets one coherent prompt:

```text
full diff
  ↓ too large
compact diff with --unified=0
  ↓ too large
budgeted: per-file slices of the compact diff
  ↓ not viable
truncated file list
```

The staged changes are read once, with rename detection, so a renamed file
reaches the model as a rename rather than as a new file. External diff drivers
and colour settings are ignored for the prompt.

The budgeted stage is built for large multi-file changesets (for example
agent-generated commits). Small files are included whole first and the rest of
the budget is shared among the larger files, so a dominant file gets nearly
everything the small ones do not need. Truncated files are marked
`... [hunks truncated]` and fully dropped files are counted in a trailing
`[hunks omitted for N of M files]` line, so the model knows what it is not
seeing.

Files are ranked by relevance: files with more changed lines come first, and
low-signal files — lockfiles such as `Cargo.lock` or `package-lock.json`,
minified assets, source maps, and `vendor/`/`node_modules/` content — are
demoted to the end and marked `(low-signal)` in the file list, so a huge
lockfile cannot crowd out the actual change. The file list starts with the
totals, so truncation drops the least relevant files, never the summary.

You can force a mode:

```bash
acm config set diff_mode=full
acm config set diff_mode=compact
acm config set diff_mode=budgeted
acm config set diff_mode=stat
acm config set diff_mode=auto
```

Forcing `budgeted` when the budget cannot fit any hunks (for example a very
small `max_input_tokens` with many files) falls back to a truncated file list.

If the provider still rejects the prompt as too long for its context, `acm`
halves the diff budget and retries in `auto` mode, down to 256 tokens. Only
context-length errors trigger this; rate-limit and authentication errors are
reported as they are.

## Scope Detection

`acm` derives a conventional-commit scope from the common directory of the
staged files.

```text
src/auth/login.rs + src/auth/session.rs           -> feat(auth): ...
src/llm/ollama.rs + src/llm/openai.rs             -> refactor(llm): ...
apps/web/src/components/{Button,Card}.tsx         -> feat(web/components): ...
crates/core/src/lib.rs + crates/core/src/x.rs     -> fix(core): ...
src/auth/login.rs + README.md                     -> feat: ...
```

A leading container directory (`src`, `pkg`, `lib`, `libs`, `apps`,
`packages`, `crates`) is dropped, `src` and `lib` segments are dropped
anywhere, and the scope is capped at two segments.

## Message Cleanup

Models sometimes add prose around the answer. `acm` cleans common cases:

- `<think>...</think>` reasoning blocks from reasoning models; these are also
  hidden live during streaming, replaced by a one-time `(thinking…)` note
- Markdown fences and wrapping quotes
- "Here is a commit message" preambles
- Trailing explanatory notes, including after a closing fence
- An emoji placed before the type (`✨ feat: x` becomes `feat: ✨ x`)

A `<think>` or `</think>` that a message merely *mentions* — inside the
subject or a bullet — is left alone; only genuine reasoning spans are
stripped.

The header must be `<type>(<scope>)!: <subject>` with a space after the
colon. With `one_line = true` only the header line is kept.

## Output Streams

`acm` separates the two kinds of output:

- **stderr** carries live progress: the streamed tokens, the `(thinking…)`
  note, the pager, Git's own output, warnings, and errors.
- **stdout** carries the result: the cleaned, validated commit message.

So `acm --dry-run > msg.txt` always captures exactly one complete, validated
message. When stdout and stderr are the same terminal the message has already
been shown while streaming, so it is only reprinted when cleanup changed it;
otherwise (stdout redirected, or `2>/dev/null`) it is always printed.

If the header line exceeds the conventional 72-character limit, `acm` warns on
stderr but still offers the message — the limit is advisory.

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| `cannot connect to Ollama` | Start Ollama and verify `api_url` |
| `model ... not found` | Run `ollama pull <model>` or set another model |
| `Ollama endpoint not found` | `api_url` should be the server root, e.g. `http://localhost:11434` |
| `API returned 404` | Check the OpenAI-compatible base URL rules under Providers |
| `ACM_API_KEY not set` | Set `api_key` or `ACM_API_KEY` for `openai` |
| No staged files | Run `git add`, or accept auto-staging (`--dry-run` never stages) |
| `prompt too long for the model` | `acm` retries with a smaller diff; lower `max_input_tokens` or raise the server context (`num_ctx`) |
| Editor does not open | Set `core.editor`, `GIT_EDITOR` or `EDITOR` |
| Hook does not install | An existing non-`acm` hook: use `acm hook install --chain` |
| `model returned a tool call` | That model answers with function calls; use a coder/instruct model |
| `hit the max_output_tokens cap` | Raise `max_output_tokens`, or pick a model that follows the format |
| `spent the whole max_output_tokens budget on reasoning` | The model cannot turn thinking off; raise `max_output_tokens` or pick another model |
| Request times out | Raise `timeout_secs` (large local models can take a while to load) |
| Non-conventional message | Small models (≤4B) often cannot hold the format; try a larger coder model |

### Choosing a local model

Message quality depends heavily on the model. Measured on 2026-12-02 with
Ollama 0.40.18 on a Radeon 890M iGPU, default settings, five real changesets
from this repository, two runs each:

| Model | Valid messages | First run (mean) | Repeat run (mean) | Notes |
| --- | --- | --- | --- | --- |
| `qwen3.6:35b-a3b-coding` | 10/10 | 14.3 s | 3.4 s | Fastest; accurate bulleted bodies |
| `flint:latest` | 10/10 | 17.2 s | 4.4 s | Equally accurate |
| `gemma4:12b` | 10/10 | 28.6 s | 6.5 s | Capitalises bullets |
| `gpt-oss:20b` | 6/10 | 17.5 s | 14.0 s | Ignores `think: false`; ran out of output tokens while reasoning; one header over 72 characters |

Repeat runs benefit from Ollama's prompt cache. Models that cannot turn
thinking off spend `max_output_tokens` on reasoning.

A `--dry-run` smoke check across three real changesets lives in
`scripts/smoke-local.sh`:

```bash
cargo build --release
scripts/smoke-local.sh qwen3.6:35b-a3b-coding
```

It asserts only that each result is a well-formed conventional commit with a
header within 72 characters and a bulleted (not prose) body, so it is a
usable way to compare candidate models on your own hardware.

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Tests create throwaway Git repositories and ignore your global Git config.
CI runs the same checks on Linux and macOS, plus `cargo check` on Rust 1.88.

Run the local binary:

```bash
target/release/acm --version
target/release/acm --dry-run
```

Install the release build locally:

```bash
cp target/release/acm ~/.local/bin/acm
~/.local/bin/acm --version
```

## Release Notes

Current package version: `0.4.0`.

Releases are built from tags `vX.Y.Z`. The release workflow fails unless the
tag matches the `Cargo.toml` version and formatting, clippy and tests pass:

```bash
git tag -a v0.4.0 -m "v0.4.0"
```

## License

MIT, see `LICENSE`.
