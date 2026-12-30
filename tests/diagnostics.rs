mod common;
use common::*;
use serde_json::json;
use std::fs;

#[test]
fn all_diagnostics_are_read_only_even_during_provider_detection() {
    let ws = PipelineWorkspace::new();
    ws.write(".gitignore", "# existing\n");
    ws.write("base.txt", "unstaged");
    ws.write("untracked.txt", "untouched");
    ws.script("claude", "touch ../provider-ran");
    let before = fs::read(ws.repo().join(".git/index")).unwrap();
    let head = ws.head();
    for mode in ["--dry-run", "--show-config", "--doctor"] {
        let out = ws
            .command()
            .arg(mode)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", ws.root.path().display()),
            )
            .output()
            .unwrap();
        let text = combined_output(&out);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("would create .auto-push.json"), "{text}");
        assert!(!ws.root.path().join("provider-ran").exists());
        assert!(!ws.repo().join(".auto-push.json").exists());
        assert!(!ws.repo().join(".git/auto-push.lock").exists());
        assert_eq!(fs::read(ws.repo().join(".git/index")).unwrap(), before);
        assert_eq!(
            fs::read_to_string(ws.repo().join(".gitignore")).unwrap(),
            "# existing\n"
        );
        assert_eq!(
            fs::read_to_string(ws.repo().join("base.txt")).unwrap(),
            "unstaged"
        );
        assert_eq!(
            fs::read_to_string(ws.repo().join("untracked.txt")).unwrap(),
            "untouched"
        );
        assert_eq!(ws.head(), head);
        if mode == "--show-config" {
            let merged: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(merged["pipeline"][0]["builtin"], "stash");
            assert_eq!(merged["pipeline"][2]["builtin"], "restore");
            assert_eq!(merged["pipeline"][6]["builtin"], "push");
        }
    }
}

#[test]
fn require_config_rejects_missing_project_config_even_with_a_global_config() {
    let ws = PipelineWorkspace::new();
    fs::write(
        ws.home().join(".auto-push.json"),
        r#"{"pipeline":[{"name":"bad","run":"touch ../ran"}]}"#,
    )
    .unwrap();
    let before = fs::read(ws.repo().join(".git/index")).unwrap();
    let out = ws.run(&["--require-config"], false);
    assert!(combined_output(&out).contains("require-config"));
    assert_eq!(before, fs::read(ws.repo().join(".git/index")).unwrap());
    for path in [
        ".auto-push.json",
        ".gitignore",
        ".git/auto-push.lock",
        "../ran",
    ] {
        assert!(!ws.repo().join(path).exists());
    }
}

#[test]
fn explicit_config_replaces_local_files_and_uses_upstream_even_for_saved_legacy_push() {
    let ws = PipelineWorkspace::new();
    ws.checkout_release_branch("rel-1");
    ws.write_bare_push_pipeline_config();
    let mut config = ws.config();
    config["pipeline"][3]["run"] = json!("git push origin {{ branch }}");
    config["generate"] = json!({"message_template":"release: {{ release_version }}"});
    fs::write(ws.root.path().join("job.json"), config.to_string()).unwrap();
    ws.write(".auto-push.json", "broken");
    ws.write("base.txt", "bump");
    let args = [
        "--config",
        "../job.json",
        "--require-config",
        "--var",
        "release_version=1.2",
    ];
    let out = ws.command().args(args).arg("--doctor").output().unwrap();
    let text = combined_output(&out);
    for fragment in [
        "job.json",
        "origin/main",
        "origin/rel-1",
        "differs from upstream",
    ] {
        assert!(text.contains(fragment), "{text}");
    }
    ws.run(&args, true);
    assert_eq!(ws.last_remote_message().trim_end(), "release: 1.2");
    assert_eq!(ws.remote_branches(), vec!["main"]);
    assert_eq!(
        fs::read_to_string(ws.repo().join(".auto-push.json")).unwrap(),
        "broken"
    );
}

