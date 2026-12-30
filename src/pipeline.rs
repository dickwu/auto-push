use crate::config::{
    self, AppConfig, Builtin, CaptureMode, OnErrorAction, PipelineCommand, PushPolicy,
};
use crate::context::CliFlags;
use crate::git::{self, Upstream};
use crate::paths::{self, Selection};
use crate::push_step::{self, Kind};
use crate::report::{Recovery, Report};
use crate::worktree::Stash;
use crate::{generate, process, push, sanitize, template, vars};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

/// Environment every pipeline shell inherits on top of the process's own.
static PIPELINE_ENV: OnceLock<Vec<(String, String)>> = OnceLock::new();

/// Make a bare `git push` in any pipeline step push to the branch's tracked
/// upstream, the way `git pull` already follows it. git's default
/// `push.default=simple` refuses when the upstream's name differs from the
/// local one (a release worktree `rel-1` tracking `origin/main`), which is
/// exactly the branch auto-push was asked to push. Scoped to the commands
/// auto-push runs through `GIT_CONFIG_*`, so nothing is written to any git
/// config and nothing leaks into the user's shell. Called once by main;
/// a second call is a no-op.
pub fn push_to_upstream_in_pipeline_env() {
    let count = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    let _ = PIPELINE_ENV.set(vec![
        (
            "GIT_CONFIG_COUNT".to_string(),
            count.saturating_add(1).to_string(),
        ),
        (
            format!("GIT_CONFIG_KEY_{count}"),
            "push.default".to_string(),
        ),
        (format!("GIT_CONFIG_VALUE_{count}"), "upstream".to_string()),
    ]);
}

