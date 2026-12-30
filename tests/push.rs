mod common;
use common::*;
use serde_json::json;
use std::fs;

fn release() -> PipelineWorkspace {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("touch ../ai-ran; echo 'chore: release'");
    ws.write("base.txt", "built version\n");
    ws
}

#[test]
fn movement_before_start_is_detected_without_touching_changes_or_invoking_ai() {
    let ws = release();
    let before = ws.head();
    let other = ws.other_client("incoming", "new");
    git_in(&other, &["push", "origin", "main"]);
    let tip = ws.remote_head();
    let status = ws.git(&["status", "--porcelain"]);
    let out = ws.run(
        &["--expected-base", &before, "--push-policy", "rebase"],
        false,
    );
    assert!(combined_output(&out).contains("remote_moved"));
    assert_eq!(ws.result()["incoming_commits"], json!([tip]));
    assert_eq!(ws.result()["error_code"], "remote_moved");
    assert_eq!(ws.head(), before);
    assert_eq!(ws.git(&["status", "--porcelain"]), status);
    assert_eq!(
        fs::read_to_string(ws.repo().join("base.txt")).unwrap(),
        "built version\n"
    );
    assert!(!ws.root.path().join("ai-ran").exists());
    assert!(ws.git(&["stash", "list"]).is_empty());
}

#[test]
fn movement_after_pull_stops_before_ai_and_commit() {
    let ws = release();
    let before = ws.head();
    let tip = ws.race("generate", "incoming");
    ws.run(&["--expected-base", &before], false);
    assert_eq!(ws.result()["error_code"], "remote_moved");
    assert_eq!(ws.result()["incoming_commits"], json!([tip]));
    assert_eq!(ws.remote_head(), tip);
    assert_eq!(ws.head(), before);
    assert!(!ws.root.path().join("ai-ran").exists());
    assert_eq!(
        fs::read_to_string(ws.repo().join("base.txt")).unwrap(),
        "built version\n"
    );
}

#[test]
fn movement_after_commit_keeps_local_release_and_does_not_silently_rebase_on_resume() {
    let ws = release();
    let before = ws.head();
    let tip = ws.race("push", "incoming");
    ws.run(
        &["--expected-base", &before, "--push-policy", "rebase"],
        false,
    );
    let local = ws.head();
    let report = ws.result();
    assert_eq!(report["error_code"], "remote_moved");
    assert_eq!(report["commit_created"], true);
    assert_eq!(report["based_on_expected_base"], true);
    assert_eq!(report["commit_sha"], local);
    assert_eq!(ws.git(&["rev-parse", "HEAD^"]), before);
    ws.run(&["--resume"], false);
    assert_eq!(ws.result()["error_code"], "remote_moved");
    assert_eq!(ws.head(), local);
    assert_eq!(ws.remote_head(), tip);
}

#[test]
fn matching_build_base_reports_direct_parent() {
    let ws = release();
    let base = ws.head();
    ws.run(&["--expected-base", &base, "--verify-pushed"], true);
    assert_eq!(ws.result()["based_on_expected_base"], true);
    assert_eq!(ws.result()["expected_base"], base);
    assert_eq!(ws.result()["verification"], "exact");
    assert_eq!(ws.head(), ws.remote_head());
}

#[test]
fn rebase_only_replays_this_runs_commit_on_a_clean_race() {
    let ws = release();
    let other = ws.race("push", "incoming");
    ws.run_with_git(":", &["--push-policy", "rebase", "--verify-pushed"], true);
    assert_eq!(ws.head(), ws.remote_head());
    assert_eq!(ws.git(&["rev-parse", "HEAD^"]), other);
    assert_eq!(
        ws.git(&["show", "HEAD:incoming"]),
        "independent upstream edit"
    );
    assert_eq!(ws.remote_commit_count(), 3);
    assert_eq!(ws.result()["commit_sha"], ws.head());
    assert_eq!(ws.attempts().lines().count(), 2);
}

#[test]
fn fail_policy_never_integrates_remote_race() {
    let ws = release();
    let other = ws.race("push", "incoming");
    ws.run_with_git(":", &["--push-policy", "fail"], false);
    assert_eq!(ws.result()["error_code"], "non_fast_forward");
    assert_eq!(ws.remote_head(), other);
    assert_eq!(ws.attempts().lines().count(), 1);
}