#[test]
fn shared_and_local_files_layer_with_branch_and_per_run_overrides() {
    let ws = PipelineWorkspace::new();
    fs::write(
        ws.home().join(".auto-push.json"),
        r#"{"vars":{"a":"global","b":"global"}}"#,
    )
    .unwrap();
    ws.write(".auto-push.shared.json", &json!({
        "vars":{"b":"shared","c":"shared"},
        "pipeline":[{"name":"notify","run":"echo '{{ a }} {{ b }} {{ c }} {{ job }}' > ../out"}],
        "branches":{"ma*":{"vars":{"c":"branch"}}}
    }).to_string());
    ws.write_config(&json!({"vars":{"a":"local","c":"local"}}));
    ws.run(&["--require-config", "--var", "job=one"], true);
    assert_eq!(
        fs::read_to_string(ws.root.path().join("out")).unwrap(),
        "local shared branch one\n"
    );
    fs::remove_file(ws.repo().join(".auto-push.json")).unwrap();
    ws.run(&["--require-config", "--var", "job=two"], true);
    assert_eq!(
        fs::read_to_string(ws.root.path().join("out")).unwrap(),
        "global shared branch two\n"
    );
    assert!(!ws.repo().join(".auto-push.json").exists());
    assert!(!ws.repo().join(".gitignore").exists());
}

#[test]
fn doctor_lists_missing_programs_operations_signing_and_unknown_keys_without_running_code() {
    let ws = PipelineWorkspace::new();
    ws.write("base.txt", "change");
    ws.git(&["config", "commit.gpgSign", "true"]);
    ws.git(&["config", "user.signingKey", "SUPER_PRIVATE_ID"]);
    ws.hook(false, "pre-commit", "touch ../hook-ran");
    ws.script("ai", "touch ../ai-ran");
    ws.write_config(&json!({
        "typo":true,
        "generate":{"timeout_sec":9},
        "pipeline":[
            {"name":"tests","run":"echo hello && missing-check-xyz --secret aaa","bad_key":true},
            {"name":"another","command":"also-missing-xyz"},
            {"name":"generate","command":"../ai","args":["{{ diff }}"],"capture":"commit_message"}
        ]
    }));
    fs::write(
        ws.repo().join(".git/MERGE_HEAD"),
        format!("{}\n", ws.head()),
    )
    .unwrap();
    let out = ws.run_auto_push(&["--doctor"]);
    let text = combined_output(&out);
    assert!(out.status.success(), "{text}");
    for expected in [
        env!("CARGO_PKG_VERSION"),
        "base.txt",
        "typo",
        "timeout_sec",
        "bad_key",
        "merge",
        "origin/main",
        "missing-check-xyz MISSING",
        "also-missing-xyz MISSING",
        "../ai available",
        "pre-commit: enabled",
        "commit.gpgSign: true",
        "user.signingKey: configured",
    ] {
        assert!(text.contains(expected), "missing {expected} in {text}");
    }
    assert!(!text.contains("SUPER_PRIVATE_ID"));
    assert!(!ws.root.path().join("ai-ran").exists());
    assert!(!ws.root.path().join("hook-ran").exists());
}

#[test]
fn dry_run_previews_only_selected_changes_and_warns_for_unknown_skip() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("exit 99");
    ws.write("version.json", "1");
    ws.write("other.json", "2");
    ws.write("unrelated.txt", "unrelated");
    let out = ws.run_auto_push(&[
        "--dry-run",
        "--path",
        "*.json",
        "--exclude",
        "other.json",
        "--skip",
        "tesst",
    ]);
    assert!(out.status.success(), "{}", combined_output(&out));
    let text = combined_output(&out);
    assert!(
        text.contains("version.json") && text.contains("unknown --skip") && text.contains("tesst"),
        "{text}"
    );
    assert!(
        !text.contains("unrelated.txt") && !text.contains("other.json"),
        "{text}"
    );
}

