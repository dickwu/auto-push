# auto-push

Run a configurable Git pipeline to pull, stage, generate a commit message, commit, and push to the tracked upstream. For release builds, pin the base, select the version files, supply a deterministic message, and verify delivery.

## Prerequisites

- [Git 2.31 or later](https://github.com/git/git/blob/master/Documentation/RelNotes/2.31.0.adoc) for absolute Git paths. Use [Git 2.38 or later](https://github.com/git/git/blob/master/Documentation/RelNotes/2.38.0.adoc) for `--push-policy rebase`, which disables automatic ref updates with `--no-update-refs`.
- For AI messages, [claude](https://claude.ai/code) (default), [codex](https://github.com/openai/codex), [ollama](https://ollama.com), or any custom CLI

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

## Release builds

Record the commit **before** building. Run the second command in the same checkout once the build has updated its version files. Keep the result outside the worktree or under its Git directory.

```bash
build_base=$(git rev-parse HEAD)
# Build and update the version files here.
auto-push --require-config --expected-base "$build_base" --push-policy fail \
  --path package.json --path 'src-tauri/tauri.conf.json' --require-changes \
  --var release_version=1.0.458 --message-template 'chore(release): v{{ release_version }}' \
  --verify-pushed --result-file "$(git rev-parse --git-dir)/release-result.json"
```

If the remote moved, inspect `incoming_commits` and rebuild from the intended source before releasing. If the push failed and the branch and history still match, fix the transport or server issue and retry the same SHA.

```bash
auto-push --resume --result-file "$(git rev-parse --git-dir)/release-result.json"
```

### Minimum versions

Use auto-push **0.10.0** or later for the release command above. Check `auto-push --version` before upgrading a job. Older binaries can silently ignore new JSON keys.

| Feature | Minimum auto-push |
|---|---|
| Pipeline, `--skip`, `--var key=value` | v0.7.0 |
| Push to the tracked remote branch even when the local name differs | v0.9.0 |
| Fallback and deterministic message templates, custom generation deadlines, CLI variables in validation | 0.10.0 |
| Owned stash/restore, legacy pair migration, conflict guards | 0.10.0 |
| `on_error_action`, JSON result v1, verification, resume and completion hook | 0.10.0 |
| Built-in push policies, retries, `--expected-base` and live staged variables | 0.10.0 |
| Path selection, sensitive-file guard, no-op and required-change modes | 0.10.0 |
| Read-only previews, `--doctor`, explicit/required/shared config and unknown-key warnings | 0.10.0 |
| Process locks and linked-worktree serialization | 0.10.0 |

### Upgrading from 0.9.x

Keep your saved pipeline. Config layers still replace the entire `pipeline` array, and compatibility upgrades happen in memory. Run `auto-push --doctor` and `auto-push --dry-run` to inspect the target and commands before a release.

- A plain `git pull` honors your Git merge or rebase settings. With path restrictions, auto-push uses a fast-forward-only pull with rebase and autostash disabled. With `--expected-base`, it checks the remote without integrating changes. On an unborn branch it skips the built-in stash and ordinary pull so the first commit can be pushed to an empty remote.
- A saved step named `push` can use the built-in policy when the whole step is one plain upstream push. The old same-name branch templates are recognized so a release branch still lands on its tracked branch. Auto-push announces when it replaces a saved `on_error` retry. In particular, the old sleep/pull/push retry now uses bounded network retries and the default policy stops on a race.
- Tag pushes, other remotes, deploy mappings such as `main:production`, push options, runtime destinations and compound shell commands run as written. An auxiliary push does not record delivery of the main branch. A failed sibling, tag or deploy command fails the run even if the main commit is already upstream.
- Review any saved steps and handlers that use `--no-verify`, `git commit -n`, `--amend`, hook overrides, force refspecs, `--force*` or `--mirror`. Auto-push refuses these direct Git operations before making changes. External scripts are trusted code and must follow the same rules.
- Failed checks, pulls and Git hooks print their redacted output. AI prompts and failed provider output remain private. Untimed commands stay in the foreground on a terminal. Without a terminal, Git prompts are disabled and OpenSSH runs with `BatchMode=yes`. Configure credentials in advance for unattended jobs.

### Choose the message

1. `-m 'literal message'` wins over all other options and skips generation.
2. `--message-template` or `generate.message_template` renders a message from current variables and skips AI. Supply release values with repeated `--var name=value`. Undefined template values fail the run.
3. Otherwise, the configured generation step supplies the message. Set `--fallback-message` or `generate.fallback_message` to recover from a missing executable, nonzero exit, timeout, empty response, or a recognized provider error such as a quota limit. A successful provider message wins. A failed generation without fallback stops the run.

```bash
auto-push --var release_version=1.0.458 \
  --fallback-message 'chore(release): v{{ release_version }}' --generate-timeout-secs 15
```

The top-level keys `message_template` and `fallback_message` also work as aliases for their `generate` settings. The timeout covers shell and argv steps with `"capture": "commit_message"`. A step named `generate` without that capture runs as an ordinary command even with `-m`. Set `generate.timeout_secs` in seconds. Zero or unset gives 60 seconds with fallback and no deadline otherwise. A timeout terminates the command's process group, including ordinary shell children. The terminal warning and `fallback_reason` give a short reason. Failed AI output, prompts, and diffs are withheld. Standard commits pass the message as a Git argument. Custom shell commit steps receive the message as `$1` when rendering `{{ commit_message }}`.

### Stash, conflicts, and locks

The default stash saves tracked changes under a unique name. Restore applies **only that OID** with `--index` to preserve the staged/unstaged split. No stash means no restore. The entry is dropped only after a clean apply. On a failed pull or an interrupt (Ctrl-C, SIGTERM or SIGHUP), auto-push makes a best-effort restore. It stops before staging, committing or pushing with an unmerged index, and refuses new conflict markers in the staged diff. A Markdown heading underline of `=======` is allowed.

For a retained stash, inspect `git stash show <oid>`. Resolve any existing Git operation first. In a clean worktree, recover with `git stash apply --index <oid>`. If restoring the index fails, try `git stash apply <oid>` in a clean worktree. This restores file changes without reconstructing the staged split. Check the restored files before manually dropping the corresponding entry. Startup warns about earlier auto-push stashes and leaves them alone.

The exact legacy pair `git stash push -m 'auto-push auto-stash' || true` and `git stash pop || true` upgrades in memory. The older documented label `'auto-push'` is recognized too. The 0.9.x smart-init pair `git stash --include-untracked` and `git stash pop` upgrades to `stash_untracked` and `restore`, preserving untracked files. Other commands are left as written. Startup warns about remaining `git stash pop` commands. Set `"safe_stash": false` only to keep the original legacy shell behavior, which can pop an unrelated stash.

A mutating run takes a nonblocking OS lock in the worktree Git directory and serializes linked worktrees using their common Git directory. A second run fails with `locked` and the last recorded PID when available. The PID is advisory after a crash. The OS releases the lock on exit or death. The lock file remains for reuse. Read-only commands can run concurrently.

### Push policy and build identity

The built-in push uses `git push --porcelain` with the resolved upstream refspec. It requires a single push URL and checks this before staging or committing. A bare custom push with a separate Git push remote or refspec keeps that route. Set `--push-policy fail` or `"push_policy": "fail"` to select the built-in operation for a plain `push` step. Neither this option nor `--expected-base` replaces a compound command. No built-in command forces a push, skips Git hooks or amends history.

- **fail** is the default. Stop on a non-fast-forward. Authentication, protected-branch and server hook rejections stop immediately. Pushes and upstream tip fetches each get up to three attempts for transient transport errors, with bounded backoff. A failed push still prints its error. Only a single plain push to the tracked upstream can recover by proving delivery after a lost response.
- **rebase** is for ordinary development. The upstream must contain the parent of this run's first unpublished commit. The worktree and index must be clean of tracked changes. The engine checks advertised remote refs for prior publication and can fetch missing history for that check. It refuses to rebase when history is shallow or publication cannot be ruled out. Only the exact linear sequence of commits recorded during this run can be replayed. A conflicting rebase is aborted. The retry limit and upstream target stay the same.
- **`--expected-base <sha>`** or `expected_base` takes precedence over rebase. The local checkout must start at that commit. The release checks the fetched upstream before pull, generation, commit and push. It skips a plain pull and refuses custom pull commands that could integrate incoming changes. A newer or divergent remote stops the run with `remote_moved` and lists incoming SHAs. The local work stays recoverable. A later decision to integrate changes requires a new run with the intended base.

`--verify-pushed` or `verify_pushed` checks the actual push destination. An exact tip and a tip that has advanced to a descendant both establish delivery. A missing commit fails verification. A successful push without verification has no independent proof. An intentionally skipped push leaves a new commit `local_only`. A combined `git commit … && git push` records and verifies the resulting HEAD. Custom scripts that commit between steps also update the result. A sibling commit or a successful optional commit such as `git commit -m update || true` can leave this checkout unchanged.

A saved custom `on_error` handler runs on failure unless the startup notice explicitly upgrades it to built-in retries. A successful retry of a plain upstream push must pass verification against HEAD after the handler, including after a merge or rebase. Other handlers need `"on_error_action": "continue"` to recover. An explicit `"on_error_action": "fail"` keeps the step failed.

`--resume` reads `auto-push-resume.json` in the worktree's Git directory, verifies the branch, HEAD, push destination and history, and retries the recorded SHA only. It never reruns the pipeline, generates a message, creates a commit, or rebases. An already delivered SHA is verified without another push. Skipped, auxiliary and compound pushes create no recovery record. Check the affected repositories and any later commands separately after a compound failure.

### Select files and handle no changes

`--path <pathspec>` is repeatable (alias `--include`). CLI paths replace the config `include` array. `--exclude` adds exclusions to the config `exclude` array. Use repository-relative Git pathspecs and quote globs so the shell does not expand them.

```bash
auto-push --path 'version files/*.json' --path=-version --exclude '*/scratch*' -m 'chore: bump'
auto-push --dry-run --path package.json
```

Matching additions, modifications and deletions are staged. Only selected paths are passed to the standard commit, even with unrelated files already staged. The generated diff is scoped too. In restricted mode, the built-in stash leaves the index and worktree in place. A fast-forward that would overwrite local work stops. Unsupported custom stage or commit steps are refused before the pipeline runs. Without selection, the standard stage includes all ordinary changes.

New sensitive filenames such as `.env`, `.env.*`, private keys, `.npmrc`, `.netrc` and common credential files block staging or commit. Only the filename is reported. Names such as `auth.json`, `credentials.yaml`, `auth.toml` and `credentials.ini` are guarded, while `auth.test.ts`, `auth.vue` and `auth.md` are ordinary source files. The template exceptions are `.env.example`, `.env.sample` and `.env.template`. Existing tracked files can still be edited. Review the diff for embedded secrets. Use `--allow-sensitive` (alias `--allow-sensitive-files`) only for a reviewed exception. It permits newly added sensitive files for this invocation, including in the diff supplied to an AI provider. Use a manual message and a narrow path for a non-secret fixture.

```bash
auto-push --allow-sensitive --path tests/fixtures/auth.json -m 'test: add dummy credentials'
```

`--allow-no-changes` (alias `--allow-noop`) or `"allow_no_changes": true` skips message generation and the standard commit when nothing selected changed. Custom commands still run as written. Push can still deliver earlier local commits. A successful no-op exits zero with status `no_changes`. Use `--require-changes` to override this setting and require a new commit.

### Result file and completion hook

`--result-file <path>` writes one JSON object by atomic replacement on success or failure, including preflight failures. The parent directory must exist. Use a dedicated output file. Git's index, auto-push lock and recovery files, configuration files and symlinks are rejected as destinations. CLI paths are relative to the caller's directory. The config key `result_file` is relative to the repository root. Use a separate path per concurrent job. Human-readable progress stays on the terminal.

The [version 1 JSON Schema](docs/result.schema.json) defines the complete object. All fields are present. Unknown or unavailable values are `null`.

| Fields | Meaning |
|---|---|
| `schema_version`, `status` | `1` and `success`, `no_changes` or `failed`. Failure exits nonzero. |
| `repository`, `local_branch`, `target_remote`, `target_branch` | Absolute repository path and resolved source and destination names |
| `commit_sha`, `commit_message`, `commit_created` | Full Git object ID, actual message and whether this invocation created the commit |
| `push_status`, `remote_contains`, `verification` | `not_attempted`, `local_only`, `pushed` or `failed`. Containment is true, false, or null when unknown. Verification is `exact`, `advanced`, `missing` or null. |
| `fallback_used`, `fallback_reason` | Whether fallback supplied the message and why |
| `steps` | Ordered objects with `name`, `status` and `duration_ms`. Step status is `success`, `failed`, `skipped`, `fallback`, `recovered` or `preview`. |
| `failed_step`, `error_code`, `retained_stash_oid` | Failed step or phase, machine-readable error and any retained stash OID |
| `expected_base`, `based_on_expected_base`, `incoming_commits` | Resolved build SHA, direct-parent match and list of incoming commit SHAs |

To notify another program, use `--completion-hook <executable>` or a config object. The program receives its configured arguments followed by the absolute result path, also available as `AUTO_PUSH_RESULT_FILE`. It runs after the file is published on success or failure. It defaults to 10 seconds, bounded to 1–60 seconds. Notification failure or timeout produces a warning and preserves the pipeline outcome. With a hook and no result path, the file defaults to `auto-push-result.json` inside the worktree Git directory.

```json
{
  "generate": {
    "fallback_message": "chore(release): v{{ release_version }}",
    "timeout_secs": 30
  },
  "push_policy": "fail",
  "verify_pushed": true,
  "include": ["package.json", "src-tauri/tauri.conf.json"],
  "exclude": ["**/examples/**"],
  "completion_hook": {
    "command": "./scripts/notify",
    "args": ["release"],
    "timeout_secs": 5
  }
}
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

On an ordinary first run without a project config, auto-push detects the project type and available provider, writes `.auto-push.json`, and adds the existing personal-config ignore entry. Path-restricted, required-change and no-op runs keep first-run defaults in memory to avoid unrelated edits. The shared filename is never added to `.gitignore` automatically.

### Inspect a checkout

- `--show-config` prints the merged JSON to stdout. `--dry-run` previews steps and selected files. `--doctor` lists the version, config sources, changes, stashes, Git operations in progress, upstream target, program availability, AI command, hooks and signing settings. It looks up executables without running them. Shell checks are best effort for compound scripts.
- All three modes bypass the mutating lock, initialization, fetch, AI, pipeline commands, configured result files and notification hooks. An explicit `--result-file` still requests an output artifact. Without a project file they explain that a normal run would create one.
- `--config <path>` replaces the shared and local layers for one invocation. `--require-config` fails before initialization if there is no explicit, shared or local file. A global file alone does not meet that requirement.
- Unknown config keys and unknown `--skip` names produce warnings. An active, unreplaced step named `push` that directly names a different literal branch on the upstream remote stops before any mutation. Correct that branch or use `{"name":"push","builtin":"push"}`. Custom destinations and compound commands produce warnings so you can review their targets. Only use configuration and executable scripts you trust.

### Config layering (like git config)

| Layer | Location | Purpose |
|-------|----------|---------|
| Built-in defaults | hardcoded | Conventional commits, standard pipeline |
| Global config | `~/.auto-push.json` | User-level preferences across all repos |
| Shared config | `<repo>/.auto-push.shared.json` | Optional tracked defaults for new clones and worktrees |
| Local config | `<repo>/.auto-push.json` | Optional personal or project overrides |
| Branch overrides | Matching `branches` entries in the merged config | Branch-specific rules |
| CLI flags | `--skip`, `--var`, `-m`, etc. | One-time overrides |

Each layer deep-merges into the previous one. Arrays such as `pipeline` replace the whole earlier array. Commit `.auto-push.shared.json` for a shared team workflow. A local file can set only options and inherit the pipeline. A config containing only options uses the built-in pipeline. Existing saved pipelines can use the flags and top-level settings above without editing their arrays.

### Pipeline

The `pipeline` array defines every step of the workflow. Each entry is a command that runs in order:

```json
{
  "pipeline": [
    { "name": "stash",    "builtin": "stash" },
    { "name": "pull",     "run": "git pull" },
    { "name": "unstash",  "builtin": "restore" },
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
      "command": "git",
      "args": ["commit", "-m", "{{ commit_message }}"],
      "capture_after": [
        { "name": "commit_hash", "run": "git rev-parse --short HEAD" },
        { "name": "commit_summary", "run": "git log -1 --format=%s" }
      ]
    },
    { "name": "push", "builtin": "push" }
  ]
}
```

**Where a push goes.** The built-in push follows the tracked remote branch. For a release worktree named `rel-1` tracking `origin/main`, the preflight line reads `[preflight] rel-1 -> origin/main` and `{{ push_refspec }}` is `HEAD:main`. Without an upstream, the default target is the local branch name on the default remote. Use `--skip pull` for an existing branch with no configured pull source.

In a checkout with an upstream, auto-push sets `push.default=upstream` in the pipeline environment only. Git still honors explicit refspecs and configured push remotes inside custom commands. A sibling step such as the following runs in that repository and leaves the main branch's push status alone.

```json
{ "name": "publish-library", "run": "cd ../lib && git add -A && git commit -m 'Update library' && git push" }
```

### Execution modes

**Built-in mode** (`builtin` field) runs `stash`, `stash_untracked`, `restore` or `push` with the safety and recovery rules above. Choose exactly one of `builtin`, `run`, or `command` for a step.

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
| `builtin` | string | Engine operation, one of `stash`, `stash_untracked`, `restore`, `push` |
| `run` | string | Shell command (mutually exclusive with `command`) |
| `command` | string | Program to execute directly (mutually exclusive with `run`) |
| `args` | string[] | Arguments for `command` mode |
| `description` | string | Human-readable summary (auto-generated if omitted) |
| `capture` | string | Store stdout into a named template variable |
| `capture_after` | array | Run additional commands post-success to capture variables |
| `capture_mode` | string | What to capture: `"stdout"` (default), `"stderr"`, `"both"` |
| `on_error` | string | Shell command to run if the main command fails |
| `on_error_action` | string | `continue` accepts a successful handler. A plain upstream retry can recover by verified delivery unless set to `fail`. |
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

Pipeline references are checked after merging CLI variables.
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

Each step is a built-in operation, a shell command or an argv command. Use `--skip <name>` to skip a step. The engine refuses to stage, commit or push with an outstanding owned stash.

## CLI Reference

| Flag | Description |
|---|---|
| `--skip <name>` | Skip a pipeline command by name (repeatable) |
| `--var <key>=<value>` | Override or add a template variable (repeatable) |
| `-m <message>` | Use a manual message and skip commit-message generation |
| `--fallback-message <template>` | Supply a deterministic fallback on generation failure |
| `--message-template <template>` | Render a message and skip AI |
| `--generate-timeout-secs <n>` | Set the generation deadline |
| `--result-file <path>` | Write a versioned JSON outcome |
| `--completion-hook <executable>` | Notify a program with the result path |
| `--verify-pushed` | Require evidence of remote containment |
| `--resume` | Retry only the recorded existing commit |
| `--push-policy fail\|rebase` | Choose how a built-in or plain upstream push handles races |
| `--expected-base <sha>` | Require the build base and stop on incoming changes |
| `--path <pathspec>`, `--exclude <pattern>` | Repeat to restrict staged and committed paths |
| `--allow-sensitive` | Allow new credential files for this invocation, including in the AI diff |
| `--allow-no-changes`, `--require-changes` | Allow an empty selection or require a new commit |
| `--doctor` | Inspect local readiness without running providers or checks |
| `--config <path>`, `--require-config` | Select an explicit config or prevent auto-init |
| `--dry-run` | Preview commands and selected files without executing |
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
| `--rebase` | Use `--push-policy rebase` for a race involving a new development commit |

## Releasing

Tag a version to trigger the release CI:

```bash
git tag v0.1.0
git push origin v0.1.0
```

This builds binaries for macOS (x86_64, aarch64) and Linux (x86_64, aarch64) and creates a GitHub release. macOS binaries are Developer ID signed with the hardened runtime and notarized before they are packaged.

## License

MIT