#[test]
fn conflicting_rebase_is_aborted_without_rewriting_original_commit() {
    let ws = release();
    let initial = ws.head();
    let other = ws.race("push", "base.txt");
    ws.run(&["--push-policy", "rebase"], false);
    assert_eq!(ws.result()["error_code"], "rebase_conflict");
    assert_eq!(ws.result()["commit_sha"], ws.head());
    assert_eq!(ws.remote_head(), other);
    assert_eq!(ws.git(&["rev-parse", "HEAD^"]), initial);
    assert_eq!(ws.git(&["symbolic-ref", "--short", "HEAD"]), "main");
    assert!(ws.git(&["ls-files", "-u"]).is_empty());
    assert!(!ws.repo().join(".git/rebase-merge").exists());
    assert!(!ws.repo().join(".git/rebase-apply").exists());
    assert_eq!(ws.git(&["show", "HEAD:base.txt"]), "built version");
}

#[test]
fn network_retry_from_rel_1_targets_master_on_every_attempt() {
    let ws = release();
    ws.git(&["push", "origin", "HEAD:master"]);
    ws.checkout_release_branch("rel-1");
    ws.git(&["branch", "--set-upstream-to=origin/master", "rel-1"]);
    ws.write_bare_push_pipeline_config();
    ws.run_with_git(r#"if [ ! -f ../retried ]; then touch ../retried; echo "fatal: connection reset by peer" >&2; exit 128; fi"#,
        &["--push-policy","rebase","--verify-pushed","-m","release"],true);
    let attempts = ws.attempts();
    assert_eq!(attempts.lines().count(), 2);
    for attempt in attempts.lines() {
        assert!(
            attempt.contains("origin HEAD:refs/heads/master"),
            "{attempt}"
        );
    }
    assert_eq!(ws.remote_branches(), vec!["main", "master"]);
    assert_eq!(ws.result()["local_branch"], "rel-1");
    assert_eq!(ws.result()["target_branch"], "master");
    assert_eq!(
        ws.head(),
        git_in(&ws.remote(), &["rev-parse", "master"]).trim()
    );
}

#[test]
fn auth_and_protection_are_terminal_and_transient_failure_is_bounded() {
    for (msg, code, count) in [
        (
            "fatal: Authentication failed for https://alice:s3cret@server/repo",
            "authentication_failed",
            1,
        ),
        (
            "remote: protected branch hook declined",
            "protected_branch",
            1,
        ),
        (
            "fatal: unable to access repo: Could not resolve host",
            "network_error",
            3,
        ),
    ] {
        let ws = release();
        let out = ws.run_with_git(
            &format!("echo '{msg}' >&2; exit 128"),
            &["--push-policy", "rebase"],
            false,
        );
        assert_eq!(ws.attempts().lines().count(), count);
        assert_eq!(ws.result()["error_code"], code);
        assert!(!combined_output(&out).contains("s3cret"));
        assert_eq!(ws.remote_commit_count(), 1);
    }
}

#[test]
fn pre_receive_rejection_is_not_retried_and_local_hooks_run() {
    let ws = release();
    ws.hook(
        true,
        "pre-receive",
        "echo rejected >> ../rejections; exit 1",
    );
    ws.hook(false, "pre-commit", "touch ../precommit");
    ws.hook(false, "pre-push", "touch ../prepush");
    ws.run_with_git(":", &["--push-policy", "rebase"], false);
    assert_eq!(ws.attempts().lines().count(), 1);
    assert_eq!(ws.result()["error_code"], "hook_rejected");
    assert_eq!(
        fs::read_to_string(ws.root.path().join("rejections")).unwrap(),
        "rejected\n"
    );
    for marker in ["precommit", "prepush"] {
        assert!(ws.root.path().join(marker).exists());
    }
}

#[test]
fn push_error_after_delivery_is_success_and_advanced_remote_is_distinguished() {
    for advanced in [true, false] {
        let ws = release();
        if advanced {
            ws.other_client("after-release", "new change");
        }
        let script = if advanced {
            r#"git "$@"
git -C ../other pull --rebase origin main
git -C ../other push origin main
echo 'client lost the response' >&2
exit 1"#
        } else {
            r#"git "$@"; exit 1"#
        };
        ws.insert_step("push", json!({"name":"before","run":"true"}));
        let mut config = ws.config();
        config["pipeline"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"after","run":"touch ../finished"}));
        ws.write_config(&config);
        ws.run_with_git(script, &["--verify-pushed"], true);
        assert_eq!(
            ws.result()["verification"],
            if advanced { "advanced" } else { "exact" }
        );
        assert_eq!(ws.result()["remote_contains"], true);
        assert_eq!(ws.result()["status"], "success");
        assert!(ws.root.path().join("finished").exists());
        assert_eq!(ws.attempts().lines().count(), 1);
    }
}

