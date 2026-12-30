mod common;
use common::*;
use serde_json::json;
use std::fs;

fn staged_push(run: &str) -> PipelineWorkspace {
    let ws = PipelineWorkspace::new();
    ws.write("base.txt", "release");
    ws.write_config(&json!({"pipeline":[
        {"name":"stage","run":"git add -A"},
        {"name":"push","run":run}
    ]}));
    ws
}

#[test]
fn combined_push_rejection_reports_the_local_commit_and_original_error() {
    let ws = staged_push("git commit -m combined && git push");
    let before = ws.head();
    ws.hook(true, "pre-receive", "echo rejected-combined >&2; exit 1");
    let out = ws.run(&["--verify-pushed"], false);
    let text = combined_output(&out);
    assert!(text.contains("rejected-combined"), "{text}");
    assert_ne!(ws.head(), before);
    assert_eq!(ws.remote_head(), before);
    let report = ws.result();
    assert_eq!(report["commit_sha"], ws.head());
    assert_eq!(report["commit_created"], true);
    assert_eq!(report["push_status"], "failed");
    assert_ne!(report["remote_contains"], true);
}

#[test]
fn combined_commit_and_push_verifies_the_resulting_sha_in_all_modes() {
    for mode in ["default", "policy", "base"] {
        let ws = staged_push("git commit -m '{{ commit_message }}' && git push origin HEAD:main");
        let base = ws.head();
        let mut args = vec![
            "--require-changes",
            "--verify-pushed",
            "-m",
            "one 'combined' commit",
        ];
        match mode {
            "policy" => args.extend(["--push-policy", "fail"]),
            "base" => args.extend(["--expected-base", &base]),
            _ => {}
        }
        ws.run(&args, true);
        assert_eq!(ws.remote_commit_count(), 2);
        assert_eq!(ws.remote_head(), ws.head());
        let report = ws.result();
        assert_eq!(report["commit_created"], true);
        assert_eq!(report["commit_sha"], ws.head());
        assert_eq!(report["commit_message"], "one 'combined' commit");
        assert_eq!(report["verification"], "exact");
        if mode == "base" {
            assert_eq!(report["based_on_expected_base"], true);
        }
    }
}

#[test]
fn failed_deploy_after_delivery_is_not_a_successful_push_step() {
    for args in [vec![], vec!["--push-policy", "fail"]] {
        let ws = staged_push("git commit -m app && git push && echo 'deploy lost' >&2 && exit 23");
        let out = ws.run(&args, false);
        let text = combined_output(&out);
        assert!(
            text.contains("deploy lost") && text.contains("23"),
            "{text}"
        );
        assert_eq!(ws.remote_head(), ws.head());
        assert_eq!(ws.remote_commit_count(), 2);
        assert_eq!(ws.result()["commit_sha"], ws.head());
        assert_eq!(ws.result()["failed_step"], "push");
    }
}

#[test]
fn failed_tag_after_successful_main_push_remains_fatal() {
    let ws = PipelineWorkspace::new();
    ws.write("base.txt", "release");
    ws.git(&["tag", "release"]);
    ws.hook(
        true,
        "pre-receive",
        r#"while read old new name; do
    if [ "$name" = refs/tags/release ]; then echo rejected-tag >&2; exit 1; fi
done"#,
    );
    ws.write_config(&json!({"pipeline":[
        {"name":"stage","run":"git add -A"},
        {"name":"commit","run":"git commit -m release"},
        {"name":"push","builtin":"push"},
        {"name":"publish-tags","run":"git push --tags"}
    ]}));
    let out = ws.run(&["--verify-pushed"], false);
    assert!(combined_output(&out).contains("rejected-tag"));
    assert_eq!(ws.remote_head(), ws.head());
    assert!(git_in(&ws.remote(), &["tag"]).is_empty());
    let report = ws.result();
    assert_eq!(report["failed_step"], "publish-tags");
    assert_eq!(report["push_status"], "pushed");
    assert_eq!(report["verification"], "exact");
    assert!(!ws.repo().join(".git/auto-push-resume.json").exists());
}

