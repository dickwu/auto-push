mod config;
mod context;
mod doctor;
mod generate;
mod git;
mod paths;
mod pipeline;
mod preflight;
mod process;
mod push;
mod push_step;
mod report;
mod sanitize;
mod scan;
mod smart_init;
mod template;
mod vars;
mod worktree;

use anyhow::{Context, Result, bail};
use clap::Parser;
use config::ProviderConfig;
use report::{Recovery, Report};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

fn parse_var_override(s: &str) -> Result<(String, String), String> {
    let parts: Vec<&str> = s.splitn(2, '=').collect();
    if parts.len() != 2 {
        return Err("Invalid --var format. Expected key=value.".into());
    }
    if !vars::is_valid_var_name(parts[0]) {
        return Err("Invalid --var name. Expected an identifier.".into());
    }
    Ok((parts[0].to_string(), parts[1].to_string()))
}

#[derive(Parser)]
#[command(
    name = "auto-push",
    version,
    about = "Automate your git workflow: pull, stage, generate AI commit messages, and push — all in one command",
    long_about = "Run a configurable Git pipeline with optional AI generation. Push to the tracked upstream, or preview locally with --dry-run."
)]
struct Cli {
    /// Use this template if generation fails, times out, or returns an invalid message
    #[arg(long)]
    fallback_message: Option<String>,

    /// Render a commit message without running AI (-m takes precedence)
    #[arg(long)]
    message_template: Option<String>,

    /// Override generate.timeout_secs
    #[arg(long, alias = "timeout-secs")]
    generate_timeout_secs: Option<u64>,

    /// Atomically write a versioned JSON result, including on failure
    #[arg(long)]
    result_file: Option<PathBuf>,

    /// Query the actual upstream and require it to contain the expected commit
    #[arg(long)]
    verify_pushed: bool,

    /// Retry a recorded push without pulling, staging, generating or committing
    #[arg(long, conflicts_with_all=["dry_run","show_config","doctor","smart_init","no_push","message","message_template","skip","path"])]
    resume: bool,

    /// Select retry behavior for the built-in or a plain upstream push step
    #[arg(long, value_enum)]
    push_policy: Option<config::PushPolicy>,

    /// Require this build base and refuse incoming remote commits
    #[arg(long, value_name = "SHA")]
    expected_base: Option<String>,

