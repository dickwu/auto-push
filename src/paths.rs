//! Git performs pathspec matching. Only NUL-delimited, literal filenames
//! returned by Git cross the boundary into add/commit.
use crate::config::PipelineCommand;
use crate::git;
use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

#[derive(Default)]
pub struct Selection {
    pub specs: Vec<String>,
    restricted: bool,
    allow_sensitive: bool,
}

pub fn standard_stage(step: &PipelineCommand) -> bool {
    matches!(
        step.run.as_deref(),
        Some("git add -A" | "git add --all" | "git add -A ." | "git add .")
    ) || step.command.as_deref() == Some("git")
        && step
            .args
            .as_ref()
            .is_some_and(|args| args == &["add", "-A"] || args == &["add", "--all"])
}

pub fn standard_commit(step: &PipelineCommand) -> bool {
    if let Some(run) = &step.run {
        let Some(msg) = run.trim().strip_prefix("git commit -m ") else {
            return false;
        };
        return matches!(
            msg,
            "'{{ commit_message }}'"
                | "\"{{ commit_message }}\""
                | "{{ commit_message }}"
                | "'{{commit_message}}'"
                | "\"{{commit_message}}\""
                | "{{commit_message}}"
        );
    }
    step.command.as_deref() == Some("git")
        && step.args.as_ref().is_some_and(|args| {
            args.len() == 3
                && args[0] == "commit"
                && (args[1] == "-m" || args[1] == "--message")
                && matches!(
                    args[2].as_str(),
                    "{{ commit_message }}" | "{{commit_message}}"
                )
        })
}

pub fn git_step(step: &PipelineCommand, verb: &str) -> bool {
    step.command.as_deref() == Some("git")
        && step
            .args
            .as_ref()
            .and_then(|a| a.first())
            .is_some_and(|s| s == verb)
        || step.run.as_deref().is_some_and(|s| {
            crate::template::shell_commands(s).iter().any(|words| {
                words.first().is_some_and(|w| w == "git") && words.get(1).is_some_and(|w| w == verb)
            })
        })
}