#[test]
fn verification_catches_a_false_success() {
    let ws = release();
    ws.run_with_git("exit 0", &["--verify-pushed"], false);
    assert_eq!(ws.result()["verification"], "missing");
    assert_eq!(ws.result()["remote_contains"], false);
    assert_eq!(ws.result()["error_code"], "verification_failed");
    assert_ne!(ws.head(), ws.remote_head());
}

#[test]
fn explicit_wrong_destination_cannot_create_a_stray_branch() {
    let ws = release();
    ws.checkout_release_branch("rel-1");
    let mut config = ws.config();
    config["pipeline"][6] = json!({"name":"push","run":"git push origin HEAD:wrong"});
    ws.write_config(&config);
    let original = ws.head();
    let out = ws.run(&[], false);
    assert!(combined_output(&out).contains("differs from upstream"));
    assert_eq!(original, ws.head());
    assert_eq!(ws.remote_branches(), vec!["main"]);
    ws.run(&["--push-policy", "fail", "--verify-pushed"], true);
    assert_eq!(ws.remote_branches(), vec!["main"]);
    assert_eq!(ws.remote_head(), ws.head());
}

#[test]
fn prior_local_commit_is_never_rewritten_to_fix_a_race() {
    let ws = release();
    ws.write("prior", "previous local commit");
    ws.git(&["add", "prior"]);
    ws.git(&["commit", "-m", "prior local"]);
    let prior = ws.head();
    let other = ws.race("push", "incoming");
    ws.run(&["--push-policy", "rebase"], false);
    assert_eq!(ws.git(&["rev-parse", "HEAD^"]), prior);
    assert_eq!(ws.remote_head(), other);
}

#[test]
fn failing_local_pre_push_hook_is_terminal() {
    let ws = release();
    ws.hook(false, "pre-push", "echo attempt >> ../local-hook; exit 1");
    ws.run_with_git(":", &["--push-policy", "rebase"], false);
    assert_eq!(ws.attempts().lines().count(), 1);
    assert_eq!(ws.result()["error_code"], "hook_rejected");
    assert_eq!(ws.remote_commit_count(), 1);
}

#[test]
fn rebase_refuses_a_commit_published_on_an_untracked_remote_branch() {
    let ws = release();
    let parent = ws.head();
    // Push by filesystem URL, so this repo gets no origin/published tracking
    // ref. Publish a descendant too to exercise an ancestry check, not just
    // a scan for exact tip equality.
    ws.script(
        "publish-elsewhere",
        r#"git push ../remote.git HEAD:refs/heads/published
git clone -q -b published ../remote.git ../publisher
git -C ../publisher config user.email other@example.com
git -C ../publisher config user.name Publisher
echo advanced > ../publisher/extra
git -C ../publisher add extra
git -C ../publisher commit -qm 'later published work'
git -C ../publisher push -q origin published"#,
    );
    ws.insert_step(
        "push",
        json!({"name":"publish-other-branch","run":"../publish-elsewhere"}),
    );
    let other = ws.race("push", "incoming");
    let out = ws.run(&["--push-policy", "rebase"], false);
    assert!(
        combined_output(&out).contains("published"),
        "{}",
        combined_output(&out)
    );
    assert_eq!(ws.git(&["rev-parse", "HEAD^"]), parent);
    assert_eq!(
        ws.head(),
        git_in(&ws.remote(), &["rev-parse", "published^"]).trim()
    );
    assert_eq!(ws.remote_head(), other);
}

#[test]
fn rebase_still_works_with_unrelated_remote_only_history() {
    let ws = release();
    let other = ws.other_client("unrelated", "unrelated");
    git_in(&other, &["push", "origin", "HEAD:refs/heads/unrelated"]);
    git_in(&other, &["checkout", "-b", "race", "origin/main"]);
    fs::write(other.join("later"), "race").unwrap();
    git_in(&other, &["add", "later"]);
    git_in(&other, &["commit", "-m", "incoming"]);
    ws.git(&[
        "config",
        "remote.origin.fetch",
        "refs/heads/main:refs/remotes/origin/main",
    ]);
    ws.script("advance", "git -C ../other push origin HEAD:main");
    ws.insert_step("push", json!({"name":"advance","run":"../advance"}));
    ws.run(&["--push-policy", "rebase", "--verify-pushed"], true);
    assert_eq!(ws.head(), ws.remote_head());
    assert_eq!(
        ws.git(&["rev-parse", "HEAD^"]),
        git_in(&other, &["rev-parse", "HEAD"]).trim()
    );
}