#[test]
fn tag_only_steps_run_as_written_and_never_claim_branch_delivery() {
    for (name, run) in [
        ("push", "git push --tags"),
        ("push", "git push origin --tags"),
        ("tags", "git push origin refs/tags/release"),
        ("push", "git push origin release"),
    ] {
        let ws = PipelineWorkspace::new();
        let base = ws.head();
        ws.git(&["tag", "release"]);
        ws.write("base.txt", "local");
        ws.write_config(&json!({"pipeline":[
            {"name":"stage","run":"git add -A"},
            {"name":"commit","run":"git commit -m local"},
            {"name":name,"run":run}
        ]}));
        let out = ws.run(&["--push-policy", "fail", "--expected-base", &base], true);
        assert!(
            combined_output(&out).contains("Warning"),
            "{}",
            combined_output(&out)
        );
        assert_eq!(git_in(&ws.remote(), &["tag"]).trim(), "release");
        assert_eq!(ws.remote_head(), base);
        assert_eq!(ws.result()["push_status"], "local_only");
        assert!(ws.result()["verification"].is_null());
    }
}

#[test]
fn explicit_other_remote_and_deploy_ref_are_only_warned_and_never_retargeted() {
    for (args, expected_branch) in [
        (vec!["push", "fork", "main"], "main"),
        (vec!["push", "origin", "main:production"], "production"),
    ] {
        let ws = PipelineWorkspace::new();
        let before = ws.head();
        git_in(ws.root.path(), &["init", "--bare", "fork.git"]);
        ws.git(&["remote", "add", "fork", "../fork.git"]);
        ws.write("base.txt", "deploy");
        ws.write_config(&json!({"pipeline":[
            {"name":"stage","run":"git add -A"},
            {"name":"commit","run":"git commit -m deploy"},
            {"name":"push","command":"git","args":args}
        ]}));
        let out = ws.run(&["--push-policy", "fail"], true);
        let text = combined_output(&out);
        assert!(
            text.contains("Warning") && !text.contains("use --push-policy fail"),
            "{text}"
        );
        let dest = if args[1] == "fork" {
            ws.root.path().join("fork.git")
        } else {
            ws.remote()
        };
        assert_eq!(
            git_in(&dest, &["rev-parse", expected_branch]).trim(),
            ws.head()
        );
        assert_eq!(ws.remote_head(), before);
        assert_eq!(ws.result()["push_status"], "local_only");
    }
}

#[test]
fn destination_options_runtime_values_and_captures_do_not_trigger_preflight_rejection() {
    for command in [
        "git push -o ci.skip origin main",
        "git push --push-option=ci.skip origin HEAD:main",
        "git push origin $BRANCH",
        "git push origin $(printf main)",
        "git push origin {{ destination }}",
    ] {
        let ws = PipelineWorkspace::new();
        git_in(
            &ws.remote(),
            &["config", "receive.advertisePushOptions", "true"],
        );
        ws.hook(
            true,
            "pre-receive",
            r#"echo "${GIT_PUSH_OPTION_0:-none}" > ../option"#,
        );
        ws.write("base.txt", "changed");
        ws.write_config(&json!({"pipeline":[
            {"name":"branch-name","run":"echo main","capture":"destination"},
            {"name":"stage","run":"git add -A"},
            {"name":"commit","run":"git commit -m changed"},
            {"name":"push","run":command}
        ]}));
        let out = ws
            .command()
            .env("BRANCH", "main")
            .args(["--push-policy", "fail", "--verify-pushed", "--result-file"])
            .arg(ws.result_path())
            .output()
            .unwrap();
        let text = combined_output(&out);
        assert!(
            out.status.success() && text.contains("Warning"),
            "{command}: {text}"
        );
        assert!(!text.contains("use --push-policy fail"));
        assert_eq!(ws.remote_head(), ws.head());
        assert_eq!(ws.result()["verification"], "exact");
        if command.contains("ci.skip") {
            assert_eq!(
                fs::read_to_string(ws.root.path().join("option"))
                    .unwrap()
                    .trim(),
                "ci.skip"
            );
        }
    }
}

