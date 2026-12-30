mod common;
use common::*;
use serde_json::json;
use std::fs;
use std::time::{Duration, Instant};

fn prepared() -> PipelineWorkspace {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("echo run >> ../ai-count; echo 'chore: exact message'");
    ws.write("base.txt", "release");
    ws
}

#[test]
fn complete_success_report_matches_both_git_histories() {
    let ws = prepared();
    ws.run(&["--verify-pushed"], true);
    let report = ws.result();
    assert_eq!(
        report["repository"],
        ws.repo().canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(report["local_branch"], "main");
    assert_eq!(report["target_remote"], "origin");
    assert_eq!(report["target_branch"], "main");
    assert_eq!(report["commit_sha"], ws.head());
    assert_eq!(report["commit_sha"], ws.remote_head());
    assert_eq!(report["commit_message"], "chore: exact message");
    assert_eq!(report["commit_created"], true);
    assert_eq!(report["push_status"], "pushed");
    assert_eq!(report["remote_contains"], true);
    assert_eq!(report["verification"], "exact");
    assert_eq!(report["fallback_used"], false);
    assert_eq!(report["steps"].as_array().unwrap().len(), 7);
    for key in [
        "failed_step",
        "error_code",
        "retained_stash_oid",
        "fallback_reason",
    ] {
        assert!(report.get(key).unwrap().is_null(), "{key}");
    }
    assert!(!ws.repo().join(".git/auto-push-resume.json").exists());
}

#[test]
fn failed_push_then_resume_never_regenerates_or_commits_twice() {
    let ws = prepared();
    let hook = ws.hook(true, "pre-receive", "exit 1");
    ws.run(&["--verify-pushed"], false);
    let report = ws.result();
    let sha = ws.head();
    assert_eq!(report["failed_step"], "push");
    assert_eq!(report["error_code"], "hook_rejected");
    assert_eq!(report["commit_sha"], sha);
    assert_eq!(report["commit_created"], true);
    assert_eq!(report["remote_contains"], false);
    assert_eq!(ws.remote_commit_count(), 1);
    assert!(ws.repo().join(".git/auto-push-resume.json").exists());
    fs::remove_file(hook).unwrap();
    ws.write("not-selected", "new local edits after failure");
    ws.run(&["--resume"], true);
    assert_eq!(ws.remote_head(), sha);
    assert_eq!(ws.head(), sha);
    assert_eq!(ws.remote_commit_count(), 2);
    assert_eq!(ws.git(&["status", "--porcelain"]), "?? not-selected");
    assert_eq!(
        fs::read_to_string(ws.root.path().join("ai-count")).unwrap(),
        "run\n"
    );
    let report = ws.result();
    assert_eq!(report["commit_created"], false);
    assert_eq!(report["commit_sha"], sha);
    assert_eq!(report["commit_message"], "chore: exact message");
    assert_eq!(report["verification"], "exact");
    assert_eq!(report["steps"].as_array().unwrap().len(), 1);
    ws.run(&["--resume"], false);
    assert_eq!(ws.remote_commit_count(), 2);
}

#[test]
fn recovery_is_per_worktree_and_refuses_branch_head_or_target_changes() {
    let ws = prepared();
    let hook = ws.hook(true, "pre-receive", "exit 1");
    ws.run(&[], false);
    fs::remove_file(hook).unwrap();
    let sha = ws.head();
    ws.git(&["worktree", "add", "-b", "linked", "../linked", "HEAD"]);
    let out = ws
        .command()
        .current_dir(ws.root.path().join("linked"))
        .arg("--resume")
        .output()
        .unwrap();
    assert!(
        !out.status.success() && combined_output(&out).contains("no failed push"),
        "{}",
        combined_output(&out)
    );
    ws.git(&["checkout", "-b", "changed"]);
    ws.run(&["--resume"], false);
    ws.git(&["checkout", "main"]);
    ws.git(&["remote", "add", "other", ws.remote().to_str().unwrap()]);
    ws.git(&["fetch", "other"]);
    ws.git(&["branch", "--set-upstream-to=other/main"]);
    ws.run(&["--resume"], false);
    ws.git(&["branch", "--set-upstream-to=origin/main"]);
    ws.write("later", "other edits");
    ws.git(&["add", "later"]);
    ws.git(&["commit", "-m", "unrelated later commit"]);
    assert_ne!(ws.head(), sha);
    ws.run(&["--resume"], false);
    assert_eq!(ws.remote_commit_count(), 1);
}

#[test]
fn skip_push_marks_local_only_without_pending_recovery() {
    let ws = prepared();
    ws.run(&["--skip", "push"], true);
    let r = ws.result();
    assert_eq!(r["commit_created"], true);
    assert_eq!(r["push_status"], "local_only");
    assert_eq!(r["remote_contains"], false);
    assert!(r["verification"].is_null());
    assert_eq!(r["commit_sha"], ws.head());
    assert_ne!(ws.head(), ws.remote_head());
    assert!(!ws.repo().join(".git/auto-push-resume.json").exists());
    assert_eq!(r["steps"][6]["status"], "skipped");
}

#[test]
fn result_is_written_even_outside_git_and_for_preflight_and_argument_failures() {
    let dir = tempdir();
    let file = dir.path().join("out.json");
    let out = auto_push_bin()
        .current_dir(dir.path())
        .arg("--result-file")
        .arg(&file)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let report: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(report["status"], "failed");
    assert_eq!(report["failed_step"], "preflight");
    assert_eq!(report["error_code"], "preflight");
    assert_eq!(report["commit_created"], false);
    let ws = prepared();
    ws.git(&["remote", "remove", "origin"]);
    ws.run(&[], false);
    assert_eq!(ws.result()["failed_step"], "preflight");
    assert!(!ws.repo().join(".git/auto-push.lock").exists());
    ws.run(&["--push-policy", "unknown"], false);
    assert_eq!(ws.result()["error_code"], "invalid_arguments");
}

#[test]
fn generic_recovery_is_opt_in_and_requires_success() {
    for (action, recovery, success) in [
        (false, "true", false),
        (true, "false", false),
        (true, "true", true),
    ] {
        let ws = PipelineWorkspace::new();
        let mut step =
            json!({"name":"check","run":"exit 12","on_error":format!("touch ../ran; {recovery}")});
        if action {
            step["on_error_action"] = json!("continue");
        }
        ws.write_config(&json!({"pipeline":[step,{"name":"later","run":"touch ../later"}]}));
        ws.run(&[], success);
        assert!(ws.root.path().join("ran").exists());
        assert_eq!(ws.root.path().join("later").exists(), success);
        assert_eq!(
            ws.result()["steps"][0]["status"],
            if success { "recovered" } else { "failed" }
        );
    }
}

#[test]
fn custom_recovery_push_must_be_verified() {
    for delivered in [false, true] {
        let ws = prepared();
        let mut cfg = ws.config();
        cfg["pipeline"][6] = json!({"name":"push","run":"exit 1","on_error":if delivered {"git push"} else {"true"},"on_error_action":"continue"});
        ws.write_config(&cfg);
        ws.run(&[], delivered);
        assert_eq!(ws.result()["remote_contains"], delivered);
        assert_eq!(ws.head() == ws.remote_head(), delivered);
    }
}

#[test]
fn completion_hook_reads_the_finished_result_on_success_and_failure() {
    for success in [true, false] {
        let ws = prepared();
        ws.script(
            "notify",
            r#"test "$1" = "notice"
test "$2" = "$AUTO_PUSH_RESULT_FILE"
cp "$2" ../received.json
exit 8"#,
        );
        let mut config = ws.config();
        config["completion_hook"] =
            json!({"command":"../notify","args":["notice"],"timeout_secs":3});
        if !success {
            config["pipeline"][4]["run"] = json!("exit 19");
        }
        ws.write_config(&config);
        let out = ws.run(&[], success);
        assert!(combined_output(&out).contains("notification failed"));
        assert_eq!(
            fs::read(ws.root.path().join("received.json")).unwrap(),
            fs::read(ws.result_path()).unwrap()
        );
        assert_eq!(ws.remote_commit_count(), if success { 2 } else { 1 });
    }
}

#[test]
fn notification_timeout_is_bounded_and_cannot_fail_a_successful_push() {
    let ws = prepared();
    ws.script("notify", "sleep 30");
    let mut config = ws.config();
    config["completion_hook"] = json!({"command":"../notify","timeout_secs":1});
    ws.write_config(&config);
    let start = Instant::now();
    let out = ws.run(&[], true);
    assert!(start.elapsed() < Duration::from_secs(15));
    assert!(combined_output(&out).contains("timed out"));
    assert_eq!(ws.remote_head(), ws.head());
}

#[test]
fn variables_reflect_argv_and_wrapper_changes_at_execution_time() {
    let ws = prepared();
    ws.write_config(&json!({"pipeline":[
        {"name":"before","run":"echo '{{ staged_count }}' > ../before"},
        {"name":"stage","command":"git","args":["add","-A"]},
        {"name":"after","run":"echo '{{ staged_count }}' > ../after"},
        {"name":"generate","run":"echo '{{ staged_files }}'","capture":"commit_message"},
        {"name":"commit","command":"git","args":["commit","-m","{{ commit_message }}"]},
        {"name":"push","builtin":"push"}
    ]}));
    ws.run(&[], true);
    assert_eq!(
        fs::read_to_string(ws.root.path().join("before")).unwrap(),
        "0\n"
    );
    assert_eq!(
        fs::read_to_string(ws.root.path().join("after")).unwrap(),
        "1\n"
    );
    assert_eq!(ws.last_remote_message().trim(), "base.txt");
}

#[test]
fn already_delivered_resume_verifies_without_another_push() {
    let ws = prepared();
    let hook = ws.hook(true, "pre-receive", "exit 1");
    ws.run(&[], false);
    fs::remove_file(hook).unwrap();
    ws.git(&["push"]);
    ws.hook(false, "pre-push", "touch ../unnecessary; exit 1");
    ws.run(&["--resume"], true);
    assert!(!ws.root.path().join("unnecessary").exists());
    assert_eq!(ws.result()["verification"], "exact");
}

#[test]
fn resume_refuses_unexpected_remote_advance_before_invoking_push_hooks() {
    let ws = prepared();
    let hook = ws.hook(true, "pre-receive", "exit 1");
    ws.run(&[], false);
    fs::remove_file(hook).unwrap();
    let other = ws.other_client("incoming", "new remote change");
    git_in(&other, &["push"]);
    let remote = ws.remote_head();
    let out = ws.run(&["--resume"], false);
    assert!(
        !combined_output(&out).contains("Attempt 1/"),
        "{}",
        combined_output(&out)
    );
    assert_eq!(ws.remote_head(), remote);
}

#[test]
fn verify_and_require_changes_cannot_succeed_with_an_empty_pipeline() {
    for flag in ["--verify-pushed", "--require-changes"] {
        let ws = prepared();
        ws.write_config(&json!({"pipeline":[]}));
        ws.run(&[flag], false);
        assert_eq!(ws.remote_commit_count(), 1);
    }
}

#[test]
fn a_non_generating_error_has_a_short_redacted_diagnostic() {
    let ws = prepared();
    ws.write_config(&json!({"pipeline":[{"name":"check","run":"echo 'repository unavailable https://alice:secret@repo.invalid/v1?token=hidden' >&2; exit 18"}]}));
    let out = ws.run(&[], false);
    let text = combined_output(&out);
    assert!(
        text.contains("repository unavailable") && text.contains("18"),
        "{text}"
    );
    assert!(
        !text.contains("secret") && !text.contains("hidden"),
        "{text}"
    );
}

#[test]
fn readme_release_command_with_a_shared_config_publishes_only_the_built_version() {
    let ws = PipelineWorkspace::new();
    ws.write(
        ".auto-push.shared.json",
        &json!({
            "generate":{"provider":{"command":"../unexpected-ai","args":[]}},
            "push_policy":"rebase"
        })
        .to_string(),
    );
    ws.script("unexpected-ai", "touch ../ai-ran; exit 1");
    ws.git(&["add", ".auto-push.shared.json"]);
    ws.git(&["commit", "-m", "shared release config"]);
    ws.git(&["push"]);
    ws.checkout_release_branch("rel-1");
    let base = ws.head();
    ws.write("base.txt", "unrelated staged edit");
    ws.git(&["add", "base.txt"]);
    ws.write("base.txt", "unrelated unstaged edit");
    fs::create_dir_all(ws.repo().join("src-tauri")).unwrap();
    ws.write("package.json", r#"{"version":"1.0.458"}"#);
    ws.write("src-tauri/tauri.conf.json", r#"{"version":"1.0.458"}"#);
    let out = ws.run_auto_push(&[
        "--require-config",
        "--expected-base",
        &base,
        "--push-policy",
        "fail",
        "--path",
        "package.json",
        "--path",
        "src-tauri/tauri.conf.json",
        "--require-changes",
        "--var",
        "release_version=1.0.458",
        "--message-template",
        "chore(release): v{{ release_version }}",
        "--verify-pushed",
        "--result-file",
        ".git/release-result.json",
    ]);
    assert!(out.status.success(), "{}", combined_output(&out));
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(ws.repo().join(".git/release-result.json")).unwrap())
            .unwrap();
    assert_eq!(report["verification"], "exact");
    assert_eq!(report["commit_created"], true);
    assert_eq!(report["commit_sha"], ws.remote_head());
    assert_eq!(report["based_on_expected_base"], true);
    assert_eq!(report["target_branch"], "main");
    assert_eq!(report["commit_message"], "chore(release): v1.0.458");
    assert_eq!(
        ws.git(&["diff", "--name-only", "HEAD^", "HEAD"]),
        "package.json\nsrc-tauri/tauri.conf.json"
    );
    assert_eq!(ws.git(&["show", ":base.txt"]), "unrelated staged edit");
    assert_eq!(
        fs::read_to_string(ws.repo().join("base.txt")).unwrap(),
        "unrelated unstaged edit"
    );
    assert!(!ws.root.path().join("ai-ran").exists());
    assert!(!ws.repo().join(".auto-push.json").exists());
}

#[test]
fn result_path_cannot_replace_the_index_lock_or_recovery_record() {
    let ws = prepared();
    let head = ws.head();
    let before = fs::read(ws.repo().join(".git/index")).unwrap();
    for name in [
        ".git/index",
        ".git/auto-push.lock",
        ".git/auto-push-resume.json",
        ".auto-push.json",
        ".gitignore",
    ] {
        let out = ws.run_auto_push(&["-m", "unsafe", "--result-file", name]);
        assert!(!out.status.success(), "{}", combined_output(&out));
        assert_eq!(ws.head(), head);
        assert_eq!(fs::read(ws.repo().join(".git/index")).unwrap(), before);
    }
    assert!(!ws.repo().join(".git/auto-push-resume.json").exists());
}

#[test]
fn local_only_override_takes_precedence_over_configured_verification() {
    let ws = prepared();
    let mut config = ws.config();
    config["verify_pushed"] = json!(true);
    ws.write_config(&config);
    ws.run(&["--no-push"], true);
    assert_eq!(ws.result()["push_status"], "local_only");
    assert_eq!(ws.remote_commit_count(), 1);
}

#[test]
fn explicit_result_is_also_published_on_early_help_and_version_exits() {
    let dir = tempdir();
    for flag in ["--help", "--version"] {
        let path = dir.path().join(format!("{flag}.json"));
        let out = auto_push_bin()
            .current_dir(dir.path())
            .arg(flag)
            .arg(format!("--result-file={}", path.display()))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", combined_output(&out));
        let report: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(report["status"], "success");
        assert_eq!(report["commit_created"], false);
        assert_eq!(report["steps"], json!([]));
    }
}

#[test]
fn failed_checks_pull_and_commit_hooks_show_both_redacted_streams() {
    for step in ["tests", "lint", "pull", "commit", "push"] {
        let ws = prepared();
        let failure = "echo 'detailed stdout token=TOPSECRET'; echo 'first line' >&2; echo 'decisive error: https://user:PRIVATE@host/dir' >&2; exit 23";
        match step {
            "commit" => {
                ws.hook(false, "pre-commit", failure);
            }
            "push" => {
                ws.hook(false, "pre-push", failure);
            }
            "pull" => {
                let mut config = ws.config();
                config["pipeline"][1]["run"] = json!(failure);
                ws.write_config(&config);
            }
            _ => ws.insert_step(
                "stage",
                json!({"name":step,"run":failure,"capture":"diagnostic"}),
            ),
        }
        let out = ws.run(&[], false);
        let text = combined_output(&out);
        assert!(
            text.contains("detailed stdout")
                && text.contains("first line")
                && text.contains("decisive error"),
            "{step}: {text}"
        );
        assert!(
            !text.contains("TOPSECRET") && !text.contains("PRIVATE"),
            "{step}: {text}"
        );
        assert!(!ws.result().to_string().contains("decisive error"));
        assert_eq!(ws.result()["failed_step"], step);
    }
}

#[test]
fn first_commit_can_be_created_and_verified_against_an_empty_origin() {
    let dir = tempdir();
    let repo = dir.path().join("new");
    git_in(dir.path(), &["init", "--bare", "-b", "main", "empty.git"]);
    git_in(dir.path(), &["init", "-b", "main", "new"]);
    git_in(&repo, &["config", "user.name", "Test"]);
    git_in(&repo, &["config", "user.email", "test@example.com"]);
    git_in(&repo, &["remote", "add", "origin", "../empty.git"]);
    fs::write(repo.join(".auto-push.json"), "{}").unwrap();
    fs::write(repo.join("file.txt"), "first").unwrap();
    let out = auto_push_bin()
        .current_dir(&repo)
        .args(["-m", "first", "--require-changes", "--verify-pushed"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", combined_output(&out));
    assert_eq!(
        git_in(&dir.path().join("empty.git"), &["show", "main:file.txt"]),
        "first"
    );
    assert_eq!(git_in(&repo, &["rev-list", "--count", "HEAD"]).trim(), "1");
}

#[test]
fn noninteractive_pipeline_disables_git_and_ssh_prompts_and_preserves_ssh_options() {
    let ws = prepared();
    ws.write_config(&json!({"pipeline":[{"name":"inspect","run":r#"test "$GIT_TERMINAL_PROMPT" = 0 && echo "$GIT_SSH_COMMAND" > ../ssh-command"#}]}));
    for explicit in [false, true] {
        let mut cmd = ws.command();
        cmd.env_remove("GIT_TERMINAL_PROMPT")
            .env_remove("GIT_SSH")
            .env_remove("GIT_SSH_COMMAND");
        if explicit {
            cmd.env("GIT_SSH_COMMAND", "ssh -i /example/key");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", combined_output(&out));
        let ssh = fs::read_to_string(ws.root.path().join("ssh-command")).unwrap();
        assert!(ssh.contains("BatchMode=yes"), "{ssh}");
        if explicit {
            assert!(ssh.contains("-i /example/key"));
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn ordinary_steps_can_use_terminal_input_without_forcing_batch_mode() {
    let ws = prepared();
    ws.write_config(&json!({"pipeline":[{"name":"check-tty","run":
        r#"test -t 0 && test -z "${GIT_TERMINAL_PROMPT+x}" && touch ../foreground"#}]}));
    // Use a private pseudo-terminal. No real prompt, key, or SSH endpoint.
    let mut terminal = isolated("script");
    terminal
        .current_dir(ws.repo())
        .env("HOME", ws.home())
        .env("TMPDIR", ws.root.path())
        .env("SHELL", "/bin/sh")
        .env_remove("GIT_TERMINAL_PROMPT");
    #[cfg(target_os = "macos")]
    terminal.args(["-q", "../transcript", env!("CARGO_BIN_EXE_auto-push")]);
    #[cfg(target_os = "linux")]
    terminal
        .env("AUTO_PUSH_BIN", env!("CARGO_BIN_EXE_auto-push"))
        .args(["-qec", r#"exec "$AUTO_PUSH_BIN""#, "../transcript"]);
    let out = terminal.output().unwrap();
    assert!(
        out.status.success() && ws.root.path().join("foreground").exists(),
        "{}",
        combined_output(&out)
    );
}
