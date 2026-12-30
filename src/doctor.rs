//! Local diagnostics only. Never invoke a configured executable to find out
//! whether it exists, and never print arguments, remote URLs or signing keys.
use crate::config::{self, AppConfig, PipelineCommand};
use crate::git::{self, Upstream};
use crate::{pipeline, template, worktree};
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

fn explicit_target(words: &[String]) -> Option<(&str, &str)> {
    if words.first()? != "git" || words.get(1)? != "push" {
        return None;
    }
    let mut positionals = words[2..].iter().filter(|word| !word.starts_with('-'));
    let remote = positionals.next()?;
    let dest = positionals
        .next()?
        .rsplit(':')
        .next()?
        .trim_start_matches("refs/heads/");
    Some((remote, dest))
}

/// Report stale destinations even for replaced legacy commands. Only an
/// active, unreplaced mismatch can actually push to the wrong place.
pub fn warn_push_targets(
    config: &AppConfig,
    target: &Upstream,
    vars: &HashMap<String, String>,
    skip: &[String],
) -> bool {
    let mut mismatch = false;
    for step in config.pipeline.iter().flatten() {
        let mut commands = Vec::new();
        if let Some(cmd) = &step.command {
            let mut words = vec![cmd.clone()];
            words.extend(
                step.args
                    .iter()
                    .flatten()
                    .map(|arg| template::render_raw(arg, vars)),
            );
            commands.push(words);
        }
        for raw in step.run.iter().chain(&step.on_error) {
            commands.extend(template::shell_commands(&template::render_shell(raw, vars)));
        }
        for words in commands {
            if let Some((remote, dest)) = explicit_target(&words) {
                let branch = if dest == "HEAD" {
                    vars.get("branch").map_or(dest, String::as_str)
                } else {
                    dest
                };
                if remote != target.remote || branch != target.branch {
                    let action = if pipeline::builtin_push(step, config) {
                        "using built-in upstream push"
                    } else {
                        mismatch |= !skip.contains(&step.name);
                        "use --push-policy fail to select the built-in push"
                    };
                    eprintln!(
                        "[doctor] Warning: explicit push in '{}' targets {}/{} which differs from upstream {}/{}; {action}",
                        step.name,
                        crate::sanitize::redact(remote),
                        crate::sanitize::redact(branch),
                        target.remote,
                        target.branch
                    );
                }
            }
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

    #[test]
    fn parses_retry_target_and_refspec() {
        assert_eq!(
            template::shell_commands("sleep 2 && git push origin rel-1")
                .iter()
                .find_map(|words| explicit_target(words)),
            Some(("origin", "rel-1"))
        );
        assert_eq!(
            template::shell_commands("git push --porcelain upstream HEAD:refs/heads/master")
                .iter()
                .find_map(|words| explicit_target(words)),
            Some(("upstream", "master"))
        );
        assert!(
            template::shell_commands("git push")
                .iter()
                .find_map(|words| explicit_target(words))
                .is_none()
        );
    }
}