#[test]
fn literal_non_upstream_branch_is_blocked_only_for_the_main_push() {
    let ws = PipelineWorkspace::new();
    ws.checkout_release_branch("rel-42");
    ws.write_config(&json!({"pipeline":[
        {"name":"sentinel","run":"touch ../started"},
        {"name":"push","run":"git push origin rel-42"}
    ]}));
    let out = ws.run(&[], false);
    let text = combined_output(&out);
    assert!(
        text.contains("differs from upstream") && !text.contains("use --push-policy fail"),
        "{text}"
    );
    assert!(!ws.root.path().join("started").exists());
    let mut cfg = ws.config();
    cfg["pipeline"][1]["name"] = json!("publish-release-branch");
    ws.write_config(&cfg);
    // Git may map an unqualified source to its configured upstream. Check
    // the argv itself so this is independent of that Git version detail.
    let second = ws
        .with_git_wrapper(r#"if [ "$1" = push ]; then echo "$@" >> ../actual; fi"#)
        .args(["--push-policy", "fail"])
        .output()
        .unwrap();
    assert!(second.status.success(), "{}", combined_output(&second));
    assert_eq!(
        fs::read_to_string(ws.root.path().join("actual")).unwrap(),
        "push origin rel-42\n"
    );
}

#[test]
fn plain_upstream_response_loss_prints_the_error_even_when_verified() {
    let ws = PipelineWorkspace::new();
    ws.write("base.txt", "local");
    ws.write_config(&json!({"pipeline":[
        {"name":"stage","run":"git add -A"},
        {"name":"commit","run":"git commit -m local"},
        {"name":"push","run":"git push origin HEAD:main","on_error":"echo recovering >&2"}
    ]}));
    let out = ws
        .with_git_wrapper(
            r#"if [ "$1" = push ]; then
    git "$@"
    echo 'response lost password=PRIVATE' >&2
    exit 21
fi"#,
        )
        .arg("--result-file")
        .arg(ws.result_path())
        .output()
        .unwrap();
    let text = combined_output(&out);
    assert!(
        out.status.success() && text.contains("response lost") && !text.contains("PRIVATE"),
        "{text}"
    );
    assert_eq!(ws.result()["verification"], "exact");
    assert_eq!(ws.remote_head(), ws.head());
}

#[test]
fn custom_noop_and_sibling_commit_do_not_need_a_new_main_head() {
    let ws = PipelineWorkspace::new();
    let other = ws.other_client("lib", "sibling");
    let before = ws.head();
    ws.write_config(&json!({"pipeline":[
        {"name":"commit","run":"git commit -m optional || true"},
        {"name":"lib-commit","run":"cd ../other && echo new > lib && git add -A && git commit -m library"}
    ]}));
    ws.run(&[], true);
    assert_eq!(ws.head(), before);
    assert_eq!(
        git_in(&other, &["log", "-1", "--format=%s"]).trim(),
        "library"
    );
    assert_eq!(ws.result()["commit_created"], false);
    ws.write_config(&json!({"pipeline":[
        {"name":"commit","run":"git commit -m optional || true"},
        {"name":"push","builtin":"push"}
    ]}));
    ws.hook(false, "pre-push", "touch ../pushed");
    ws.run(&["--require-changes"], false);
    assert!(!ws.root.path().join("pushed").exists());
    assert_eq!(ws.head(), before);
}

#[test]
fn version_script_between_commit_and_push_refreshes_the_report() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("echo first");
    ws.write("base.txt", "first");
    ws.script(
        "version",
        "echo 2 > version && git add version && git commit -m second",
    );
    ws.insert_step("push", json!({"name":"version","command":"../version"}));
    ws.insert_step("push", json!({"name":"check-captures","run":"test '{{ commit_hash }}' = \"$(git rev-parse --short HEAD)\" && test '{{ commit_summary }}' = second"}));
    ws.run(&["--verify-pushed", "--require-changes"], true);
    assert_eq!(ws.remote_commit_count(), 3);
    assert_eq!(ws.result()["commit_message"], "second");
    assert_eq!(ws.result()["commit_sha"], ws.head());
    assert_eq!(ws.result()["verification"], "exact");
    assert_eq!(ws.remote_head(), ws.head());
}

