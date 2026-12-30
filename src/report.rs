//! Versioned, machine-readable outcomes. No rendered commands, diffs or stderr.
use crate::config::CompletionHook;
use crate::git::{self, Upstream};
use crate::process;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug, Serialize)]
pub struct Step {
    pub name: String,
    pub status: &'static str,
    pub duration_ms: u128,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u8,
    pub status: &'static str,
    pub repository: Option<PathBuf>,
    pub local_branch: Option<String>,
    pub target_remote: Option<String>,
    pub target_branch: Option<String>,
    pub commit_sha: Option<String>,
    pub commit_message: Option<String>,
    pub commit_created: bool,
    pub push_status: &'static str,
    pub remote_contains: Option<bool>,
    pub verification: Option<&'static str>,
    pub fallback_used: bool,
    pub fallback_reason: Option<String>,
    pub steps: Vec<Step>,
    pub failed_step: Option<String>,
    pub error_code: Option<&'static str>,
    pub retained_stash_oid: Option<String>,
    pub expected_base: Option<String>,
    pub based_on_expected_base: Option<bool>,
    pub incoming_commits: Vec<String>,
}

impl Default for Report {
    fn default() -> Self {
        Self {
            schema_version: 1,
            status: "success",
            repository: None,
            local_branch: None,
            target_remote: None,
            target_branch: None,
            commit_sha: None,
            commit_message: None,
            commit_created: false,
            push_status: "not_attempted",
            remote_contains: None,
            verification: None,
            fallback_used: false,
            fallback_reason: None,
            steps: Vec::new(),
            failed_step: None,
            error_code: None,
            retained_stash_oid: None,
            expected_base: None,
            based_on_expected_base: None,
            incoming_commits: Vec::new(),
        }
    }
}

impl Report {
    pub fn target(&mut self, target: &Upstream) {
        self.target_remote = Some(target.remote.clone());
        self.target_branch = Some(target.branch.clone());
    }

    pub fn step(&mut self, name: &str, status: &'static str, start: Instant) {
        self.steps.push(Step {
            name: name.into(),
            status,
            duration_ms: start.elapsed().as_millis(),
        });
    }

    pub fn fail(&mut self, step: &str, code: &'static str) {
        self.status = "failed";
        self.failed_step.get_or_insert_with(|| step.to_owned());
        self.error_code.get_or_insert(code);
    }

    pub fn record_head(&mut self, created: bool) -> Result<()> {
        self.record_sha(git::head()?, created)
    }

    pub fn record_sha(&mut self, sha: String, created: bool) -> Result<()> {
        if self
            .commit_sha
            .as_ref()
            .is_some_and(|previous| previous != &sha)
        {
            // Evidence about an earlier commit in a multi-commit pipeline
            // cannot establish that its successor or rebased SHA was pushed.
            self.remote_contains = None;
            self.verification = None;
            if self.push_status == "pushed" {
                self.push_status = "not_attempted";
            }
        }
        self.commit_message = Some(git::run_git(&["log", "-1", "--format=%B", &sha])?);
        self.commit_created |= created;
        if let Some(base) = &self.expected_base {
            self.based_on_expected_base =
                Some(git::run_git(&["show", "-s", "--format=%P", &sha])? == *base);
        }
        self.commit_sha = Some(sha);
        Ok(())
    }

    pub fn finish(&self, path: &Path, hook: Option<&CompletionHook>) -> Result<()> {
        validate_output(path)?;
        write_json(path, self)?;
        if let Some(hook) = hook {
            let timeout = Duration::from_secs(hook.timeout_secs.clamp(1, 60));
            let result = process::run(
                Command::new(&hook.command)
                    .args(&hook.args)
                    .arg(path)
                    .env("AUTO_PUSH_RESULT_FILE", path),
                Some(timeout),
                false,
            );
            if !result.as_ref().is_ok_and(|out| out.status.success()) {
                if let Ok(output) = &result {
                    crate::sanitize::print_failure(output);
                }
                eprintln!("[completion] Warning: notification failed or timed out");
            }
        }
        Ok(())
    }
}

