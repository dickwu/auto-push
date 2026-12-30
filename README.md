# auto-push

CLI tool that automates the git workflow: pull, stage, generate commit messages with AI, and push — in one command. Fully configurable via a pipeline of shell commands in `.auto-push.json`.

## Prerequisites

- [git](https://git-scm.com)
- An AI CLI: [claude](https://claude.ai/code) (default), [codex](https://github.com/openai/codex), [ollama](https://ollama.com), or any custom CLI

## Install

### macOS (Homebrew)

```bash
brew install dickwu/tap/auto-push
```

Release binaries for macOS are Developer ID signed and Apple-notarized.

### Linux / macOS (script)

```bash
curl -fsSL https://raw.githubusercontent.com/dickwu/auto-push/main/install.sh | bash
```

Or install to a custom directory:

```bash
INSTALL_DIR=~/.local/bin curl -fsSL https://raw.githubusercontent.com/dickwu/auto-push/main/install.sh | bash
```

### From source

```bash
cargo install --git https://github.com/dickwu/auto-push
```

## Usage

```bash
# Pull, stage all, generate commit message, commit, and push
auto-push

# Review before each step
auto-push --confirm

# Dry run — see what would happen
auto-push --dry-run

# Skip specific pipeline steps
auto-push --skip pull --skip tests

# Commit only, skip push
auto-push --skip push

# Use your own commit message (auto-skips AI generation)
auto-push -m "feat: add user auth"

# Override template variables from CLI
auto-push --var slack_channel=#urgent

# Use a different AI provider for this run
auto-push --provider codex

# Show the merged config for the current branch
auto-push --show-config

# Generate a project-tailored .auto-push.json with AI assistance
auto-push --smart-init

# Smart-init without interactive confirmation prompts
auto-push --smart-init --yes
```

## Smart Init

`--smart-init` generates a project-tailored `.auto-push.json` by scanning your repository and asking your AI provider to build a pipeline suited to your stack.

```bash
auto-push --smart-init
```

### What it does

1. **Scans the project** — reads manifest files (`package.json`, `Cargo.toml`, `pyproject.toml`, etc.), CI configs (`.github/workflows/`, `.gitlab-ci.yml`, etc.), Docker files, and git remotes. Credentials in remote URLs are redacted before anything is sent to the AI.

2. **Detects your workspace layout** — identifies sub-workspaces and monorepos (npm workspaces, Cargo workspace, Lerna, Nx, pnpm-workspace.yaml), auto-labeling known directories like `src-tauri` or `packages/*`.

3. **Calls your AI provider** — sends the project fingerprint and file tree as context. The AI returns a structured JSON pipeline that includes the 7 core steps (stash, pull, unstash, stage, generate, commit, push) plus project-specific steps like `cargo test`, `npm run lint`, or `pnpm build`. Pass `--provider` to choose which AI is used for generation and to have that provider written into the generated `generate` step.

4. **Walks you through the result** — shows each proposed step with its confidence level (`high`, `medium`, `low`) and any alternatives. You can accept, edit, or remove each step interactively.

5. **Writes `.auto-push.json`** — the final approved pipeline is written to disk. If a config file already exists, you are prompted before it is overwritten.

Pass `--yes` to skip all interactive prompts, including the overwrite confirmation and non-dangerous step confirmations:

```bash
auto-push --smart-init --yes
```

### Safety

Smart-init validates every AI-generated command before presenting it. Steps containing patterns like `curl | sh`, `eval`, `sudo`, `rm -rf /`, or pipe-to-shell are rejected outright and never shown or written. If no AI provider is detected (claude, codex, ollama), smart-init falls back to the standard heuristic init.

## Configuration

auto-push is configured via `.auto-push.json`. On first run, it auto-creates one with smart defaults — detecting your AI provider and project type.

### Config layering (like git config)

| Layer | Location | Purpose |
|-------|----------|---------|
| Built-in defaults | hardcoded | Conventional commits, standard pipeline |
| Global config | `~/.auto-push.json` | User-level preferences across all repos |
| Repo config | `<repo>/.auto-push.json` | Project-level settings |
| Branch overrides | `branches` key in repo config | Branch-specific rules |
| CLI flags | `--skip`, `--var`, `-m`, etc. | One-time overrides |

Each layer deep-merges into the previous. Arrays (like `pipeline`) are replaced, not merged.

### Pipeline

The `pipeline` array defines every step of the workflow. Each entry is a command that runs in order:

```json
{
  "pipeline": [
    { "name": "stash",    "run": "git stash push -m 'auto-push' || true" },
    { "name": "pull",     "run": "git pull" },
    { "name": "unstash",  "run": "git stash pop || true" },
    { "name": "tests",    "run": "cargo test" },
    { "name": "lint",     "run": "cargo clippy -- -D warnings" },
    { "name": "stage",    "run": "git add -A" },
    {
      "name": "generate",
      "command": "claude",
      "args": ["-p", "{{ diff }}", "--system-prompt", "{{ system_prompt }}", "--output-format", "text", "--no-session-persistence", "--tools", ""],
      "capture": "commit_message"
    },
    {
      "name": "commit",
      "run": "git commit -m '{{ commit_message }}'",
      "capture_after": [
        { "name": "commit_hash", "run": "git rev-parse --short HEAD" },
        { "name": "commit_summary", "run": "git log -1 --format=%s" }
      ]
    },
    {
      "name": "push",
      "run": "git push {{ upstream_remote }} {{ push_refspec }}",
      "on_error": "sleep 2 && git pull {{ upstream_remote }} {{ upstream_branch }} && git push {{ upstream_remote }} {{ push_refspec }}"
    }
  ]
}
```

**Where a push goes.** A push lands on the branch's *upstream*, by its name on the remote —
the same branch `git pull` follows. For `main` tracking `origin/main` that is `main`; for a
release worktree checked out as `rel-1` from `origin/main` it is still `main`
(`{{ push_refspec }}` is `HEAD:main`), not a new remote `rel-1`. The preflight line names it:
`[preflight] rel-1 -> origin/main`. A branch with no upstream pushes its own name to the
default remote. The same rule is applied to a bare `git push` inside any pipeline step: while
the pipeline runs, git sees `push.default=upstream` through `GIT_CONFIG_*` environment
variables, so nothing is written to your git config.

### Two execution modes

**Shell mode** (`run` field) — command passed to `sh -c`. Good for simple commands:

```json
{ "name": "tests", "run": "cargo test" }
```

**Argv mode** (`command` + `args` fields) — arguments passed directly, no shell escaping issues. Recommended for AI providers where prompts contain quotes, newlines, and large diffs:

```json
{
  "name": "generate",
  "command": "claude",
  "args": ["-p", "{{ diff }}", "--system-prompt", "{{ system_prompt }}"],
  "capture": "commit_message"
}
```

### Command fields

| Field | Type | Description |
|---|---|---|
| `name` | string | Unique identifier (used by `--skip`) |
| `run` | string | Shell command (mutually exclusive with `command`) |
| `command` | string | Program to execute directly (mutually exclusive with `run`) |
| `args` | string[] | Arguments for `command` mode |
| `description` | string | Human-readable summary (auto-generated if omitted) |
| `capture` | string | Store stdout into a named template variable |
| `capture_after` | array | Run additional commands post-success to capture variables |
| `capture_mode` | string | What to capture: `"stdout"` (default), `"stderr"`, `"both"` |
| `on_error` | string | Shell command to run if the main command fails |
| `confirm` | string | Prompt for confirmation before running |
| `interactive` | bool | Give the command full TTY access (disables capture) |

### Template variables

Variables are available in `run`, `args`, `on_error`, and `confirm` fields via `{{ var_name }}` syntax.

**Built-in variables:**

| Variable | Description |
|---|---|
| `{{ branch }}` | Current branch name (local) |
| `{{ remote }}` | Remote name (e.g. `origin`) |
| `{{ upstream_remote }}` | Remote the branch tracks (`origin`); the default remote when it tracks nothing |
| `{{ upstream_branch }}` | Name of the tracked branch **on the remote** (`main` for `rel-1` → `origin/main`); the local name when untracked |
| `{{ push_refspec }}` | What to push to land HEAD on the tracked branch: `HEAD:main`; the local branch name when untracked |
| `{{ remote_url }}` | Remote URL |
| `{{ repo_root }}` | Repository root path |
| `{{ diff }}` | Staged diff (dynamic, recomputed after git changes) |
| `{{ diff_stat }}` | Staged diff stats |
| `{{ staged_files }}` | List of staged files |
| `{{ staged_count }}` | Number of staged files |
| `{{ system_prompt }}` | AI system prompt (from generate config) |
| `{{ style_suffix }}` | Commit style rules |

**Captured variables** — output from earlier pipeline commands:

| Variable | Source |
|---|---|
| `{{ commit_message }}` | Captured from `generate` command |
| `{{ commit_hash }}` | Captured via `capture_after` on `commit` |
| `{{ commit_summary }}` | Captured via `capture_after` on `commit` |

**User variables** — defined in config:

```json
{
  "vars": { "slack_channel": "#deploys", "team": "backend" },
  "pipeline": [
    { "name": "notify", "run": "echo 'Pushed by {{ team }} to {{ slack_channel }}'" }
  ]
}
```

### Structured variable access

**JSON dot-path** — access fields when a captured value is JSON:

```
{{ plan.0.message }}     → first element's "message" field
{{ result.status }}      → field on an object
{{ items.length }}       → array length
```

**Regex extraction** — extract parts of a value:

```
{{ version:/v(\d+\.\d+\.\d+)/ }}   → "1.2.3"
{{ output:/error: (.*)/ }}          → "file not found"
```

### Variable validation

auto-push validates all template variables at config load time:
- No duplicate variable names across built-ins, user vars, and captures
- Every `{{ var }}` reference must be resolvable at that point in the pipeline
- Forward references (using a var before the command that captures it) produce clear errors

### AI providers

The `generate` metadata section configures commit style and system prompts:

```json
{
  "generate": {
    "commit_style": {
      "format": "conventional",
      "types": ["feat", "fix", "refactor", "docs", "test", "chore", "perf", "ci"],
      "max_length": 72,
      "include_body": true
    },
    "max_diff_bytes": 20000
  }
}
```

The actual AI invocation is a pipeline command — you control exactly how it's called.

### Branch overrides

Override any config per branch using glob patterns:

```json
{
  "branches": {
    "main": { "pipeline": [] },
    "feature/*": {
      "generate": { "commit_style": { "max_length": 100 } }
    }
  }
}
```

### Legacy config migration

Old configs using `pre_push`/`after_push` arrays are automatically migrated to the `pipeline` format at runtime with a deprecation warning. Update your config to use `pipeline` directly.

## How it works

```
         ┌─────────────┐
         │  auto-push   │
         └──────┬───────┘
                │
         ┌──────▼───────┐
      1. │  Preflight     │  validate git state
         └──────┬───────┘
                │
         ┌──────▼───────┐
      2. │  Load config   │  .auto-push.json (auto-init if missing)
         └──────┬───────┘
                │
         ┌──────▼───────┐
      3. │  Build vars    │  static + dynamic + user vars
         └──────┬───────┘
                │
         ┌──────▼───────┐
      4. │  Pipeline      │  execute each command in order:
         │  engine        │  stash → pull → unstash → tests →
         │                │  stage → generate → commit → push
         └──────┬───────┘
                │
                ▼
             Done
```

Each pipeline step is a configurable shell command. Skip any step with `--skip <name>`.

## CLI Reference

| Flag | Description |
|---|---|
| `--skip <name>` | Skip a pipeline command by name (repeatable) |
| `--var <key>=<value>` | Override or add a template variable (repeatable) |
| `-m <message>` | Use a manual commit message (auto-skips generate) |
| `--dry-run` | Preview without executing |
| `--confirm` | Prompt before each step |
| `--force` | Auto-accept all confirmation prompts |
| `--provider <name>` | Override the generate command's provider |
| `--show-config` | Show merged config and exit |
| `--smart-init` | AI-assisted interactive setup — scans the project and generates a tailored pipeline |
| `--yes` | Auto-accept non-dangerous steps during `--smart-init` (requires `--smart-init`) |

**Deprecated flags** (kept for one major version):

| Old flag | Use instead |
|---|---|
| `--no-pull` | `--skip pull` |
| `--no-push` | `--skip push` |
| `--no-generate` | `--skip generate` |
| `--no-stash` | `--skip stash` |
| `--rebase` | Set `git pull --rebase` in your pipeline |

## Releasing

Tag a version to trigger the release CI:

```bash
git tag v0.1.0
git push origin v0.1.0
```

This builds binaries for macOS (x86_64, aarch64) and Linux (x86_64, aarch64) and creates a GitHub release. macOS binaries are Developer ID signed with the hardened runtime and notarized before they are packaged.

## License

MIT