#[test]
fn generate_without_message_capture_is_an_ordinary_command() {
    let ws = PipelineWorkspace::new();
    ws.write_config(&json!({"pipeline":[
        {"name":"generate","run":"echo generated > output"},
        {"name":"stage","run":"git add -A"},
        {"name":"commit","run":"git commit -m '{{ commit_message }}'"},
        {"name":"push","run":"git push"}
    ]}));
    ws.run(&["-m", "manual"], true);
    assert_eq!(ws.git(&["show", "HEAD:output"]), "generated");
    assert_eq!(ws.last_remote_message().trim(), "manual");
}

#[test]
fn explicit_push_options_never_hide_a_rejection_behind_an_old_remote_head() {
    let ws = PipelineWorkspace::new();
    ws.write_config(&json!({"pipeline":[{"name":"push","run":"git push -o ci.skip origin main"}]}));
    ws.hook(false, "pre-push", "echo option-rejection >&2; exit 1");
    let out = ws.run(&["--push-policy", "fail"], false);
    assert!(combined_output(&out).contains("option-rejection"));
    assert_ne!(ws.result()["remote_contains"], true);
}

#[test]
fn a_named_sibling_push_keeps_its_own_upstream_even_after_the_main_commit() {
    for mode in ["policy", "expected"] {
        let ws = PipelineWorkspace::new();
        let base = ws.head();
        let lib = ws.other_client("library.txt", "library");
        git_in(ws.root.path(), &["init", "--bare", "-b", "main", "lib.git"]);
        git_in(&lib, &["remote", "set-url", "origin", "../lib.git"]);
        ws.write("base.txt", "app work");
        ws.write_config(&json!({"pipeline":[
            {"name":"stage","run":"git add -A"},
            {"name":"commit","run":"git commit -m app"},
            {"name":"push","run":"cd ../other && git push origin main"}
        ]}));
        let args = if mode == "policy" {
            vec!["--push-policy", "fail"]
        } else {
            vec!["--expected-base", &base]
        };
        ws.run(&args, true);
        assert_eq!(
            git_in(
                &ws.root.path().join("lib.git"),
                &["show", "main:library.txt"]
            ),
            "library"
        );
        assert_eq!(ws.remote_head(), base);
        assert_eq!(ws.result()["push_status"], "local_only");
    }
}

#[test]
fn policy_does_not_discard_redirections_or_prefixed_commands() {
    for run in [
        "git push 2>../output",
        "MARKER=kept git push && touch ../after",
    ] {
        let ws = staged_push(run);
        ws.hook(false, "pre-push", "echo \"marker=$MARKER\" >&2");
        let out = ws.run(&["--push-policy", "fail"], true);
        if run.starts_with("git") {
            assert!(
                fs::read_to_string(ws.root.path().join("output"))
                    .unwrap()
                    .contains("marker=")
            );
        } else {
            assert!(ws.root.path().join("after").exists());
            assert!(combined_output(&out).contains("marker=kept"));
        }
    }
}

#[test]
fn a_custom_script_can_be_the_only_commit_producer_with_require_changes() {
    let ws = PipelineWorkspace::new();
    ws.script(
        "version",
        "echo '2' > version && git add -A && git commit -m version",
    );
    ws.write_config(&json!({"pipeline":[
        {"name":"version","run":"../version"},
        {"name":"push","builtin":"push"}
    ]}));
    ws.run(&["--require-changes", "--verify-pushed"], true);
    assert_eq!(ws.remote_head(), ws.head());
    assert_eq!(ws.result()["commit_created"], true);
    assert_eq!(ws.result()["commit_message"], "version");
}

