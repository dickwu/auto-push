# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

**auto-push** is a Rust CLI tool that automates the git workflow: pull, stage, generate commit messages (via configurable AI provider), commit, and push — all in one command.

Requires Git 2.31 or later, or Git 2.38 or later for `--push-policy rebase`. An AI CLI is optional for manual and deterministic messages. The runtime targets macOS and Linux.

## Build & Development

```bash
cargo build                  # Debug build
cargo build --release        # Release build
cargo run -- [args]          # Run with arguments
cargo test                   # Run all tests
cargo test test_name         # Run a single test
cargo clippy --all-targets -- -D warnings  # Lint every target
cargo fmt                    # Format
cargo fmt -- --check         # Check formatting without modifying
```

## Architecture

Rust binary crate, edition 2024. The default pipeline is `stash → pull → unstash → stage → generate → commit → push`. First-run detection can insert project checks. Version 0.10.0 adds the release safeguards described in README.md. Keep the 0.9.0 tracked-upstream behavior when local and remote names differ.

- `src/main.rs` parses clap flags, resolves invocation-relative paths before changing to the repository root, validates config and selection, dispatches diagnostics or resume, and publishes results on failure as well as success. Keep the run lock alive through publication.
- `src/config.rs` loads defaults, global, shared and local config, then branch overrides. `--config` replaces the two repository layers. Discovery is read-only. Keep initialization separate from validation. Arrays replace earlier arrays. Migrate only exact legacy stash pairs, including smart-init’s untracked variant. Warn about remaining blind pops. Keep top-level options usable with saved pipelines.
- `src/context.rs` holds preflight and compatibility flags. `src/preflight.rs` and `src/git.rs` discover the repository, branch, Git directories and upstream. A differently named local branch still pushes to its upstream branch. Read-only Git probes disable optional index writes.
- `src/pipeline.rs` orchestrates built-ins, shell and argv steps, confirmations, captures, skip rules, per-step timing, recovery and stash cleanup. Ordinary pulls honor Git settings. Restricted pulls fast-forward only and expected-base runs check without integrating. Record the actual HEAD after custom steps even if a later command fails. Treat custom scripts as trusted code.
- `src/push_step.rs` classifies saved pushes for preflight, previews and execution. Only an entire plain `push` step can be upgraded. Never substitute the current repository’s push for a tag, deploy, sibling or compound step. Announce any replacement of a saved `on_error` handler. A successful plain upstream retry must verify the post-handler HEAD. Other recovery is opt-in.
- `src/process.rs` supervises child process groups, drains stdout and stderr concurrently, enforces deadlines and handles Ctrl-C, SIGTERM and SIGHUP. Keep untimed TTY children in the foreground. Disable Git and OpenSSH prompts for noninteractive runs. Allow graceful cleanup before killing a process group. Signal handlers only set an atomic flag. The main thread performs cleanup.
- `src/generate.rs` builds prompts, validates provider responses and renders deterministic messages. Preserve precedence of `-m`, message template, then generation with optional fallback. Identify message generation by `capture: commit_message`. Never log rendered AI prompts or failed AI output. Show redacted failure output for other steps and Git hooks.
- `src/vars.rs` validates CLI and config variables and resolves current staged data lazily. `src/template.rs` handles shell quoting and raw argv values. `src/sanitize.rs` cleans captures and redacts diagnostics.
- `src/worktree.rs` owns nonblocking worktree/common Git locks and stash recovery by OID. Apply with the index, verify the reflog entry, then drop. Never blindly pop the top stash.
- `src/paths.rs` uses Git pathspecs, NUL-delimited file lists and literal filenames. Scope the staged diff, guard new secrets and conflict markers, and pass messages as argv. Restricted commits use explicit paths and leave unrelated index and worktree state intact. Keep the credential guard limited to data files. `--allow-sensitive` permits them for one invocation and can expose their diff to AI.
- `src/push.rs` handles remote fetch and ancestry checks, build-base gates, porcelain failure classification, bounded retries and the narrow unpublished-commit rebase. Check for multiple push URLs before mutation and retry transient verification fetch failures. Never force-push, bypass Git hooks or rebase an expected-base release.
- `src/report.rs` owns atomic JSON publication, bounded completion notification and per-worktree recovery records. Keep `docs/result.schema.json` and README.md synchronized with the result contract.
- `src/doctor.rs` checks executables without launching them. No preview mode may initialize config, fetch, run pipeline commands or acquire a mutating lock.
- `src/smart_init.rs` validates AI-proposed pipelines and handles the interactive walkthrough. `src/scan.rs` builds the gitignore-aware repository fingerprint and redacts credentials.

## CI/CD

- `.github/workflows/ci.yml` — Runs on push/PR to main: fmt, clippy, test, build
- `.github/workflows/release.yml` — Triggered by `v*` tags: builds macOS/Linux (x86_64 + aarch64) tarballs, creates the GitHub release, then auto-rewrites the Homebrew formula in the separate `dickwu/homebrew-tap` repo (via `HOMEBREW_TAP_TOKEN`)
- `Formula/auto-push.rb` — Vestigial local copy; the live formula lives in `dickwu/homebrew-tap` and is rewritten by CI each release — don't hand-edit sha256s here
- `install.sh` — Cross-platform install script for Linux/macOS

## Releasing

Bump `version` in `Cargo.toml`, commit (`chore: release vX.Y.Z`), then:

```bash
git tag vX.Y.Z && git push origin vX.Y.Z
```

Everything downstream is automated: binaries, GitHub release, Homebrew tap update. No manual sha256 edits.

## Conventions

- Follow `cargo clippy` and `cargo fmt` defaults
- No `unwrap()` in non-test code — use `?` or explicit error handling
- Validate all external input (CLI args, git output, AI provider responses)

## Gotchas

- CLI flags `--stage-all`, `--no-pre-push`, `--no-after-push`, `--no-hooks` are parsed but never read (dead since the pipeline rewrite); `--no-submodules` maps to `--skip submodules`, which matches no default step. Don't build on them.
- The `structured_output` config field is set but never read — dead knob.
- Deep merge replaces arrays wholesale: a repo config's `pipeline` fully overrides the default pipeline, no concatenation.
- Integration tests use `tests/common/mod.rs` to isolate HOME, clear inherited Git overrides, disable global/system Git config and limit repository discovery. Reuse `isolated`, `auto_push_bin`, `git_in` and `PipelineWorkspace` for every subprocess. A non-repository fixture under `target/` can otherwise discover and mutate the developer checkout.
- Use temporary local bare remotes, fake provider scripts and real hooks for regression tests. Do not use a live user config, remote, or AI service.
- `tests/gwd.rs` exercises ten saved configurations using six distinct JSON fixtures in `tests/fixtures/gwd/`. Run only the isolated tests. The live build scripts perform releases.
