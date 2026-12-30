use crate::config::{
    self, AppConfig, Builtin, CaptureMode, OnErrorAction, PipelineCommand, PushPolicy,
};
use crate::context::CliFlags;
use crate::git::{self, Upstream};
use crate::paths::{self, Selection};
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
    step.name == "generate" || step.capture.as_deref() == Some("commit_message")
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

pub fn validate_run(config: &AppConfig, skip: &[String], require_changes: bool) -> Result<()> {
    let mut commits = false;
    let mut pushes = false;
    for step in config
        .pipeline
        .iter()
        .flatten()
        .filter(|step| !skip.contains(&step.name))
    {
        commits |= commit_step(step);
        pushes |= push_step(step);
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
    if require_changes && !commits {
        bail!("--require-changes needs an active commit step");
    }
    if config.verify_pushed && !pushes {
        bail!("--verify-pushed needs an active push step");
    }
    Ok(())
}

pub fn push_step(step: &PipelineCommand) -> bool {
    step.name == "push" || step.builtin == Some(Builtin::Push) || paths::git_step(step, "push")
}

pub fn builtin_push(step: &PipelineCommand, config: &AppConfig) -> bool {
    if step.builtin == Some(Builtin::Push) {
        return true;
    }
    if !push_step(step) {
        return false;
    }
    if config.push_policy.is_some() || config.expected_base.is_some() {
        return true;
    }
    let legacy = step.command.as_deref() == Some("git")
        && step.args.as_ref().is_some_and(|args| {
            args == &["push"]
                || args == &["push", "origin", "{{ branch }}"]
                || args == &["push", "{{ upstream_remote }}", "{{ push_refspec }}"]
        })
        || matches!(
            step.run.as_deref(),
            Some(
                "git push"
                    | "git push origin {{ branch }}"
                    | "git push {{ remote }} {{ branch }}"
                    | "git push {{ upstream_remote }} {{ push_refspec }}"
            )
        );
    legacy
        && matches!(
            step.on_error.as_deref(),
            None | Some(
                "sleep 2 && git push origin {{ branch }}"
                    | "sleep 2 && git pull {{ upstream_remote }} {{ upstream_branch }} && git push {{ upstream_remote }} {{ push_refspec }}"
            )
        )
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
        let diagnostic = if generating {
            String::new()
        } else {
            sanitize::diagnostic(&output.stderr)
        };
        bail!("{name} failed ({}){diagnostic}", output.status);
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
    pub fn run(&mut self, commands: &[PipelineCommand]) -> Result<()> {
        let mut progress = Progress::default();
        println!("[pipeline] Running {} command(s)...", commands.len());
        for (i, step) in commands.iter().enumerate() {
            let start = Instant::now();
            let result = self.run_step(step, i + 1, commands.len(), &mut progress);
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
                    } else if push_step(step) {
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
            println!("[pipeline] All commands passed");
        }
        Ok(())
    }

    fn run_step(
        &mut self,
        step: &PipelineCommand,
        index: usize,
        count: usize,
        progress: &mut Progress,
    ) -> Result<&'static str> {
        process::check_interrupt()?;
        let committing = commit_step(step);
        let staging = step.name == "stage" || paths::git_step(step, "add");
        let generating = generation(step);
        let pushing = push_step(step);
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
            || progress.no_changes && (generating || committing)
        {
            return Ok("skipped");
        }
        if self.flags.dry_run {
            let display = if generating {
                format!("{} (generation arguments hidden)", executable(step))
            } else if pushing && builtin_push(step, self.config) {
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
            if self.config.allow_no_changes && !self.selection.has_staged()? {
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
            Some(Builtin::Stash) => {
                // Keep unrelated index/worktree state in place. Git's
                // fast-forward checkout will refuse an overlapping update.
                if !self.selection.restricted() {
                    progress.stash.save()?;
                }
            }
            Some(Builtin::Restore) => progress.stash.restore()?,
            _ if pushing => {
                self.push(step, progress)?;
            }
            _ if pulling && step.run.as_deref() == Some("git pull") => {
                // A release has already fetched and checked this exact base.
                // Never do a second, unguarded fetch-and-integrate.
                if self.report.expected_base.is_none() {
                    let mut pull = step.clone();
                    pull.run = Some("git pull --ff-only --no-rebase --no-autostash".into());
                    (captured, status) = self.run_command(&pull)?;
                }
            }
            _ if staging && paths::standard_stage(step) => {
                self.selection.stage()?;
                if self.config.allow_no_changes && !self.selection.has_staged()? {
                    progress.no_changes = true;
                }
            }
            _ if committing => {
                let parent = git::head()?;
                if paths::standard_commit(step) {
                    let message = self
                        .vars
                        .get("commit_message")
                        .context("no commit message; use -m or enable generation")?;
                    self.selection.commit(message)?;
                } else {
                    (captured, status) = self.run_command(step)?;
                }
                if git::head()? == parent {
                    bail!("commit step did not create a commit");
                }
                self.report.record_head(true)?;
                progress.commits.push(push::RunCommit {
                    parent,
                    sha: self
                        .report
                        .commit_sha
                        .clone()
                        .context("missing new commit")?,
                });
            }
            _ => (captured, status) = self.run_command(step)?,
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
            let value = sanitize::clean_text(&String::from_utf8_lossy(&output.stdout));
            self.vars.insert(entry.name.clone(), value.trim().into());
        }
        Ok(status)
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

    fn run_command(&mut self, step: &PipelineCommand) -> Result<(String, &'static str)> {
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
                    if step.on_error_action == Some(OnErrorAction::Continue)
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

    fn push(&mut self, step: &PipelineCommand, progress: &mut Progress) -> Result<()> {
        if self.report.commit_sha.is_none() {
            self.report.record_head(false)?;
        }
        let sha = self
            .report
            .commit_sha
            .clone()
            .context("missing commit SHA")?;
        if git::head()? != sha {
            bail!("HEAD changed since commit");
        }
        self.report.push_status = "failed";
        Recovery::save(self.recovery_path, self.target, self.report)?;
        let result = if builtin_push(step, self.config) {
            push::push(
                self.target,
                self.config.push_policy.unwrap_or(PushPolicy::Fail),
                std::mem::take(&mut progress.commits),
                self.config.verify_pushed,
                self.report,
            )
        } else {
            match self.run_command(step) {
                Ok((_, status)) if self.config.verify_pushed || status == "recovered" => {
                    push::verify(self.target, &sha, self.report)
                }
                Ok(_) => Ok(()),
                Err(error) => push::verify(self.target, &sha, self.report).map_err(|_| error),
            }
        };
        if let Err(err) = result {
            if self.report.commit_sha.as_deref() != Some(&sha) {
                Recovery::save(self.recovery_path, self.target, self.report)?;
            }
            eprintln!(
                "[push] Local commit retained. Check the failure and use auto-push --resume to retry this SHA."
            );
            return Err(err);
        }
        self.report.push_status = "pushed";
        progress.commits.clear();
        if std::fs::remove_file(self.recovery_path).is_err() {
            eprintln!("[push] Warning: could not clear recovery state");
        }
        if self.report.commit_sha.as_deref() != Some(&sha) {
            self.vars.insert(
                "commit_hash".into(),
                git::run_git(&["rev-parse", "--short", "HEAD"])?,
            );
        }
        Ok(())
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
        .run(commands)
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