#[test]
fn a_saved_pull_cannot_integrate_past_the_expected_base() {
    let ws = PipelineWorkspace::new();
    let base = ws.head();
    ws.write_config(&json!({"pipeline":[
        {"name":"pull","run":"git pull --rebase origin main"},
        {"name":"done","run":"touch ../ran"}
    ]}));
    // A custom pull cannot be replaced wholesale and running it would open
    // a second, unchecked fetch-and-integrate window.
    let out = ws.run(&["--expected-base", &base], false);
    assert!(combined_output(&out).contains("expected-base"));
    assert!(!ws.root.path().join("ran").exists());
    assert_eq!(ws.head(), base);
}

#[test]
fn custom_push_cannot_silently_discard_its_handler_under_explicit_policy() {
    for use_base in [false, true] {
        let ws = staged_push("git push origin HEAD:main");
        let mut cfg = ws.config();
        cfg["pipeline"][1]["on_error"] = json!("touch ../custom-recovery");
        ws.write_config(&cfg);
        let base = ws.head();
        let args = if use_base {
            vec!["--expected-base", &base]
        } else {
            vec!["--push-policy", "fail"]
        };
        let out = ws.run(&args, true);
        let text = combined_output(&out);
        assert!(
            text.contains("on_error") && text.contains("will not run") && text.contains("built-in"),
            "{text}"
        );
    }
}

#[test]
fn a_bare_push_routed_to_another_remote_cannot_recover_from_the_upstream() {
    let ws = PipelineWorkspace::new();
    ws.git(&["remote", "add", "publish", "../missing.git"]);
    ws.git(&["config", "branch.main.pushRemote", "publish"]);
    ws.write_config(&json!({"pipeline":[
        {"name":"publish","run":"git push"}
    ]}));
    let out = ws.run(&[], false);
    assert!(combined_output(&out).contains("publish"));
    assert_eq!(ws.result()["push_status"], "not_attempted");
    assert!(ws.result()["verification"].is_null());
    assert_eq!(ws.head(), ws.remote_head());
}

#[test]
fn a_failed_recovery_command_is_not_hidden_by_upstream_containment() {
    let ws = PipelineWorkspace::new();
    ws.hook(false, "pre-push", "echo 'push denied' >&2; exit 1");
    ws.write_config(&json!({"pipeline":[
        {"name":"push","run":"git push origin HEAD:main","on_error":"echo 'recovery failed' >&2; exit 17"}
    ]}));
    let out = ws.run(&[], false);
    let text = combined_output(&out);
    assert!(
        text.contains("push denied") && text.contains("recovery failed"),
        "{text}"
    );
    assert_eq!(ws.result()["status"], "failed");
}

#[test]
fn tag_only_success_after_skipped_push_keeps_the_commit_local() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("echo app");
    ws.write("base.txt", "local");
    let base = ws.head();
    ws.git(&["tag", "build"]);
    let mut cfg = ws.config();
    cfg["pipeline"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"tags","run":"git push --tags"}));
    ws.write_config(&cfg);
    ws.run(&["--skip", "push", "--push-policy", "fail"], true);
    assert_eq!(ws.remote_head(), base);
    assert_eq!(ws.result()["push_status"], "local_only");
    assert_eq!(git_in(&ws.remote(), &["tag"]).trim(), "build");
}

#[test]
fn a_bare_custom_push_without_tracking_cannot_claim_the_default_remote_as_proof() {
    let ws = PipelineWorkspace::new();
    ws.git(&["branch", "--unset-upstream"]);
    ws.git(&["config", "push.default", "nothing"]);
    ws.write_config(&json!({"pipeline":[{"name":"publish","run":"git push"}]}));
    let out = ws.run(&[], false);
    assert!(combined_output(&out).contains("push.default"));
    assert_ne!(ws.result()["remote_contains"], true);
    assert_eq!(ws.remote_head(), ws.head());
}
