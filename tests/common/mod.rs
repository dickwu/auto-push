//! Every git and auto-push subprocess gets a clean, private environment.
#![allow(dead_code)]
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Output;

pub fn tempdir() -> tempfile::TempDir {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(dir).unwrap();
    tempfile::tempdir_in(dir).unwrap()
}

pub fn isolated(name: &str) -> Command {
    let mut cmd = Command::new(name);
    // A deliberately empty HOME also for tests that don't need a full repo.
    cmd.env(
        "HOME",
        Path::new(env!("CARGO_TARGET_TMPDIR")).join("no-home"),
    )
    .env(
        "GIT_CEILING_DIRECTORIES",
        Path::new(env!("CARGO_TARGET_TMPDIR"))
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(env!("CARGO_TARGET_TMPDIR"))),
    )
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("LC_ALL", "C")
    .env("GIT_CONFIG_COUNT", "0");
    for key in [
        "XDG_CONFIG_HOME",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_TEMPLATE_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "GIT_SSH_VARIANT",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

pub fn git_in(dir: &Path, args: &[&str]) -> String {
    let output = isolated("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("failed to run git {}: {e}", args.join(" ")));
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        combined_output(&output)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

pub fn init_repo(dir: &Path) {
    git_in(dir, &["init"]);
    git_in(dir, &["config", "user.email", "test@test.com"]);
    git_in(dir, &["config", "user.name", "Test"]);
}

pub fn auto_push_bin() -> Command {
    isolated(env!("CARGO_BIN_EXE_auto-push"))
}

// ---------------------------------------------------------------------------
// Default pipeline end-to-end harness
// ---------------------------------------------------------------------------

/// A workspace with a bare remote, a clone on branch `main` with upstream
/// set, and an isolated HOME so a real `~/.auto-push.json` can't leak in.
pub struct PipelineWorkspace {
    pub root: tempfile::TempDir,
}

impl PipelineWorkspace {
    pub fn new() -> Self {
        let root = tempdir();
        let remote = root.path().join("remote.git");
        let repo = root.path().join("repo");
        let home = root.path().join("home");
        std::fs::create_dir_all(&home).unwrap();

        // Pin the remote's HEAD to `main`: `last_remote_message` reads HEAD,
        // and a runner whose init.defaultBranch is `master` would otherwise
        // read an unborn branch while every push lands on `main`.
        git_in(
            root.path(),
            &["init", "--bare", "-b", "main", remote.to_str().unwrap()],
        );
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["config", "user.email", "test@test.com"]);
        git_in(&repo, &["config", "user.name", "Test"]);
        git_in(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        std::fs::write(repo.join("base.txt"), "base").unwrap();
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-m", "init"]);
        git_in(&repo, &["push", "-u", "origin", "main"]);

        // Production-style personal pipeline files are not release inputs.
        fs::write(repo.join(".git/info/exclude"), ".auto-push.json\n").unwrap();
        Self { root }
    }

    pub fn remote(&self) -> PathBuf {
        self.root.path().join("remote.git")
    }

    pub fn git(&self, args: &[&str]) -> String {
        git_in(&self.repo(), args).trim_end().to_string()
    }

    pub fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    pub fn write(&self, name: &str, contents: &str) {
        fs::write(self.repo().join(name), contents).unwrap();
    }

    pub fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.root.path().join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    pub fn command(&self) -> Command {
        let mut cmd = auto_push_bin();
        cmd.current_dir(self.repo())
            .env("HOME", self.home())
            .env("TMPDIR", self.root.path());
        cmd
    }

    pub fn result_path(&self) -> PathBuf {
        self.root.path().join("result.json")
    }

    pub fn result(&self) -> serde_json::Value {
        let data: serde_json::Value =
            serde_json::from_slice(&fs::read(self.result_path()).unwrap()).unwrap();
        // Exercise the published contract on success, no-op and failure paths.
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../docs/result.schema.json")).unwrap();
        let required = schema["required"].as_array().unwrap();
        assert_eq!(data.as_object().unwrap().len(), required.len());
        for key in required {
            let key = key.as_str().unwrap();
            let value = data
                .get(key)
                .unwrap_or_else(|| panic!("missing result field {key}"));
            if let Some(options) = schema["properties"][key]["enum"].as_array() {
                assert!(options.contains(value), "{key} = {value}");
            }
        }
        assert_eq!(
            data["schema_version"],
            schema["properties"]["schema_version"]["const"]
        );
        for step in data["steps"].as_array().unwrap() {
            assert!(step["name"].is_string() && step["duration_ms"].is_u64());
            assert!(
                schema["$defs"]["step"]["properties"]["status"]["enum"]
                    .as_array()
                    .unwrap()
                    .contains(&step["status"])
            );
        }
        for field in ["failed_step", "error_code"] {
            assert_eq!(
                data[field].is_string(),
                data["status"] == "failed",
                "{data}"
            );
        }
        data
    }

    pub fn run(&self, args: &[&str], success: bool) -> Output {
        let output = self
            .command()
            .args(args)
            .arg("--result-file")
            .arg(self.result_path())
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "{}",
            combined_output(&output)
        );
        let report = self.result();
        assert_eq!(report["schema_version"], 1);
        assert_eq!(report["status"] == "failed", !success, "{report}");
        output
    }

    pub fn repo(&self) -> std::path::PathBuf {
        self.root.path().join("repo")
    }

    pub fn home(&self) -> std::path::PathBuf {
        self.root.path().join("home")
    }

    /// Write a config mirroring the auto-init default pipeline, with the
    /// generate step's `run` replaced (the AI call is the only
    /// non-deterministic step).
    pub fn write_default_pipeline_config(&self, generate_run: &str) {
        let config = serde_json::json!({
            "pipeline": [
                {"name": "stash",   "run": "git stash push -m 'auto-push auto-stash' || true"},
                {"name": "pull",    "run": "git pull"},
                {"name": "unstash", "run": "git stash pop || true"},
                {"name": "stage",   "run": "git add -A"},
                {"name": "generate","run": generate_run, "capture": "commit_message"},
                {"name": "commit",  "run": "git commit -m '{{ commit_message }}'",
                 "capture_after": [
                    {"name": "commit_hash", "run": "git rev-parse --short HEAD"},
                    {"name": "commit_summary", "run": "git log -1 --format=%s"}
                 ]},
                {"name": "push",    "run": "git push {{ upstream_remote }} {{ push_refspec }}",
                 "on_error": "sleep 2 && git pull {{ upstream_remote }} {{ upstream_branch }} && git push {{ upstream_remote }} {{ push_refspec }}"}
            ]
        });
        self.write_config(&config);
    }

    /// Write a pipeline that pushes the way a hand-edited repo config does:
    /// a bare `git push`, retried as `git push origin {{ branch }}`.
    pub fn write_bare_push_pipeline_config(&self) {
        let config = serde_json::json!({
            "pipeline": [
                {"name": "stage",    "run": "git add -A"},
                {"name": "generate", "run": "echo unused", "capture": "commit_message"},
                {"name": "commit",   "run": "git commit -m '{{ commit_message }}'"},
                {"name": "push",     "run": "git push",
                 "on_error": "sleep 2 && git push origin {{ branch }}"}
            ]
        });
        self.write_config(&config);
    }

    pub fn write_config(&self, config: &serde_json::Value) {
        std::fs::write(
            self.repo().join(".auto-push.json"),
            serde_json::to_string_pretty(config).unwrap(),
        )
        .unwrap();
    }

    /// Check out a release-style branch that tracks `origin/main` under a
    /// different name — the shape of a release worktree.
    pub fn checkout_release_branch(&self, name: &str) {
        git_in(&self.repo(), &["checkout", "-b", name, "origin/main"]);
        git_in(
            &self.repo(),
            &["branch", "--set-upstream-to=origin/main", name],
        );
    }

    pub fn remote_branches(&self) -> Vec<String> {
        let out = isolated("git")
            .args(["for-each-ref", "--format=%(refname:short)", "refs/heads/"])
            .env("GIT_DIR", self.root.path().join("remote.git"))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    pub fn run_auto_push(&self, args: &[&str]) -> std::process::Output {
        self.command().args(args).output().unwrap()
    }

    pub fn last_remote_message(&self) -> String {
        let out = isolated("git")
            .args(["log", "-1", "--format=%B"])
            .env("GIT_DIR", self.root.path().join("remote.git"))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    pub fn remote_commit_count(&self) -> usize {
        let out = isolated("git")
            .args(["rev-list", "--count", "main"])
            .env("GIT_DIR", self.root.path().join("remote.git"))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
    }
}

pub fn combined_output(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

impl PipelineWorkspace {
    pub fn config(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.repo().join(".auto-push.json")).unwrap()).unwrap()
    }

    pub fn insert_step(&self, before: &str, step: serde_json::Value) {
        let mut config = self.config();
        let steps = config["pipeline"].as_array_mut().unwrap();
        let at = steps.iter().position(|s| s["name"] == before).unwrap();
        steps.insert(at, step);
        self.write_config(&config);
    }

    pub fn remote_head(&self) -> String {
        git_in(&self.remote(), &["rev-parse", "HEAD"]).trim().into()
    }

    pub fn other_client(&self, name: &str, content: &str) -> PathBuf {
        let other = self.root.path().join("other");
        git_in(self.root.path(), &["clone", "remote.git", "other"]);
        git_in(&other, &["config", "user.name", "Other"]);
        git_in(&other, &["config", "user.email", "other@example.com"]);
        fs::write(other.join(name), content).unwrap();
        git_in(&other, &["add", "-A"]);
        git_in(&other, &["commit", "-m", "advance from other client"]);
        other
    }

    pub fn race(&self, before: &str, name: &str) -> String {
        let other = self.other_client(name, "independent upstream edit\n");
        self.script("advance", "git -C ../other push origin HEAD:main");
        self.insert_step(
            before,
            serde_json::json!({"name":"other-client","run":"../advance"}),
        );
        git_in(&other, &["rev-parse", "HEAD"]).trim().into()
    }

    pub fn hook(&self, remote: bool, name: &str, script: &str) -> PathBuf {
        let dir = if remote {
            self.remote()
        } else {
            self.repo().join(".git")
        };
        let hook = dir.join("hooks").join(name);
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        hook
    }

    /// Intercept selected Git calls, falling through to the real Git after
    /// restoring PATH so nested commands cannot recursively invoke the stub.
    pub fn with_git_wrapper(&self, body: &str) -> Command {
        let bin = self.root.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        self.script(
            "bin/git",
            &format!(
                r#"export PATH="$REAL_PATH"
{body}
exec git "$@""#
            ),
        );
        let real = std::env::var("PATH").unwrap();
        let mut cmd = self.command();
        cmd.env("REAL_PATH", &real)
            .env("PATH", format!("{}:{real}", bin.display()));
        cmd
    }

    pub fn run_with_git(&self, script: &str, args: &[&str], success: bool) -> Output {
        let out = self
            .with_git_wrapper(&format!(
                r#"if [ "$1" = push ]; then
  echo "$@" >> ../attempts
  {script}
fi"#
            ))
            .args(args)
            .arg("--result-file")
            .arg(self.result_path())
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success, "{}", combined_output(&out));
        let attempted = fs::read_to_string(self.root.path().join("attempts")).unwrap();
        for line in attempted.lines() {
            assert!(line.contains("--porcelain"), "{line}");
            assert!(
                !line.contains("--force")
                    && !line.contains(" -f ")
                    && !line.contains('+')
                    && !line.contains("--no-verify"),
                "{line}"
            );
        }
        out
    }

    pub fn attempts(&self) -> String {
        fs::read_to_string(self.root.path().join("attempts")).unwrap()
    }
}