    /// Stage and commit only matching Git pathspecs (repeatable)
    #[arg(
        long,
        visible_alias = "include",
        value_name = "PATHSPEC",
        allow_hyphen_values = true
    )]
    path: Vec<String>,

    /// Exclude matching paths (repeatable)
    #[arg(long, value_name = "PATTERN", allow_hyphen_values = true)]
    exclude: Vec<String>,

    /// Allow newly added credential files for this run (they may be sent to AI)
    #[arg(long, visible_alias = "allow-sensitive-files")]
    allow_sensitive: bool,

    /// Skip generation and commit when nothing selected changed, still run push
    #[arg(
        long,
        visible_alias = "allow-noop",
        alias = "no-op",
        alias = "allow-empty-changes",
        conflicts_with = "require_changes"
    )]
    allow_no_changes: bool,

    /// Override allow_no_changes and require a new commit
    #[arg(long, alias = "require-commit")]
    require_changes: bool,

    /// Inspect configuration, programs and Git state without executing the pipeline
    #[arg(long, conflicts_with_all=["show_config","dry_run","smart_init"])]
    doctor: bool,

    /// Use this file instead of the shared and local layers
    #[arg(long, value_name = "PATH", conflicts_with = "smart_init")]
    config: Option<PathBuf>,

    /// Require an explicit, shared or local configuration
    #[arg(long, conflicts_with = "smart_init")]
    require_config: bool,

    /// Best-effort program receiving the result path as its final argument
    #[arg(long, value_name = "EXECUTABLE")]
    completion_hook: Option<String>,

    /// Stage all changes before committing (enabled by default)
    #[arg(short = 'a', long, default_value_t = true)]
    stage_all: bool,

    /// Skip pushing to remote after committing
    #[arg(long)]
    no_push: bool,

    /// Skip pulling from remote before committing
    #[arg(long)]
    no_pull: bool,

    /// Skip submodule handling
    #[arg(long)]
    no_submodules: bool,

    /// Skip the stash step
    #[arg(long)]
    no_stash: bool,

    /// Legacy compatibility flag (use --skip for a pipeline step)
    #[arg(long)]
    no_pre_push: bool,

    /// Legacy compatibility flag (use --skip for a pipeline step)
    #[arg(long)]
    no_after_push: bool,

    /// Legacy compatibility flag (Git hooks always run)
    #[arg(long)]
    no_hooks: bool,

    /// Skip AI generation (requires -m or a message template)
    #[arg(long)]
    no_generate: bool,

    /// Review and confirm before each action
    #[arg(short = 'c', long)]
    confirm: bool,

    /// Preview what would happen without making any changes
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Use a custom commit message instead of generating one with AI
    #[arg(short = 'm', long)]
    message: Option<String>,

    /// Auto-accept pipeline confirmation prompts (never force a push)
    #[arg(short = 'f', long)]
    force: bool,

    /// Deprecated compatibility flag. Use --push-policy rebase for development
    #[arg(short = 'r', long)]
    rebase: bool,

    /// Override the AI provider for this run (e.g. --provider codex)
    #[arg(long)]
    provider: Option<String>,

    /// Show the merged config (global + local + branch) and exit
    #[arg(long)]
    show_config: bool,

    /// Run AI-assisted smart initialization to generate a project-tailored pipeline
    #[arg(long, conflicts_with_all=["show_config","dry_run"])]
    smart_init: bool,

    /// Auto-accept non-dangerous steps during --smart-init (skip interactive prompts)
    #[arg(long, requires = "smart_init")]
    yes: bool,

    /// Skip specific pipeline commands by name (repeatable)
    #[arg(long, action = clap::ArgAction::Append)]
    skip: Vec<String>,

    /// Override or add template variables (repeatable, format: key=value)
    #[arg(long = "var", value_parser = parse_var_override, action = clap::ArgAction::Append)]
    var_overrides: Vec<(String, String)>,
}

#[derive(Default)]
struct Run {
    report: Report,
    output: Option<PathBuf>,
    hook: Option<config::CompletionHook>,
    // The guard outlives report publication and completion notification.
    lock: Option<worktree::RunLock>,
    phase: &'static str,
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            // clap also takes this path for successful --help and --version
            // exits, before it can return a populated Cli.
            let mut args = std::env::args_os().skip(1).take_while(|arg| arg != "--");
            while let Some(arg) = args.next() {
                let path = if arg == "--result-file" {
                    args.next().map(PathBuf::from)
                } else {
                    arg.to_str()
                        .and_then(|s| s.strip_prefix("--result-file="))
                        .map(PathBuf::from)
                };
                if let Some(path) = path {
                    let mut report = Report::default();
                    if error.use_stderr() {
                        report.fail("arguments", "invalid_arguments");
                    }
                    if let Err(err) = report.finish(&path, None) {
                        let _ = error.print();
                        eprintln!("[result] {err}");
                        return ExitCode::FAILURE;
                    }
                    break;
                }
            }
            error.exit();
        }
    };
    let mut run = Run {
        output: cli.result_file.clone(),
        phase: "preflight",
        ..Default::default()
    };
    let result = run.execute(cli);
    if let Err(ref err) = result {
        run.report.fail(run.phase, run.phase);
        eprintln!(
            "Error [{}]: {}",
            run.report.error_code.unwrap_or("failed"),
            sanitize::redact(&format!("{err:#}"))
        );
    }
    if let Some(path) = &run.output
        && let Err(err) = run.report.finish(path, run.hook.as_ref())
    {
        eprintln!("[result] {err:#}");
        return ExitCode::FAILURE;
    }
    if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn smart_init(cli: &Cli, root: &Path) -> Result<()> {
    let config_file = config::config_path(root);
    if config_file.exists() && !cli.yes {
        print!("[smart-init] .auto-push.json already exists. Overwrite? [y/N] ");
        std::io::Write::flush(&mut std::io::stdout())?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            println!("[smart-init] Aborted.");
            return Ok(());
        }
    }
    // Use --provider flag if given, otherwise auto-detect from PATH
    let smart_init_provider = if let Some(ref name) = cli.provider {
        Some(ProviderConfig::Preset(name.clone()))
    } else {
        config::detect_provider_for_smart_init()
    };
    if let Some(provider) = smart_init_provider {
        return smart_init::run_smart_init(root, &provider, 60, cli.yes);
    }
    eprintln!(
        "[smart-init] No AI provider detected (claude, codex, ollama). \
             Falling back to heuristic init."
    );
    config::auto_init_heuristic(root)?;
    Ok(())
}