#[test]
fn a_saved_pipeline_can_rebase_a_linear_sequence_created_by_this_run() {
    let ws = release();
    ws.insert_step(
        "push",
        json!({"name":"more-work","run":"echo more > second.txt"}),
    );
    ws.insert_step("push", json!({"name":"stage-second","run":"git add -A"}));
    ws.insert_step(
        "push",
        json!({"name":"commit-second","command":"git","args":["commit","-m","second commit"]}),
    );
    let other = ws.race("push", "incoming");
    ws.run(&["--push-policy", "rebase", "--verify-pushed"], true);
    assert_eq!(ws.remote_head(), ws.head());
    assert_eq!(ws.remote_commit_count(), 4);
    assert_eq!(ws.git(&["rev-parse", "HEAD^^"]), other);
    assert_eq!(
        ws.git(&["log", "-2", "--format=%s"]),
        "second commit\nchore: release"
    );
    assert_eq!(ws.result()["commit_message"], "second commit");
    assert_eq!(ws.result()["commit_sha"], ws.head());
}

#[test]
fn multiple_push_urls_are_rejected_before_stash_or_commit() {
    let ws = release();
    let before = ws.head();
    ws.git(&[
        "remote",
        "set-url",
        "--add",
        "--push",
        "origin",
        "../remote.git",
    ]);
    ws.git(&[
        "remote",
        "set-url",
        "--add",
        "--push",
        "origin",
        "../second.git",
    ]);
    let out = ws.run(&[], false);
    assert!(combined_output(&out).contains("one push URL"));
    assert_eq!(ws.head(), before);
    assert_eq!(ws.git(&["status", "--porcelain"]), " M base.txt");
    assert!(!ws.root.path().join("ai-ran").exists());
    assert!(ws.result()["steps"].as_array().unwrap().is_empty());
    assert!(!ws.repo().join(".git/auto-push-resume.json").exists());
}

#[test]
fn expected_base_and_verification_fetches_retry_transient_errors() {
    let ws = release();
    let base = ws.head();
    ws.hook(false, "post-commit", "touch ../committed");
    let out = ws
        .with_git_wrapper(
            r#"if [ "$1" = fetch ]; then
  if [ -f ../pushed ]; then phase=verify
  elif [ -f ../committed ]; then phase=prepush
  else phase=base
  fi
  echo "$phase" >> ../fetch-log
  if [ ! -e "../failed-$phase" ]; then
    touch "../failed-$phase"
    echo 'fatal: connection reset by peer' >&2
    exit 128
  fi
fi
if [ "$1" = push ]; then echo one >> ../pushed; fi"#,
        )
        .args(["--expected-base", &base, "--verify-pushed", "--result-file"])
        .arg(ws.result_path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", combined_output(&out));
    let log = fs::read_to_string(ws.root.path().join("fetch-log")).unwrap();
    assert!(
        log.starts_with("base\nbase\n") && log.ends_with("prepush\nprepush\nverify\nverify\n"),
        "{log}"
    );
    assert_eq!(
        fs::read_to_string(ws.root.path().join("pushed")).unwrap(),
        "one\n"
    );
    assert_eq!(ws.result()["verification"], "exact");
    assert_eq!(ws.head(), ws.remote_head());
}

#[test]
fn verification_fetches_are_bounded_and_do_not_retry_auth_or_repeat_the_push() {
    for (message, count) in [
        ("Authentication failed", 1),
        ("connection reset by peer", 3),
    ] {
        let ws = release();
        let out = ws
            .with_git_wrapper(&format!(
                r#"
if [ "$1" = push ]; then echo push >> ../sent; fi
if [ "$1" = fetch ] && [ -f ../sent ]; then
  echo fetch >> ../fetches
  echo 'fatal: {message} https://u:PRIVATE@host/path' >&2
  exit 128
fi"#
            ))
            .args(["--verify-pushed", "--result-file"])
            .arg(ws.result_path())
            .output()
            .unwrap();
        let text = combined_output(&out);
        assert!(!out.status.success() && !text.contains("PRIVATE"), "{text}");
        assert_eq!(ws.result()["error_code"], "verification_failed");
        assert_eq!(
            fs::read_to_string(ws.root.path().join("sent")).unwrap(),
            "push\n"
        );
        assert_eq!(
            fs::read_to_string(ws.root.path().join("fetches"))
                .unwrap()
                .lines()
                .count(),
            count
        );
        assert_eq!(ws.head(), ws.remote_head());
        ws.run(&["--resume"], true);
        assert_eq!(ws.remote_commit_count(), 2);
    }
}