/// Reject collisions before the pipeline mutates anything, and also on the
/// early argument/preflight exit paths that publish a failure report.
pub fn validate_output(path: &Path) -> Result<()> {
    let path = std::path::absolute(path)?;
    let dir = path
        .parent()
        .context("missing result directory")?
        .canonicalize()
        .context("result file directory does not exist")?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid result filename")?;
    let git_dir = dir.ends_with(".git")
        || dir.join("HEAD").is_file()
            && (dir.join("objects").is_dir() || dir.join("commondir").is_file());
    if !dir.is_dir()
        || path.is_dir()
        || path.is_symlink()
        || matches!(
            name,
            ".auto-push.json"
                | ".auto-push.shared.json"
                | ".gitignore"
                | ".git"
                | "auto-push.lock"
                | "auto-push-resume.json"
        )
        || git_dir
            && matches!(
                name,
                "index"
                    | "config"
                    | "HEAD"
                    | "packed-refs"
                    | "commondir"
                    | "gitdir"
                    | "MERGE_HEAD"
                    | "FETCH_HEAD"
                    | "ORIG_HEAD"
                    | "config.worktree"
            )
        || !git_dir && dir.ancestors().any(|p| p.ends_with(".git"))
    {
        bail!("unsafe result file destination: {}", path.display());
    }
    Ok(())
}

/// A private sibling and a single rename avoid partial reads and cross-device
/// renames. create_new also prevents trampling an existing file or symlink.
pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let dir = path.parent().context("result path needs a parent")?;
    let temp = dir.join(format!(
        ".auto-push-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .with_context(|| format!("cannot create temporary file for {}", path.display()))?;
    let result = (|| -> Result<()> {
        serde_json::to_writer_pretty(&mut file, value)?;
        writeln!(file)?;
        file.sync_all()?;
        fs::rename(&temp, path).with_context(|| format!("cannot replace {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[derive(Serialize, Deserialize)]
pub struct Recovery {
    branch: String,
    remote: String,
    remote_branch: String,
    destination: String,
    sha: String,
    pub previous_tip: Option<String>,
    pub expected_base: Option<String>,
}

fn destination(target: &Upstream) -> Result<String> {
    let url = git::run_git(&["remote", "get-url", "--push", &target.remote])?;
    // Never persist embedded credentials or a query string.
    Ok(crate::scan::redact_url(&url)
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_owned())
}

impl Recovery {
    pub fn save(path: &Path, target: &Upstream, report: &Report) -> Result<()> {
        let state = Self {
            branch: report
                .local_branch
                .clone()
                .context("missing local branch")?,
            remote: target.remote.clone(),
            remote_branch: target.branch.clone(),
            destination: destination(target)?,
            sha: report
                .commit_sha
                .clone()
                .context("missing commit to resume")?,
            previous_tip: git::run_git(&[
                "rev-parse",
                "--verify",
                &format!("refs/remotes/{}/{}", target.remote, target.branch),
            ])
            .ok(),
            expected_base: report.expected_base.clone(),
        };
        write_json(path, &state)
    }

    pub fn load(path: &Path, target: &Upstream) -> Result<Self> {
        let bytes = fs::read(path).context("no failed push to resume in this worktree")?;
        let state: Self = serde_json::from_slice(&bytes).context("invalid push recovery state")?;
        if state.branch != git::current_branch()?
            || state.sha != git::head()?
            || state.remote != target.remote
            || state.remote_branch != target.branch
            || state.destination != destination(target)?
        {
            bail!("cannot resume: branch, HEAD or upstream changed since the failed push");
        }
        if let Some(base) = &state.expected_base
            && crate::push::resolve_base(base)? != *base
        {
            bail!("invalid build base in push recovery state");
        }
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_replaces_previous_json_without_leaking_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.json");
        let mut report = Report::default();
        report.finish(&path, None).unwrap();
        report.fail("preflight", "preflight");
        report.finish(&path, None).unwrap();
        let data: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(data["status"], "failed");
        assert_eq!(data["schema_version"], 1);
        assert!(data["commit_sha"].is_null());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
