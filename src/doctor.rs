//! Local diagnostics only. Never invoke a configured executable to find out
//! whether it exists, and never print arguments, remote URLs or signing keys.
use crate::config::{self, AppConfig, PipelineCommand};
use crate::git::{self, Upstream};
use crate::{pipeline, push_step, template, worktree};
use anyhow::Result;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

fn shell_executables(run: &str) -> Vec<String> {
    template::shell_commands(run)
        .into_iter()
        .filter_map(|words| words.into_iter().next())
        .collect()
}

fn display_check(step: &str, command: &str) {
    let builtin = matches!(
        command,
        "cd" | "echo"
            | "true"
            | "false"
            | "exit"
            | "printf"
            | "read"
            | "test"
            | "["
            | "export"
            | "set"
            | "unset"
            | "pwd"
            | "return"
            | ":"
            | "."
    );
    let status = if builtin || config::command_exists(command) {
        "available"
    } else {
        "MISSING"
    };
    println!(
        "[doctor] {step}: {} {status}",
        crate::sanitize::redact(command)
    );
}

/// Keep diagnostics and execution on the same interpretation of each step.
/// Uncertain and auxiliary commands are never rewritten to fix a warning.
pub fn warn_push_targets(
    config: &AppConfig,
    target: &Upstream,
    planned: &[push_step::Plan<'_>],
    skip: &[String],
) -> bool {
    let mut mismatch = false;
    for plan in planned {
        let step = plan.step;
        if let Some(branch) = &plan.mismatch {
            let action = if plan.kind == push_step::Kind::Builtin {
                "using built-in upstream push"
            } else {
                mismatch |= !skip.contains(&step.name);
                "correct the destination or set the push step to builtin push"
            };
            eprintln!(
                "[doctor] Warning: explicit push in '{}' targets {}/{} which differs from upstream {}/{}; {action}",
                step.name, target.remote, branch, target.remote, target.branch
            );
        } else if matches!(
            plan.kind,
            push_step::Kind::Auxiliary | push_step::Kind::Custom
        ) {
            eprintln!(
                "[doctor] Warning: '{}' uses a custom push. Check its destination and side effects.",
                step.name
            );
        }
        if plan.kind == push_step::Kind::Builtin
            && step.on_error.is_some()
            && !skip.contains(&step.name)
        {
            let policy = if config.expected_base.is_none()
                && config.push_policy == Some(config::PushPolicy::Rebase)
            {
                "rebase only this run's unpublished commits on a push race"
            } else {
                "fail on a push race and keep the local commit"
            };
            eprintln!(
                "[config] Warning: replacing saved on_error for '{}' with built-in upstream retries without git pull. The saved handler will not run. The new policy will {policy}.",
                step.name
            );
        }
    }
    mismatch
}

fn inspect_step(step: &PipelineCommand, vars: &HashMap<String, String>) {
    let mut programs = BTreeSet::new();
    if let Some(program) = &step.command {
        programs.insert(program.clone());
    }
    if step.builtin.is_some() {
        programs.insert("git".to_owned());
    }
    for run in step
        .run
        .iter()
        .chain(&step.on_error)
        .chain(step.capture_after.iter().flatten().map(|e| &e.run))
    {
        programs.insert("sh".to_owned());
        programs.extend(shell_executables(&template::render_shell(run, vars)));
    }
    let label = if pipeline::generation(step) {
        format!("AI ({})", step.name)
    } else {
        step.name.clone()
    };
    for program in programs {
        display_check(&label, &program);
    }
}

pub fn run(
    config: &AppConfig,
    sources: &[PathBuf],
    target: &Upstream,
    vars: &HashMap<String, String>,
) -> Result<()> {
    println!("[doctor] Config sources: built-in defaults");
    for source in sources {
        println!("  {}", source.display());
    }
    println!(
        "[doctor] Resolved push target: {}/{}",
        target.remote, target.branch
    );
    let status = git::run_git(&["status", "--porcelain=v1", "--untracked-files=all"])?;
    println!(
        "[doctor] Working tree: {}",
        if status.is_empty() { "clean" } else { &status }
    );
    let operations = git::in_progress()?;
    println!(
        "[doctor] In progress (merge/rebase): {}",
        if operations.is_empty() {
            "none".into()
        } else {
            operations.join(", ")
        }
    );
    println!(
        "[doctor] Leftover auto-push stashes: {}",
        worktree::warn_stashes()?
    );
    let hooks_dir = git::run_git(&["rev-parse", "--git-path", "hooks"])?;
    let custom = git::run_git_check(&["config", "--get", "core.hooksPath"])?.2;
    println!(
        "[doctor] Hooks directory: {}",
        if custom { "configured" } else { "default" }
    );
    for name in [
        "pre-commit",
        "prepare-commit-msg",
        "commit-msg",
        "post-commit",
        "pre-push",
        "pre-rebase",
    ] {
        let active = config::command_exists(&format!("{hooks_dir}/{name}"));
        println!(
            "[doctor] {name}: {}",
            if active {
                "enabled"
            } else {
                "absent or disabled"
            }
        );
    }
    for key in [
        "commit.gpgSign",
        "push.gpgSign",
        "user.signingKey",
        "gpg.program",
        "gpg.format",
    ] {
        let (value, _, set) = git::run_git_check(&["config", "--get", key])?;
        let status = if !set {
            "unset"
        } else if key.ends_with("gpgSign")
            && matches!(value.as_str(), "true" | "false" | "if-asked")
        {
            &value
        } else {
            "configured"
        };
        println!("[doctor] {key}: {status}");
    }
    for step in config.pipeline.iter().flatten() {
        inspect_step(step, vars);
    }
    if !config.pipeline.iter().flatten().any(pipeline::generation) {
        println!("[doctor] AI: no generation step");
    }
    if let Some(hook) = &config.completion_hook {
        display_check("completion_hook", &hook.command);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_all_commands_without_treating_quoted_arguments_as_programs() {
        assert_eq!(
            shell_executables("X=1 my-check 'skip || nope' && git status | cat"),
            ["my-check", "git", "cat"]
        );
    }
}