fn apply_overrides(cli: &mut Cli, config: &mut config::AppConfig) -> Result<context::CliFlags> {
    if let Some(name) = &cli.provider {
        config.generate.provider = Some(ProviderConfig::Preset(name.clone()));
        config.generate.structured_output = None;
        if let Some(step) = config
            .pipeline
            .iter_mut()
            .flatten()
            .find(|step| pipeline::generation(step))
        {
            let replacement = config::build_generate_command(&config.generate)?;
            step.run = None;
            step.command = replacement.command;
            step.args = replacement.args;
        }
    }
    if let Some(value) = cli.generate_timeout_secs {
        config.generate.timeout_secs = value;
    }
    if cli.fallback_message.is_some() {
        config.generate.fallback_message = cli.fallback_message.take();
    }
    if cli.message_template.is_some() {
        config.generate.message_template = cli.message_template.take();
    }
    if cli.expected_base.is_some() {
        config.expected_base = cli.expected_base.take();
    }
    if !cli.path.is_empty() {
        config.include = std::mem::take(&mut cli.path);
    }
    config.exclude.append(&mut cli.exclude);
    config.allow_no_changes =
        !cli.require_changes && (config.allow_no_changes || cli.allow_no_changes);
    config.push_policy = cli.push_policy.or(config.push_policy);
    if cli.no_generate && cli.message.is_none() && config.generate.message_template.is_none() {
        bail!("No commit message: use -m or --message-template, or remove --no-generate");
    }
    let mut cli_flags = context::CliFlags {
        stage_all: cli.stage_all,
        require_changes: cli.require_changes,
        no_push: cli.no_push,
        no_pull: cli.no_pull,
        no_stash: cli.no_stash,
        no_submodules: cli.no_submodules,
        no_pre_push: cli.no_pre_push,
        no_after_push: cli.no_after_push,
        no_hooks: cli.no_hooks,
        no_generate: cli.no_generate,
        confirm: cli.confirm,
        dry_run: cli.dry_run,
        message: cli.message.take(),
        force: cli.force,
        rebase: cli.rebase,
        provider_override: cli.provider.take(),
        skip: std::mem::take(&mut cli.skip),
        var_overrides: std::mem::take(&mut cli.var_overrides),
    };

    // Apply deprecation flags (--no-pull -> --skip pull, etc.)
    context::apply_deprecation_flags(&mut cli_flags);

    context::apply_var_overrides(&mut config.vars, &cli_flags.var_overrides)?;
    // An explicit local-only run overrides the configured default.
    config.verify_pushed = cli.verify_pushed
        || (config.verify_pushed && !cli_flags.skip.iter().any(|name| name == "push"));
    Ok(cli_flags)
}

impl Run {
    fn acquire_lock(&mut self, dir: &Path) -> Result<()> {
        self.phase = "lock";
        self.lock = Some(worktree::RunLock::acquire(dir).inspect_err(|e| {
            if e.is::<worktree::Busy>() {
                self.report.error_code = Some("locked");
            }
        })?);
        self.phase = "preflight";
        Ok(())
    }