/// A program every pipeline step runs through, with the pipeline env applied.
fn program(name: &str) -> std::process::Command {
    let mut command = std::process::Command::new(name);
    if let Some(env) = PIPELINE_ENV.get() {
        command.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    command
}

/// The `sh -c` invocation every shell pipeline command runs through.
fn shell(cmd: &str) -> std::process::Command {
    let mut command = program("sh");
    command.args(["-c", cmd]);
    command
}

fn prompt_confirm(question: &str) -> Result<bool> {
    use std::io::Write;

    print!("{question} [y/N] ");
    std::io::stdout().flush()?;

    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;

    let answer = input.trim().to_lowercase();
    Ok(answer == "y" || answer == "yes")
}

pub fn generation(step: &PipelineCommand) -> bool {
    step.capture.as_deref() == Some("commit_message")
}

pub fn commit_step(step: &PipelineCommand) -> bool {
    step.name == "commit" || paths::git_step(step, "commit")
}

/// Check direct Git invocations in saved steps and handlers before executing
/// anything. Arbitrary external scripts still require a trusted configuration.
fn check_git_args(args: &[&str]) -> Result<()> {
    let mut verb = "";
    for arg in args.iter().map(|a| a.trim_matches(['\'', '"'])) {
        if arg.to_ascii_lowercase().starts_with("core.hookspath=") {
            bail!("refusing a Git hook override");
        }
        if verb.is_empty() && matches!(arg, "push" | "commit" | "rebase" | "merge" | "pull") {
            verb = arg;
            continue;
        }
        if !verb.is_empty() && (arg == "--no-verify" || verb == "commit" && arg == "-n") {
            bail!("refusing to skip Git hooks");
        }
        if verb == "commit" && arg == "--amend" {
            bail!("refusing to amend existing history");
        }
        if verb == "push"
            && (arg.starts_with("--force")
                || arg == "--mirror"
                || arg.starts_with('+')
                || arg.starts_with('-') && !arg.starts_with("--") && arg.contains('f'))
        {
            bail!("refusing a force push");
        }
    }
    Ok(())
}

pub fn validate_run(
    config: &AppConfig,
    flags: &CliFlags,
    planned: &[push_step::Plan<'_>],
) -> Result<bool> {
    let mut commits = false;
    let mut pushes = false;
    for plan in planned
        .iter()
        .filter(|plan| !flags.skip.contains(&plan.step.name))
    {
        let step = plan.step;
        let kind = plan.kind;
        // Arbitrary wrappers can create commits too. Check the actual HEAD
        // change before the push and again at the end of the run.
        commits |= commit_step(step)
            || step.builtin.is_none()
                && kind == Kind::None
                && !generation(step)
                && !paths::standard_stage(step)
                && !standard_pull(step);
        pushes |= kind.upstream();
        if config.expected_base.is_some() && integrates_incoming(plan) {
            bail!(
                "--expected-base cannot safely run a custom git pull in '{}'; use a separate plain git pull step",
                step.name
            );
        }
        if step.command.as_deref() == Some("git") {
            let args = step
                .args
                .iter()
                .flatten()
                .map(String::as_str)
                .collect::<Vec<_>>();
            check_git_args(&args)?;
        }
        for shell in step
            .run
            .iter()
            .chain(&step.on_error)
            .chain(step.capture_after.iter().flatten().map(|e| &e.run))
        {
            for words in template::shell_commands(shell) {
                if words.first().is_some_and(|word| word == "git") {
                    check_git_args(&words[1..].iter().map(String::as_str).collect::<Vec<_>>())?;
                }
            }
        }
    }
    if flags.require_changes && !commits {
        bail!("--require-changes needs an active commit step");
    }
    if config.verify_pushed && !pushes {
        bail!("--verify-pushed needs an active upstream push step");
    }
    Ok(pushes)
}

fn integrates_incoming(plan: &push_step::Plan<'_>) -> bool {
    let step = plan.step;
    if plan.kind != Kind::Auxiliary && paths::git_step(step, "pull") && !standard_pull(step) {
        return true;
    }
    if plan.kind == Kind::Builtin {
        return false;
    }
    step.on_error
        .iter()
        .flat_map(|handler| template::shell_commands(handler))
        .any(|words| matches!(words.as_slice(), [cmd, verb, ..] if cmd == "git" && verb == "pull"))
}

const RESTRICTED_PULL: &str = "git pull --ff-only --no-rebase --no-autostash";

fn standard_pull(step: &PipelineCommand) -> bool {
    matches!(
        step.run.as_deref().map(str::trim),
        Some("git pull" | "git pull --ff-only")
    ) || step.command.as_deref() == Some("git")
        && step
            .args
            .as_ref()
            .is_some_and(|args| args == &["pull"] || args == &["pull", "--ff-only"])
}

fn executable(step: &PipelineCommand) -> &str {
    step.command
        .as_deref()
        .or_else(|| step.run.as_deref()?.split_whitespace().next())
        .unwrap_or("git")
}

fn command_for(step: &PipelineCommand, vars: &HashMap<String, String>) -> std::process::Command {
    if let Some(command) = &step.command {
        let mut cmd = program(command);
        for arg in step.args.iter().flatten() {
            cmd.arg(template::render_raw(arg, vars));
        }
        cmd
    } else {
        let script = step.run.as_deref().unwrap_or_default();
        if commit_step(step)
            && let Some(message) = vars.get("commit_message")
        {
            let mut cmd = shell(&template::render_commit_script(script, vars));
            cmd.arg("auto-push").arg(message);
            cmd
        } else {
            shell(&template::render_shell(script, vars))
        }
    }
}

/// Capture providers privately even on failure. Their stdout and stderr may
/// include the entire staged diff or an echoed prompt.
fn execute(
    step: &PipelineCommand,
    vars: &HashMap<String, String>,
    config: &AppConfig,
) -> Result<String> {
    let generating = generation(step);
    let deadline = if generating {
        generate::timeout(&config.generate)
    } else {
        None
    };
    let interactive = !generating && step.interactive && std::io::stdin().is_terminal();
    let name = executable(step);
    let output = process::run(&mut command_for(step, vars), deadline, interactive)
        .map_err(|error| anyhow::anyhow!("{name}: {error}"))?;
    if !output.status.success() {
        if !generating {
            sanitize::print_failure(&output);
        }
        bail!("{name} failed ({})", output.status);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !generating && step.capture.is_none() {
        print!("{}", sanitize::redact(&stdout));
        eprint!("{}", sanitize::redact(&stderr));
    }
    let captured = match step.capture_mode {
        Some(CaptureMode::Both) => format!("{stdout}\n{stderr}"),
        Some(CaptureMode::Stderr) => stderr.into_owned(),
        _ => stdout.into_owned(),
    };
    if generating {
        generate::validate_response(&captured)
            .map_err(|error| anyhow::anyhow!("{name} ({}): {error}", output.status))
    } else {
        Ok(sanitize::clean_text(&captured).trim().to_string())
    }
}

pub struct Pipeline<'a> {
    pub config: &'a AppConfig,
    pub flags: &'a CliFlags,
    pub vars: &'a mut HashMap<String, String>,
    pub lazy: &'a mut vars::LazyVarResolver,
    pub target: &'a Upstream,
    pub selection: &'a Selection,
    pub report: &'a mut Report,
    pub recovery_path: &'a Path,
}

#[derive(Default)]
struct Progress {
    stash: Stash,
    commits: Vec<push::RunCommit>,
    no_changes: bool,
}

impl Pipeline<'_> {
    pub fn run(&mut self, commands: &[push_step::Plan<'_>]) -> Result<()> {
        let mut progress = Progress::default();
        println!("[pipeline] Running {} command(s)...", commands.len());
        for (i, plan) in commands.iter().enumerate() {
            let step = plan.step;
            let start = Instant::now();
            let result = self.run_step(plan, i + 1, commands.len(), &mut progress);
            match result {
                Ok(status) => {
                    self.report.step(&step.name, status, start);
                    println!("[pipeline] {} {status}", step.name);
                }
                Err(error) => {
                    self.report.step(&step.name, "failed", start);
                    let code = if process::interrupted() {
                        "interrupted"
                    } else if generation(step) {
                        "generation_failed"
                    } else if plan.kind != Kind::None {
                        "push_failed"
                    } else if step.builtin == Some(Builtin::Restore) {
                        "restore_failed"
                    } else {
                        "step_failed"
                    };
                    self.report.fail(&step.name, code);
                    progress.stash.recover();
                    self.report.retained_stash_oid = progress.stash.oid;
                    return Err(error.context(format!("step '{}' failed", step.name)));
                }
            }
        }
        if progress.stash.oid.is_some() {
            progress.stash.recover();
            self.report.retained_stash_oid = progress.stash.oid;
            self.report.fail("unstash", "restore_failed");
            bail!("pipeline ended without restoring its stash");
        }
        if !self.flags.dry_run {
            if self.report.commit_created && self.report.push_status == "not_attempted" {
                self.report.push_status = "local_only";
                self.report.remote_contains = Some(false);
            }
            if progress.no_changes {
                self.report.status = "no_changes";
            }
            if self.flags.require_changes && !self.report.commit_created {
                self.report.fail("commit", "no_commit");
                bail!("no commit was created");
            }
            if self.config.verify_pushed && self.report.remote_contains != Some(true) {
                self.report.fail("push", "verification_failed");
                bail!("no verified push was recorded");
            }
            println!("[pipeline] All commands passed");
        }
        Ok(())
    }

    fn run_step(
        &mut self,
        plan: &push_step::Plan<'_>,
        index: usize,
        count: usize,
        progress: &mut Progress,
    ) -> Result<&'static str> {
        process::check_interrupt()?;
        let step = plan.step;
        let kind = plan.kind;
        let committing = commit_step(step) && kind != Kind::Auxiliary;
        let standard_commit = paths::standard_commit(step);
        let staging = step.name == "stage" || paths::git_step(step, "add");
        let generating = generation(step);
        let pushing = kind != Kind::None;
        let pulling = step.name == "pull" || paths::git_step(step, "pull");
        let desc = config::auto_description(step);
        println!("[pipeline] [{index}/{count}] {desc}");
        // A template can depend on a previous capture or the selected staged
        // snapshot. Resolve it at generation time, or at commit if a saved
        // pipeline has no generation step. A literal -m is already registered.
        if !self.flags.dry_run
            && !progress.no_changes
            && (generating || committing)
            && !self.vars.contains_key("commit_message")
            && let Some(template) = &self.config.generate.message_template
        {
            self.lazy.invalidate();
            self.refresh_template(template);
            self.vars.insert(
                "commit_message".into(),
                generate::message(template, self.vars)?,
            );
        }
        if generating
            && let Some(name) = &step.capture
            && let Some(message) = self.vars.get("commit_message").cloned()
        {
            self.vars.insert(name.clone(), message);
        }
        if self.flags.skip.contains(&step.name)
            || step
                .capture
                .as_ref()
                .is_some_and(|k| self.vars.contains_key(k))
            || generating
                && (self.vars.contains_key("commit_message")
                    || self.config.generate.message_template.is_some())
            || progress.no_changes && (generating || standard_commit)
        {
            return Ok("skipped");
        }
        if self.flags.dry_run {
            let display = if generating {
                format!("{} (generation arguments hidden)", executable(step))
            } else if standard_pull(step) && self.config.expected_base.is_some() {
                "check the expected base without pulling".into()
            } else if standard_pull(step) && self.selection.restricted() {
                RESTRICTED_PULL.into()
            } else if kind == Kind::Builtin {
                format!(
                    "git push {} HEAD:{}",
                    self.target.remote, self.target.branch
                )
            } else {
                resolve_command_display(step, self.vars)
            };
            println!(
                "[pipeline] [dry-run] Would run: {}",
                sanitize::redact(&display)
            );
            return Ok("preview");
        }
        if progress.stash.oid.is_some() && (staging || committing || generating || pushing) {
            bail!("refusing to proceed while this run's stash is outstanding");
        }
        if staging || committing || generating || pushing {
            git::ensure_merged()?;
        }
        if (pulling || generating || committing)
            && let Some(base) = self.report.expected_base.clone()
        {
            push::check_base(self.target, &base, self.report)?;
            if git::head()? != base {
                self.report.error_code = Some("base_mismatch");
                bail!("HEAD changed from the expected build base");
            }
        }
        if generating || committing {
            self.selection.guard()?;
            if self.config.allow_no_changes
                && (generating || standard_commit)
                && !self.selection.has_staged()?
            {
                progress.no_changes = true;
                return Ok("skipped");
            }
        }
        self.refresh(step);
        if !handle_confirm(
            step,
            self.vars,
            self.flags.force,
            self.flags.confirm,
            executable(step),
            index,
            count,
        )? {
            return Ok("skipped");
        }
        let mut captured = String::new();
        let mut status = "success";
        match step.builtin {
            Some(stash @ (Builtin::Stash | Builtin::StashUntracked)) => {
                // Keep unrelated index/worktree state in place. Git's
                // fast-forward checkout will refuse an overlapping update.
                if !self.selection.restricted() {
                    progress.stash.save(stash == Builtin::StashUntracked)?;
                }
            }
            Some(Builtin::Restore) => progress.stash.restore()?,
            _ if kind.upstream() => {
                (captured, status) = self.push(step, kind, progress)?;
            }
            _ if standard_pull(step) => {
                // Expected-base has already fetched and checked the release.
                // An unborn branch has no previous checkout to integrate.
                let before = git::head_if_exists()?;
                if self.report.expected_base.is_some() || before.is_none() {
                    return Ok("skipped");
                }
                if self.selection.restricted() {
                    let mut pull = step.clone();
                    pull.command = None;
                    pull.args = None;
                    pull.run = Some(RESTRICTED_PULL.into());
                    (captured, status) = self.run_command(&pull, kind)?;
                } else {
                    (captured, status) = self.run_command(step, kind)?;
                }
                if self.report.commit_sha.is_some() {
                    self.observe_head(before, progress, false)?;
                }
            }
            _ if staging && paths::standard_stage(step) => {
                self.selection.stage()?;
                if self.config.allow_no_changes && !self.selection.has_staged()? {
                    progress.no_changes = true;
                }
            }
            _ if standard_commit => {
                let parent = git::head_if_exists()?;
                let message = self
                    .vars
                    .get("commit_message")
                    .context("no commit message; use -m or enable generation")?;
                self.selection.commit(message)?;
                if !self.observe_head(parent, progress, true)? {
                    bail!("commit step did not create a commit");
                }
            }
            _ if generating => (captured, status) = self.run_command(step, kind)?,
            _ => (captured, status) = self.run_custom(step, progress, kind)?,
        }
        if let Some(name) = &step.capture {
            self.vars.insert(name.clone(), captured.clone());
        }
        if generating {
            self.vars.insert("commit_message".into(), captured);
        }
        self.lazy.invalidate();
        for entry in step.capture_after.iter().flatten() {
            self.refresh_template(&entry.run);
            let output = process::run(
                &mut shell(&template::render_shell(&entry.run, self.vars)),
                None,
                false,
            )?;
            if !output.status.success() && !generating {
                sanitize::print_failure(&output);
                eprintln!(
                    "[pipeline] Warning: capture '{}' failed ({})",
                    entry.name, output.status
                );
            }
            let value = sanitize::clean_text(&String::from_utf8_lossy(&output.stdout));
            self.vars.insert(entry.name.clone(), value.trim().into());
        }
        Ok(status)
    }

    /// A wrapper (for example npm version) may commit without a visible
    /// git command. A sibling commit or an optional commit may leave our
    /// HEAD alone. Never use a pull as evidence for --require-changes.
    fn observe_head(
        &mut self,
        parent: Option<String>,
        progress: &mut Progress,
        created: bool,
    ) -> Result<bool> {
        let head = git::head_if_exists()?;
        if head == parent {
            return Ok(false);
        }
        let sha = head.context("HEAD disappeared during the step")?;
        self.report.record_sha(sha.clone(), created)?;
        if created {
            progress.no_changes = false;
            if let Some(parent) = parent {
                progress.commits.push(push::RunCommit { parent, sha });
            }
        } else {
            progress.commits.clear();
        }
        self.refresh_commit_captures()?;
        Ok(true)
    }

    // Refresh the standard captures without re-executing user scripts or
    // overwriting an unrelated user variable with the same name.
    fn refresh_commit_captures(&mut self) -> Result<()> {
        for entry in self
            .config
            .pipeline
            .iter()
            .flatten()
            .flat_map(|step| step.capture_after.iter().flatten())
        {
            let Some(value) = self.vars.get_mut(&entry.name) else {
                continue;
            };
            match (entry.name.as_str(), entry.run.trim()) {
                ("commit_hash", "git rev-parse --short HEAD") => {
                    *value = git::run_git(&["rev-parse", "--short", "HEAD"])?;
                }
                ("commit_summary", "git log -1 --format=%s") => {
                    *value = git::run_git(&["log", "-1", "--format=%s"])?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn run_custom(
        &mut self,
        step: &PipelineCommand,
        progress: &mut Progress,
        kind: Kind,
    ) -> Result<(String, &'static str)> {
        let before = git::head_if_exists()?;
        let result = self.run_command(step, kind);
        // Observe a commit even if the next command in the same shell failed.
        // Keep the command's own error primary if HEAD is also unreadable.
        let created = commit_step(step) || step.name != "pull" && !paths::git_step(step, "pull");
        let observed = self.observe_head(before, progress, created);
        let output = result?;
        observed?;
        Ok(output)
    }

    fn refresh_template(&mut self, text: &str) {
        for var in vars::extract_var_references(text) {
            if vars::LazyVarResolver::dynamic_names().contains(&var.as_str()) {
                self.vars.remove(&var);
                if let Some(value) = self.lazy.get(&var) {
                    self.vars.insert(var, value);
                }
            }
        }
    }

    fn refresh(&mut self, step: &PipelineCommand) {
        // Arbitrary wrapper scripts and argv commands can mutate Git too.
        // Recompute just the variables referenced by the next command.
        self.lazy.invalidate();
        for text in step
            .run
            .iter()
            .chain(step.args.iter().flatten())
            .chain(&step.confirm)
        {
            self.refresh_template(text);
        }
    }

    fn run_command(
        &mut self,
        step: &PipelineCommand,
        kind: Kind,
    ) -> Result<(String, &'static str)> {
        match execute(step, self.vars, self.config) {
            Ok(value) => Ok((value, "success")),
            Err(error) => {
                process::check_interrupt()?;
                if generation(step)
                    && let Some(template) = &self.config.generate.fallback_message
                {
                    self.refresh_template(template);
                    let fallback = generate::message(template, self.vars)?;
                    let reason = sanitize::redact(&error.to_string());
                    eprintln!("[generate] Warning: using fallback message ({reason})");
                    self.report.fallback_used = true;
                    self.report.fallback_reason = Some(reason);
                    return Ok((fallback, "fallback"));
                }
                if let Some(handler) = &step.on_error {
                    eprintln!("[pipeline] {}", sanitize::redact(&error.to_string()));
                    self.lazy.invalidate();
                    self.refresh_template(handler);
                    println!("[pipeline] Running on_error for {}", step.name);
                    let result = process::run(
                        &mut shell(&template::render_shell(handler, self.vars)),
                        if generation(step) {
                            generate::timeout(&self.config.generate)
                        } else {
                            None
                        },
                        false,
                    );
                    if !generation(step)
                        && let Ok(out) = &result
                        && !out.status.success()
                    {
                        sanitize::print_failure(out);
                        eprintln!("[pipeline] on_error failed ({})", out.status);
                    }
                    // A saved upstream retry can be accepted only if the
                    // handler itself succeeded and custom_push proves delivery.
                    let retry = step.on_error_action.is_none() && kind == Kind::Plain;
                    if (retry || step.on_error_action == Some(OnErrorAction::Continue))
                        && let Ok(out) = result
                        && out.status.success()
                    {
                        let value = String::from_utf8_lossy(&out.stdout);
                        let captured = if generation(step) {
                            generate::validate_response(&value)?
                        } else {
                            sanitize::clean_text(&value).trim().into()
                        };
                        return Ok((captured, "recovered"));
                    }
                }
                Err(error)
            }
        }
    }

    fn push(
        &mut self,
        step: &PipelineCommand,
        kind: Kind,
        progress: &mut Progress,
    ) -> Result<(String, &'static str)> {
        if self.flags.require_changes && !self.report.commit_created && !commit_step(step) {
            self.report.error_code = Some("no_commit");
            bail!("no commit was created before push");
        }
        let before = git::head_if_exists()?;
        if self.report.commit_sha.is_some() && self.report.commit_sha != before {
            bail!("HEAD changed since commit");
        }
        if let Some(sha) = &before
            && self.report.commit_sha.is_none()
        {
            self.report.record_sha(sha.clone(), false)?;
        }
        let resumable = matches!(kind, Kind::Builtin | Kind::Plain);
        if kind != Kind::Builtin
            && !commit_step(step)
            && let Some(base) = self.report.expected_base.clone()
        {
            push::check_base(self.target, &base, self.report)?;
            if before.as_ref() != Some(&base) && self.report.based_on_expected_base != Some(true) {
                bail!("refusing to push a commit not based on expected-base");
            }
        }
        self.report.push_status = "failed";
        if resumable {
            Recovery::save(self.recovery_path, self.target, self.report)?;
        }
        let result = if kind == Kind::Builtin {
            push::push(
                self.target,
                self.config.push_policy.unwrap_or(PushPolicy::Fail),
                std::mem::take(&mut progress.commits),
                self.config.verify_pushed,
                self.report,
            )
            .map(|()| (String::new(), "success"))
        } else {
            self.custom_push(step, kind, progress)
        };
        if let Err(err) = result {
            if resumable {
                if self.report.commit_sha != before {
                    Recovery::save(self.recovery_path, self.target, self.report)?;
                }
                eprintln!(
                    "[push] Local commit retained. Check the failure and use auto-push --resume to retry this SHA."
                );
            }
            return Err(err);
        }
        self.report.push_status = "pushed";
        progress.commits.clear();
        if resumable && std::fs::remove_file(self.recovery_path).is_err() {
            eprintln!("[push] Warning: could not clear recovery state");
        }
        if kind == Kind::Builtin && self.report.commit_sha != before {
            self.refresh_commit_captures()?;
        }
        result
    }

    fn custom_push(
        &mut self,
        step: &PipelineCommand,
        kind: Kind,
        progress: &mut Progress,
    ) -> Result<(String, &'static str)> {
        let result = self.run_custom(step, progress, kind);
        match result {
            Err(error) => {
                if kind == Kind::Plain && step.on_error.is_none() && !process::interrupted() {
                    eprintln!("[push] {}", sanitize::redact(&error.to_string()));
                    // Check the post-step HEAD. Compound, sibling and tag
                    // failures cannot be recovered by proving branch delivery.
                    if let Ok(sha) = git::head()
                        && self.report.commit_sha.as_ref() == Some(&sha)
                        && push::verify(self.target, &sha, self.report).is_ok()
                    {
                        return Ok((String::new(), "recovered"));
                    }
                }
                Err(error)
            }
            Ok((captured, status)) => {
                if self.config.verify_pushed || commit_step(step) || status == "recovered" {
                    let sha = git::head()?;
                    if self.report.commit_sha.as_ref() != Some(&sha) {
                        bail!("HEAD changed before push verification");
                    }
                    push::verify(self.target, &sha, self.report).inspect_err(|_| {
                        self.report.error_code = Some("verification_failed");
                    })?;
                }
                Ok((captured, status))
            }
        }
    }
}

/// Resolve a pipeline command to its display string for logging.
fn resolve_command_display(cmd: &PipelineCommand, vars: &HashMap<String, String>) -> String {
    if let Some(builtin) = cmd.builtin {
        format!("builtin {builtin:?}")
    } else if let Some(ref run_str) = cmd.run {
        template::render_shell(run_str, vars)
    } else if let Some(ref command) = cmd.command {
        let resolved_args: Vec<String> = cmd
            .args
            .as_ref()
            .map(|args| args.iter().map(|a| template::render_raw(a, vars)).collect())
            .unwrap_or_default();
        if resolved_args.is_empty() {
            command.clone()
        } else {
            format!("{command} {}", resolved_args.join(" "))
        }
    } else {
        "(no command)".to_string()
    }
}

/// Handle confirm prompt logic. Returns true if execution should proceed.
fn handle_confirm(
    cmd: &PipelineCommand,
    vars: &HashMap<String, String>,
    force: bool,
    confirm_all: bool,
    resolved_display: &str,
    step: usize,
    total: usize,
) -> Result<bool> {
    // Determine confirm text: explicit field takes priority, then --confirm flag
    let confirm_text = if let Some(ref text) = cmd.confirm {
        Some(template::render_shell(text, vars))
    } else if confirm_all {
        Some(format!("Run '{resolved_display}'?"))
    } else {
        None
    };

    let Some(prompt_text) = confirm_text else {
        return Ok(true);
    };

    if force {
        println!("[pipeline] [{step}/{total}] Confirm auto-accepted (--force): {prompt_text}");
        return Ok(true);
    }

    if !std::io::stdin().is_terminal() {
        println!("[pipeline] [{step}/{total}] Confirm auto-accepted (no TTY): {prompt_text}");
        return Ok(true);
    }

    prompt_confirm(&prompt_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_pipeline(
        commands: &[PipelineCommand],
        vars: &mut HashMap<String, String>,
        lazy: &mut vars::LazyVarResolver,
        skip: &[String],
        dry_run: bool,
        force: bool,
        confirm: bool,
    ) -> Result<()> {
        let config = AppConfig::default();
        let flags = CliFlags {
            skip: skip.to_vec(),
            dry_run,
            force,
            confirm,
            ..Default::default()
        };
        let target = Upstream {
            remote: "origin".into(),
            branch: "main".into(),
        };
        let mut report = Report::default();
        let planned = push_step::prepare(commands, &config, &target, vars);
        Pipeline {
            config: &config,
            flags: &flags,
            vars,
            lazy,
            target: &target,
            selection: &Selection::default(),
            report: &mut report,
            recovery_path: Path::new("unused"),
        }
        .run(&planned)
    }

    fn execute_command_split(cmd: &str, interactive: bool) -> Result<(String, bool)> {
        let out = process::run(&mut shell(cmd), None, interactive)?;
        Ok((String::from_utf8(out.stdout)?, out.status.success()))
    }

    fn execute_argv(cmd: &str, args: &[String], interactive: bool) -> Result<(String, bool)> {
        let out = process::run(program(cmd).args(args), None, interactive)?;
        Ok((String::from_utf8(out.stdout)?, out.status.success()))
    }

    // -----------------------------------------------------------------------
    // execute_command_split tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_execute_command_split_stdout_only() {
        let (output, success) = execute_command_split("echo hello && echo err >&2", false).unwrap();
        assert!(success);
        assert_eq!(output.trim(), "hello");
        assert!(!output.contains("err"));
    }

    #[test]
    fn test_execute_command_split_failure() {
        let (_, success) = execute_command_split("exit 1", false).unwrap();
        assert!(!success);
    }

    // -----------------------------------------------------------------------
    // execute_argv tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_execute_argv_basic() {
        let (output, success) = execute_argv("echo", &["hello world".to_string()], false).unwrap();
        assert!(success);
        assert!(output.contains("hello world"));
    }

    #[test]
    fn test_execute_argv_failure() {
        let (_, success) = execute_argv("false", &[], false).unwrap();
        assert!(!success);
    }

    // -----------------------------------------------------------------------
    // run_pipeline tests
    // -----------------------------------------------------------------------

    fn make_lazy() -> vars::LazyVarResolver {
        vars::LazyVarResolver::new(20_000)
    }

    #[test]
    fn test_run_pipeline_basic() {
        let commands = vec![PipelineCommand {
            name: "greet".into(),
            run: Some("echo hello".into()),
            ..Default::default()
        }];
        let mut vars = HashMap::new();
        vars.insert("branch".into(), "main".into());
        let mut lazy = make_lazy();
        let result = run_pipeline(&commands, &mut vars, &mut lazy, &[], false, false, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_run_pipeline_capture_chains() {
        let commands = vec![
            PipelineCommand {
                name: "gen".into(),
                run: Some("echo world".into()),
                capture: Some("msg".into()),
                ..Default::default()
            },
            PipelineCommand {
                name: "use".into(),
                run: Some("echo {{ msg }}".into()),
                ..Default::default()
            },
        ];
        let mut vars = HashMap::new();
        let mut lazy = make_lazy();
        let result = run_pipeline(&commands, &mut vars, &mut lazy, &[], false, false, false);
        assert!(result.is_ok());
        assert_eq!(vars.get("msg").unwrap(), "world");
    }

    #[test]
    fn test_run_pipeline_skip() {
        let commands = vec![
            PipelineCommand {
                name: "skip_me".into(),
                run: Some("exit 1".into()),
                ..Default::default()
            },
            PipelineCommand {
                name: "keep".into(),
                run: Some("echo ok".into()),
                ..Default::default()
            },
        ];
        let mut vars = HashMap::new();
        let mut lazy = make_lazy();
        let result = run_pipeline(
            &commands,
            &mut vars,
            &mut lazy,
            &["skip_me".to_string()],
            false,
            false,
            false,
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_run_pipeline_m_flag_skips_generate() {
        let commands = vec![
            PipelineCommand {
                name: "gen".into(),
                run: Some("exit 1".into()),
                capture: Some("commit_message".into()),
                ..Default::default()
            },
            PipelineCommand {
                name: "use_message".into(),
                run: Some("echo ok".into()),
                ..Default::default()
            },
        ];
        let mut vars = HashMap::new();
        vars.insert("commit_message".to_string(), "manual msg".to_string());
        let mut lazy = make_lazy();
        let result = run_pipeline(&commands, &mut vars, &mut lazy, &[], false, false, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_run_pipeline_dry_run() {
        let commands = vec![PipelineCommand {
            name: "fail".into(),
            run: Some("exit 1".into()),
            ..Default::default()
        }];
        let mut vars = HashMap::new();
        let mut lazy = make_lazy();
        let result = run_pipeline(&commands, &mut vars, &mut lazy, &[], true, false, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_run_pipeline_capture_after() {
        let commands = vec![PipelineCommand {
            name: "multi".into(),
            run: Some("echo ok".into()),
            capture_after: Some(vec![
                crate::config::CaptureAfterEntry {
                    name: "var_a".into(),
                    run: "echo alpha".into(),
                },
                crate::config::CaptureAfterEntry {
                    name: "var_b".into(),
                    run: "echo beta".into(),
                },
            ]),
            ..Default::default()
        }];
        let mut vars = HashMap::new();
        let mut lazy = make_lazy();
        let result = run_pipeline(&commands, &mut vars, &mut lazy, &[], false, false, false);
        assert!(result.is_ok());
        assert_eq!(vars.get("var_a").unwrap(), "alpha");
        assert_eq!(vars.get("var_b").unwrap(), "beta");
    }

    #[test]
    fn test_run_pipeline_on_error() {
        let commands = vec![PipelineCommand {
            name: "fail".into(),
            run: Some("exit 1".into()),
            on_error: Some("echo recovered".into()),
            ..Default::default()
        }];
        let mut vars = HashMap::new();
        let mut lazy = make_lazy();
        let result = run_pipeline(&commands, &mut vars, &mut lazy, &[], false, false, false);
        // Should still fail (on_error runs but pipeline still bails)
        assert!(result.is_err());
    }

    #[test]
    fn test_run_pipeline_argv_mode() {
        let commands = vec![PipelineCommand {
            name: "argv_echo".into(),
            command: Some("echo".into()),
            args: Some(vec!["hello".into(), "argv".into()]),
            ..Default::default()
        }];
        let mut vars = HashMap::new();
        let mut lazy = make_lazy();
        let result = run_pipeline(&commands, &mut vars, &mut lazy, &[], false, false, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_run_pipeline_argv_with_capture() {
        let commands = vec![PipelineCommand {
            name: "cap_argv".into(),
            command: Some("echo".into()),
            args: Some(vec!["captured_value".into()]),
            capture: Some("my_var".into()),
            ..Default::default()
        }];
        let mut vars = HashMap::new();
        let mut lazy = make_lazy();
        let result = run_pipeline(&commands, &mut vars, &mut lazy, &[], false, false, false);
        assert!(result.is_ok());
        assert_eq!(vars.get("my_var").unwrap(), "captured_value");
    }

    #[test]
    fn test_run_pipeline_empty() {
        let mut vars = HashMap::new();
        let mut lazy = make_lazy();
        let result = run_pipeline(&[], &mut vars, &mut lazy, &[], false, false, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_resolve_command_display_shell() {
        let cmd = PipelineCommand {
            name: "test".into(),
            run: Some("echo {{ branch }}".into()),
            ..Default::default()
        };
        let mut vars = HashMap::new();
        vars.insert("branch".into(), "main".into());
        let display = resolve_command_display(&cmd, &vars);
        assert!(display.contains("main"));
    }

    #[test]
    fn test_resolve_command_display_argv() {
        let cmd = PipelineCommand {
            name: "test".into(),
            command: Some("git".into()),
            args: Some(vec!["push".into(), "{{ remote }}".into()]),
            ..Default::default()
        };
        let mut vars = HashMap::new();
        vars.insert("remote".into(), "origin".into());
        let display = resolve_command_display(&cmd, &vars);
        assert_eq!(display, "git push origin");
    }

    #[test]
    fn test_resolve_command_display_no_command() {
        let cmd = PipelineCommand {
            name: "empty".into(),
            ..Default::default()
        };
        let display = resolve_command_display(&cmd, &HashMap::new());
        assert_eq!(display, "(no command)");
    }
}