fn sensitive(path: &str) -> bool {
    let name = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        name.as_str(),
        ".env.example" | ".env.sample" | ".env.template"
    ) {
        return false;
    }
    // Scanning for AI context is deliberately broader than this commit guard.
    // Check the final extension so auth.test.ts and credentials.vue are source.
    let credential_data = name.split_once('.').is_some_and(|(stem, _)| {
        matches!(stem, "auth" | "credentials" | "secrets")
            && matches!(
                name.rsplit('.').next(),
                Some("json" | "yaml" | "yml" | "toml" | "ini")
            )
    });
    credential_data
        || name.starts_with(".env")
        || matches!(
            name.as_str(),
            ".npmrc"
                | ".pypirc"
                | "auth"
                | "secrets"
                | "id_rsa"
                | "id_dsa"
                | "id_ecdsa"
                | "id_ed25519"
                | "id_ed25519_sk"
                | "id_ecdsa_sk"
                | ".netrc"
                | "_netrc"
                | "credentials"
                | ".git-credentials"
                | ".htpasswd"
                | "service-account.json"
                | "application_default_credentials.json"
        )
        || [
            ".pem",
            ".key",
            ".p12",
            ".pfx",
            ".ppk",
            ".p8",
            ".jks",
            ".keystore",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

fn reject_sensitive(paths: impl IntoIterator<Item = String>) -> Result<()> {
    for path in paths {
        if sensitive(&path) {
            bail!(
                "refusing to add sensitive file {path:?}; review it before using --allow-sensitive"
            );
        }
    }
    Ok(())
}

fn marker(line: &[u8]) -> bool {
    let Some(content) = line.strip_prefix(b"+") else {
        return false;
    };
    // A separator alone is also an ordinary Markdown heading underline.
    [b"<<<<<<<", b">>>>>>>", b"|||||||"].iter().any(|prefix| {
        content.starts_with(*prefix) && content.get(7).is_none_or(u8::is_ascii_whitespace)
    })
}

impl Selection {
    pub fn new(include: &[String], exclude: &[String], allow_sensitive: bool) -> Result<Self> {
        for pattern in include.iter().chain(exclude) {
            if pattern.is_empty()
                || pattern.contains('\0')
                || Path::new(pattern).is_absolute()
                || pattern.split('/').any(|part| part == "..")
            {
                bail!("invalid repository-relative pathspec {pattern:?}");
            }
        }
        let mut specs = include.to_vec();
        specs.extend(exclude.iter().map(|p| format!(":(exclude){p}")));
        Ok(Self {
            restricted: !specs.is_empty(),
            allow_sensitive,
            specs,
        })
    }

    pub fn restricted(&self) -> bool {
        self.restricted
    }

    /// An output from the previous run must not enter this run's diff. This
    /// internal exclusion doesn't change how a custom pipeline is validated.
    pub fn exclude_output(&mut self, root: &Path, output: &Path) -> Result<()> {
        let dir = output
            .parent()
            .context("missing result directory")?
            .canonicalize()
            .context("result file directory does not exist")?;
        let path = dir.join(output.file_name().context("missing result filename")?);
        if let Ok(relative) = path.strip_prefix(root)
            && !relative.starts_with(".git")
        {
            let name = relative.to_str().context("non-UTF-8 result path")?;
            self.specs.push(format!(":(top,literal,exclude){name}"));
        }
        Ok(())
    }

    pub fn validate_pipeline(&self, commands: &[PipelineCommand]) -> Result<()> {
        if !self.restricted() {
            return Ok(());
        }
        let mut stage = false;
        let mut commit = false;
        for step in commands {
            if step.name == "stage" || git_step(step, "add") {
                if !standard_stage(step) {
                    bail!("path restrictions require a standard stage command (git add -A)");
                }
                stage = true;
            }
            if step.name == "commit" || git_step(step, "commit") {
                if !standard_commit(step) {
                    bail!("path restrictions require a standard commit command");
                }
                commit = true;
            }
            if git_step(step, "stash") {
                bail!("path restrictions require built-in stash and restore");
            }
        }
        if !stage || !commit {
            bail!("path restrictions require standard stage and commit steps");
        }
        // Ask Git to reject invalid pathspec magic before initializing or stashing.
        self.untracked()?;
        Ok(())
    }

    fn query(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = Command::new("git")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(args)
            .arg("--")
            .args(&self.specs)
            .output()?;
        if !out.status.success() {
            bail!("git {} failed for selected paths ({})", args[0], out.status);
        }
        Ok(out.stdout)
    }

    fn names(&self, args: &[&str]) -> Result<Vec<String>> {
        let data = self.query(args)?;
        data.split(|b| *b == 0)
            .filter(|name| !name.is_empty())
            .map(|name| {
                String::from_utf8(name.into())
                    .context("non-UTF-8 filename; refusing lossy path conversion")
            })
            .collect()
    }

    fn untracked(&self) -> Result<Vec<String>> {
        self.names(&["ls-files", "--others", "--exclude-standard", "-z"])
    }

    fn staged(&self) -> Result<Vec<String>> {
        self.names(&["diff", "--cached", "--no-renames", "--name-only", "-z"])
    }

    pub fn preview(&self, stage: bool) -> Result<Vec<String>> {
        if !stage {
            return self.staged();
        }
        let mut files = BTreeSet::new();
        if git::run_git_check(&["rev-parse", "--verify", "HEAD"])?.2 {
            files.extend(self.names(&["diff", "--no-renames", "--name-only", "-z", "HEAD"])?);
        } else {
            files.extend(self.staged()?);
        }
        files.extend(self.untracked()?);
        Ok(files.into_iter().collect())
    }

    pub fn stage(&self) -> Result<()> {
        git::ensure_merged()?;
        let new = self.untracked()?;
        if !self.allow_sensitive {
            reject_sensitive(new.iter().cloned())?;
        }
        self.guard_added()?;
        let mut cmd = Command::new("git");
        if self.specs.is_empty() {
            // Avoid exceeding argv limits on a large initial import.
            cmd.args(["add", "-A"]);
        } else {
            // Already staged deletions have no index or worktree entry.
            let mut pending = self.names(&["diff", "--no-renames", "--name-only", "-z"])?;
            pending.extend(new);
            if pending.is_empty() {
                return Ok(());
            }
            cmd.args(["--literal-pathspecs", "add", "-A", "--"])
                .args(pending);
        }
        let out = crate::process::run(&mut cmd, None, false)?;
        if !out.status.success() {
            crate::sanitize::print_failure(&out);
            bail!("git add failed ({})", out.status);
        }
        self.guard_added()
    }

    pub fn has_staged(&self) -> Result<bool> {
        Ok(!self.staged()?.is_empty())
    }

    fn guard_added(&self) -> Result<()> {
        if self.allow_sensitive {
            return Ok(());
        }
        reject_sensitive(self.names(&[
            "diff",
            "--cached",
            "--name-only",
            "--diff-filter=A",
            "--no-renames",
            "-z",
        ])?)
    }

    pub fn guard(&self) -> Result<()> {
        git::ensure_merged()?;
        self.guard_added()?;
        let diff = self.query(&[
            "diff",
            "--cached",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "-U0",
        ])?;
        if diff.split(|b| *b == b'\n').any(marker) {
            bail!("new conflict marker in staged changes; resolve it before committing");
        }
        Ok(())
    }

    pub fn commit(&self, message: &str) -> Result<()> {
        if message.trim().is_empty() || message.contains('\0') {
            bail!("empty or invalid commit message");
        }
        let mut cmd = Command::new("git");
        cmd.args(["--literal-pathspecs", "commit", "-m", message]);
        if self.restricted() {
            let paths = self.staged()?;
            if paths.is_empty() {
                bail!("no selected changes to commit");
            }
            // 'commit --only' reads these paths from disk. Don't accidentally
            // commit edits made after the guard/AI saw the staged snapshot.
            if !self
                .names(&["diff", "--name-only", "--no-renames", "-z"])?
                .is_empty()
            {
                bail!("selected files changed after staging; refusing to commit");
            }
            cmd.args(["--only", "--"]).args(paths);
        }
        let out =
            crate::process::run(&mut cmd, None, false).context("failed to start git commit")?;
        if !out.status.success() {
            crate::sanitize::print_failure(&out);
            bail!(
                "git commit failed ({}); check staged changes, signing and commit hooks",
                out.status
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_names_and_template_exceptions() {
        for name in [
            ".env",
            ".env.dev",
            "sub/CREDENTIALS.json",
            ".aws/credentials",
            "test/private.pem",
            "id_ed25519",
            "key.p12",
            "auth",
            "auth.toml",
            "auth.production.yaml",
            "credentials.ini",
            "id_rsa",
            "key.p8",
            "app.key",
            ".npmrc",
        ] {
            assert!(sensitive(name), "{name}");
        }
        for name in [
            ".env.example",
            "sub/.env.sample",
            ".env.template",
            "index.js",
            "keys.txt",
            "auth.test.ts",
            "auth.service.ts",
            "auth.vue",
            "auth.md",
            "credentials.module.css",
        ] {
            assert!(!sensitive(name), "{name}");
        }
    }

    #[test]
    fn markers_must_be_on_added_lines() {
        for line in ["+<<<<<<< HEAD", "+>>>>>>> theirs", "+||||||| base"] {
            assert!(marker(line.as_bytes()));
        }
        for line in [
            " <<<<<<< HEAD",
            "-=======",
            "+=======",
            "+some =======",
            "+++ b/file",
            "+=========",
        ] {
            assert!(!marker(line.as_bytes()));
        }
    }

    #[test]
    fn rejects_paths_outside_repository() {
        for path in ["", "../file", "/etc/file"] {
            assert!(Selection::new(&[path.to_string()], &[], false).is_err());
        }
    }
}