    fn execute(&mut self, mut cli: Cli) -> Result<()> {
        let read_only = cli.dry_run || cli.show_config || cli.doctor;
        if !cli.show_config {
            println!("auto-push v{}", env!("CARGO_PKG_VERSION"));
        }
        let invocation = std::env::current_dir()?;
        if let Some(path) = &mut self.output {
            *path = invocation.join(&*path);
            report::validate_output(path)?;
        }
        if let Some(path) = &mut cli.config {
            *path = invocation.join(&*path);
        }
        if !read_only {
            process::install_handlers()?;
            self.hook = cli
                .completion_hook
                .take()
                .map(|command| config::CompletionHook {
                    command,
                    args: vec![],
                    timeout_secs: 10,
                });
        }
        git::ensure_git_repo()?;
        let root = PathBuf::from(git::repo_root()?);
        self.report.repository = Some(root.clone());
        std::env::set_current_dir(&root)?;
        let git_dir = git::git_dir()?;
        let recovery_path = git_dir.join("auto-push-resume.json");
        if !read_only && let Err(err) = worktree::check_busy() {
            if err.is::<worktree::Busy>() {
                self.report.fail("lock", "locked");
            }
            return Err(err);
        }
        self.report.local_branch = git::run_git(&["symbolic-ref", "--short", "HEAD"]).ok();
        let branch = self.report.local_branch.as_deref().unwrap_or("HEAD");
        if cli.smart_init {
            self.acquire_lock(&git_dir)?;
            preflight::check(false)?;
            return smart_init(&cli, &root);
        }

        self.phase = "config";
        let loaded = config::load(&root, branch, cli.config.as_deref(), cli.require_config)?;
        let mut config = loaded.config;
        if !read_only {
            if self.output.is_none() {
                self.output = config.result_file.as_ref().map(|path| root.join(path));
            }
            if self.hook.is_none() {
                self.hook = config.completion_hook.take();
            }
            if self.hook.is_some() && self.output.is_none() {
                self.output = Some(git_dir.join("auto-push-result.json"));
            }
            if let Some(path) = &self.output {
                report::validate_output(path)?;
            }
        }
        self.phase = "preflight";
        let info = preflight::check(read_only)?;
        let target = info.upstream.clone().unwrap_or_else(|| git::Upstream {
            remote: info.remote.clone(),
            branch: info.branch.clone(),
        });
        self.report.target(&target);

        self.phase = "config";
        let initial = if loaded.needs_init {
            config.pipeline.clone()
        } else {
            None
        };
        let cli_flags = apply_overrides(&mut cli, &mut config)?;
        let mut vars = vars::build_static_vars(
            &info.branch,
            &info.remote,
            &git::remote_url(&info.remote),
            info.repo_root
                .to_str()
                .context("non-UTF-8 repository path")?,
            info.upstream.as_ref(),
            &config.generate,
        );
        vars.extend(config.vars.clone());
        let commands = config.pipeline.as_deref().unwrap_or_default();
        if !cli.resume {
            for name in &cli_flags.skip {
                if !commands.iter().any(|c| &c.name == name) {
                    eprintln!("Warning: unknown --skip step '{name}'");
                }
            }
            let mut known = config.vars.clone();
            if cli_flags.message.is_some() || config.generate.message_template.is_some() {
                if !commands
                    .iter()
                    .any(|c| c.capture.as_deref() == Some("commit_message"))
                {
                    known.insert("commit_message".into(), String::new());
                }
                if let Some(message) = &cli_flags.message {
                    if message.trim().is_empty() {
                        bail!("empty manual commit message");
                    }
                    vars.insert("commit_message".into(), message.clone());
                }
            }
            vars::validate_var_registry(commands, &known)?;
        }
        let mut selection =
            paths::Selection::new(&config.include, &config.exclude, cli.allow_sensitive)?;
        if let Some(path) = &self.output {
            selection.exclude_output(&root, path)?;
        }
        if !cli.resume {
            selection.validate_pipeline(commands)?;
        }
        if read_only && loaded.needs_init {
            eprintln!(
                "[config] Using in-memory defaults. A normal run would create .auto-push.json"
            );
        }
        let planned = if cli.resume {
            Vec::new()
        } else {
            push_step::prepare(commands, &config, &target, &vars)
        };
        if doctor::warn_push_targets(&config, &target, &planned, &cli_flags.skip) && !read_only {
            bail!(
                "an explicit push destination differs from upstream; use builtin push or correct the saved branch name"
            );
        }
        if cli.show_config {
            println!("{}", serde_json::to_string_pretty(&config)?);
            return Ok(());
        }
        if cli.doctor {
            return doctor::run(&config, &loaded.sources, &target, &vars);
        }
        if read_only {
            println!("[dry-run] Files that would be committed:");
            let active = || {
                commands
                    .iter()
                    .filter(|step| !cli_flags.skip.contains(&step.name))
            };
            if active().any(pipeline::commit_step) {
                let stages =
                    active().any(|step| step.name == "stage" || paths::git_step(step, "add"));
                for file in selection.preview(stages)? {
                    println!("  {file}");
                }
            }
        } else {
            let pushes = cli.resume || pipeline::validate_run(&config, &cli_flags, &planned)?;
            self.phase = "preflight";
            if pushes || config.expected_base.is_some() {
                push::validate_destination(&target)?;
            }
            self.acquire_lock(&git_dir)?;
            worktree::warn_stashes()?;
            if cli.resume {
                self.phase = "resume";
                return self.resume(&recovery_path, &target, config.expected_base.as_deref());
            }
            if let Some(raw) = &config.expected_base {
                let base = push::resolve_base(raw)?;
                self.report.expected_base = Some(base.clone());
                push::check_base(&target, &base, &mut self.report)?;
                if git::head()? != base {
                    self.report.error_code = Some("base_mismatch");
                    bail!("HEAD is not the expected build base {base}");
                }
            }
            // A limited release or a no-op must not introduce unrelated edits
            // to .gitignore or turn a clean tree into a maintenance commit.
            if let Some(initial) = initial
                && !selection.restricted()
                && !config.allow_no_changes
                && !cli.require_changes
            {
                config::write_initial_config(&root, &initial)?;
            }
        }
        if info.upstream.is_some() {
            pipeline::push_to_upstream_in_pipeline_env();
        }
        self.phase = "pipeline";
        let mut lazy = vars::LazyVarResolver::new(config.generate.max_diff_bytes);
        lazy.paths.clone_from(&selection.specs);
        pipeline::Pipeline {
            config: &config,
            flags: &cli_flags,
            vars: &mut vars,
            lazy: &mut lazy,
            target: &target,
            selection: &selection,
            report: &mut self.report,
            recovery_path: &recovery_path,
        }
        .run(&planned)
    }

    fn resume(&mut self, path: &Path, target: &git::Upstream, base: Option<&str>) -> Result<()> {
        let state = Recovery::load(path, target)?;
        if let Some(raw) = base {
            let supplied = push::resolve_base(raw)?;
            if state
                .expected_base
                .as_ref()
                .is_some_and(|recorded| *recorded != supplied)
            {
                bail!("expected-base differs from the recorded release");
            }
            self.report.expected_base = Some(supplied);
        } else {
            self.report.expected_base = state.expected_base;
        }
        self.report.record_head(false)?;
        self.report.push_status = "failed";
        let start = Instant::now();
        let result = push::resume(target, state.previous_tip.as_deref(), &mut self.report);
        self.report.step(
            "push",
            if result.is_ok() { "success" } else { "failed" },
            start,
        );
        if let Err(err) = result {
            self.report.fail("push", "push_failed");
            return Err(err);
        }
        self.report.push_status = "pushed";
        if std::fs::remove_file(path).is_err() {
            eprintln!("[resume] Warning: could not clear recovery state");
        }
        println!(
            "[resume] Verified existing commit on {}/{}",
            target.remote, target.branch
        );
        Ok(())
    }
}