#[test]
fn only_exact_legacy_stash_pairs_upgrade_and_opt_out_wins() {
    let ws = PipelineWorkspace::new();
    for (enabled, custom) in [(true, false), (false, false), (true, true)] {
        ws.write_default_pipeline_config("echo msg");
        let mut config = ws.config();
        config["safe_stash"] = json!(enabled);
        if custom {
            config["pipeline"][0]["run"] = json!("git stash push -m 'mine' || true");
        }
        ws.write_config(&config);
        let stored = fs::read(ws.repo().join(".auto-push.json")).unwrap();
        let out = ws.run_auto_push(&["--show-config"]);
        assert!(out.status.success(), "{}", combined_output(&out));
        let merged: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        if enabled && !custom {
            assert_eq!(merged["pipeline"][0]["builtin"], "stash");
            assert_eq!(merged["pipeline"][2]["builtin"], "restore");
        } else {
            for i in [0, 2] {
                assert_eq!(merged["pipeline"][i]["run"], config["pipeline"][i]["run"]);
            }
        }
        assert_eq!(fs::read(ws.repo().join(".auto-push.json")).unwrap(), stored);
    }
}

#[test]
fn dry_run_does_not_execute_completion_or_write_configured_result() {
    let ws = PipelineWorkspace::new();
    ws.write_config(&json!({"pipeline":[],"result_file":"../result.json","completion_hook":{"command":"../notify"}}));
    ws.script("notify", "touch ../notified");
    for arg in ["--dry-run", "--doctor", "--show-config"] {
        let out = ws.run_auto_push(&[arg]);
        assert!(out.status.success(), "{}", combined_output(&out));
        assert!(!ws.root.path().join("notified").exists());
        assert!(!ws.result_path().exists());
    }
}

#[test]
fn diagnostics_in_an_unborn_repository_need_neither_remote_nor_message_values() {
    let dir = tempdir();
    init_repo(dir.path());
    fs::write(dir.path().join("version"), "v1").unwrap();
    fs::write(
        dir.path().join(".auto-push.json"),
        r#"{"message_template":"bump {{ release_version }}"}"#,
    )
    .unwrap();
    for mode in ["--dry-run", "--doctor", "--show-config"] {
        let out = auto_push_bin()
            .current_dir(dir.path())
            .arg(mode)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", combined_output(&out));
        if mode == "--dry-run" {
            assert!(combined_output(&out).contains("version"));
        }
        assert!(!dir.path().join(".git/index").exists());
    }
}

#[test]
fn explicit_unsafe_git_flags_are_refused_before_mutation() {
    for command in [
        "git push --force origin main",
        "git push --mirror origin",
        "git push --force-with-lease",
        "git commit -n -m release",
        "git commit --amend -m release",
        "git push origin +HEAD:main",
        "git commit --no-verify -m release",
        "git -c core.hooksPath=/dev/null push",
    ] {
        let ws = PipelineWorkspace::new();
        // A failing first command prevents the dangerous step running even if validation regresses.
        ws.write_config(&json!({"pipeline":[{"name":"sentinel","run":"touch ../started; exit 2"},{"name":"unsafe","run":command}]}));
        ws.run(&[], false);
        assert!(
            !ws.root.path().join("started").exists(),
            "unsafe command passed validation: {command}"
        );
        assert_eq!(ws.result()["failed_step"], "config");
    }
}

#[test]
fn doctor_warns_for_nested_unknown_fields_and_never_prints_the_values() {
    let ws = PipelineWorkspace::new();
    ws.write_config(&json!({"generate":{"provider":{"command":"fake","args":[],"typo":"private-value"},"prompts":{"simple":"ok","misspelled":"private-value"},"commit_style":{"bad_style":"private-value"}}}));
    let out = ws.run_auto_push(&["--doctor"]);
    let text = combined_output(&out);
    assert!(out.status.success(), "{text}");
    for field in ["typo", "misspelled", "bad_style"] {
        assert!(text.contains(field), "{text}");
    }
    assert!(!text.contains("private-value"));
}

#[test]
fn preview_respects_skipped_stage_and_commit() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("echo msg");
    ws.write("a-staged", "staged");
    ws.git(&["add", "a-staged"]);
    ws.write("z-unstaged", "other");
    let out = ws.run_auto_push(&["--dry-run", "--skip", "stage"]);
    let text = combined_output(&out);
    assert!(
        text.contains("a-staged") && !text.contains("z-unstaged"),
        "{text}"
    );
    let out = ws.run_auto_push(&["--dry-run", "--skip", "commit"]);
    let text = combined_output(&out);
    assert!(
        !text.contains("a-staged") && !text.contains("z-unstaged"),
        "{text}"
    );
}
