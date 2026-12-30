mod common;
use common::*;
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

fn wait_for(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "child did not reach {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn clean_tracked_tree_never_consumes_preexisting_user_or_auto_push_stashes() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("echo 'release'");
    for msg in ["old manual work", "auto-push auto-stash"] {
        ws.write("base.txt", msg);
        ws.git(&["stash", "push", "-m", msg]);
    }
    let before = ws.git(&["stash", "list", "--format=%H %gs"]);
    let oid = ws.git(&["rev-parse", "refs/stash"]);
    ws.write("new.txt", "new file");
    let out = ws.run(&[], true);
    assert!(combined_output(&out).contains(&oid));
    assert_eq!(ws.git(&["stash", "list", "--format=%H %gs"]), before);
    assert_eq!(ws.git(&["show", "HEAD:base.txt"]), "base");
    assert_eq!(ws.remote_commit_count(), 2);
}

#[test]
fn injecting_pull_failure_restores_staged_and_unstaged_changes_exactly() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("touch ../generated");
    let mut config = ws.config();
    config["pipeline"][1]["run"] =
        json!("test -z \"$(git status --porcelain)\" && touch ../saw-clean && exit 37");
    ws.write_config(&config);
    ws.write("base.txt", "staged");
    ws.git(&["add", "base.txt"]);
    ws.write("base.txt", "unstaged");
    let head = ws.head();
    ws.run(&[], false);
    assert!(ws.root.path().join("saw-clean").exists());
    assert!(!ws.root.path().join("generated").exists());
    assert_eq!(ws.head(), head);
    assert_eq!(ws.remote_head(), head);
    assert_eq!(ws.git(&["show", ":base.txt"]), "staged");
    assert_eq!(
        fs::read_to_string(ws.repo().join("base.txt")).unwrap(),
        "unstaged"
    );
    assert_eq!(ws.result()["failed_step"], "pull");
    assert!(ws.result()["retained_stash_oid"].is_null());
    assert!(ws.git(&["stash", "list"]).is_empty());
}

#[test]
fn apply_conflict_keeps_own_stash_and_never_stages_commits_or_pushes() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("touch ../generated");
    let other = ws.other_client("base.txt", "remote version\n");
    git_in(&other, &["push"]);
    let tip = ws.remote_head();
    ws.write("base.txt", "local version\n");
    let original_config = fs::read(ws.repo().join(".auto-push.json")).unwrap();
    let out = ws.run(&[], false);
    let oid = ws.git(&["rev-parse", "refs/stash"]);
    assert_eq!(ws.result()["retained_stash_oid"], oid);
    assert_eq!(ws.result()["failed_step"], "unstash");
    assert!(combined_output(&out).contains(&format!("git stash apply --index {oid}")));
    assert_eq!(
        ws.git(&["show", &format!("{oid}:base.txt")]),
        "local version"
    );
    assert!(!ws.git(&["ls-files", "-u"]).is_empty());
    assert_eq!(ws.head(), tip);
    assert_eq!(ws.remote_head(), tip);
    assert!(!ws.root.path().join("generated").exists());
    assert_eq!(
        original_config,
        fs::read(ws.repo().join(".auto-push.json")).unwrap()
    );
}

#[test]
fn new_foreign_stash_created_during_pull_is_never_applied_or_dropped() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("echo release");
    ws.write("base.txt", "my edits");
    let mut config = ws.config();
    config["pipeline"][1]["run"] = json!(
        "echo foreign > base.txt && git stash push -m foreign && git rev-parse refs/stash > ../foreign"
    );
    ws.write_config(&config);
    ws.run(&[], true);
    assert_eq!(ws.git(&["show", "HEAD:base.txt"]), "my edits");
    assert_eq!(
        ws.git(&["stash", "list", "--format=%H"]),
        fs::read_to_string(ws.root.path().join("foreign"))
            .unwrap()
            .trim()
    );
    assert_eq!(ws.git(&["show", "refs/stash:base.txt"]), "foreign");
}

#[test]
fn unsafe_pull_failure_leaves_named_recovery_without_touching_other_stash() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("exit 99");
    ws.write("base.txt", "previous");
    ws.git(&["stash", "push", "-m", "prior"]);
    let previous = ws.git(&["rev-parse", "refs/stash"]);
    ws.write("base.txt", "required local changes");
    let mut config = ws.config();
    config["pipeline"][1]["run"] = json!("git rev-parse HEAD > .git/MERGE_HEAD; exit 42");
    ws.write_config(&config);
    let out = ws.run(&[], false);
    let oid = ws.git(&["rev-parse", "refs/stash"]);
    assert_ne!(oid, previous);
    assert_eq!(ws.result()["retained_stash_oid"], oid);
    assert!(combined_output(&out).contains(&oid));
    assert_eq!(
        ws.git(&["show", "refs/stash:base.txt"]),
        "required local changes"
    );
    assert_eq!(ws.git(&["rev-parse", "stash@{1}"]), previous);
}

#[test]
fn unmerged_index_from_a_custom_step_blocks_before_stage() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("echo release");
    ws.insert_step("stage",json!({"name":"conflict","run":"blob=$(git rev-parse HEAD:base.txt); printf '0 0000000000000000000000000000000000000000\\tbase.txt\\n100644 %s 2\\tbase.txt\\n100644 %s 3\\tbase.txt\\n' \"$blob\" \"$blob\" | git update-index --index-info"}));
    let head = ws.head();
    ws.run(&[], false);
    assert_eq!(ws.result()["failed_step"], "stage");
    assert!(!ws.git(&["ls-files", "-u"]).is_empty());
    assert_eq!(ws.head(), head);
    assert_eq!(ws.remote_commit_count(), 1);
}

#[test]
fn interrupt_during_pull_restores_changes_and_writes_result() {
    for signal in ["-INT", "-TERM"] {
        let ws = PipelineWorkspace::new();
        ws.write_default_pipeline_config("echo release");
        let mut config = ws.config();
        config["pipeline"][1]["run"] = json!("touch ../pulling; sleep 45");
        ws.write_config(&config);
        ws.write("base.txt", "keep me");
        let child = ws
            .command()
            .arg("--result-file")
            .arg(ws.result_path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for(&ws.root.path().join("pulling"));
        assert!(
            isolated("kill")
                .args([signal, &child.id().to_string()])
                .output()
                .unwrap()
                .status
                .success()
        );
        let start = Instant::now();
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success(), "{}", combined_output(&output));
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(ws.result()["error_code"], "interrupted");
        assert_eq!(
            fs::read_to_string(ws.repo().join("base.txt")).unwrap(),
            "keep me"
        );
        assert!(ws.git(&["stash", "list"]).is_empty());
        assert_eq!(ws.remote_commit_count(), 1);
    }
}

#[test]
fn lock_is_nonblocking_common_to_worktrees_and_released_on_process_death() {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("../blocking-ai");
    ws.script("blocking-ai", "touch ../running; while [ ! -f ../leave ]; do sleep 0.05; done; touch ../left; echo release");
    ws.git(&[
        "worktree",
        "add",
        "-b",
        "linked",
        "../linked",
        "origin/main",
    ]);
    let linked = ws.root.path().join("linked");
    fs::copy(
        ws.repo().join(".auto-push.json"),
        linked.join(".auto-push.json"),
    )
    .unwrap();
    ws.write("base.txt", "only once");
    let mut first = ws
        .command()
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&ws.root.path().join("running"));
    let before = fs::read(ws.repo().join(".git/index")).unwrap();
    let start = Instant::now();
    let out = ws.run(&["-m", "second"], false);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(ws.result()["error_code"], "locked");
    assert!(combined_output(&out).contains(&first.id().to_string()));
    assert_eq!(fs::read(ws.repo().join(".git/index")).unwrap(), before);
    let other = ws
        .command()
        .current_dir(&linked)
        .args(["-m", "linked"])
        .output()
        .unwrap();
    assert!(
        !other.status.success() && combined_output(&other).contains("locked"),
        "{}",
        combined_output(&other)
    );
    for mode in ["--doctor", "--dry-run", "--show-config"] {
        let out = ws.run_auto_push(&[mode]);
        assert!(out.status.success(), "{}", combined_output(&out));
    }
    assert_eq!(ws.remote_commit_count(), 1);
    first.kill().unwrap();
    first.wait().unwrap();
    // The AI child is still alive. It must not inherit the parent's lock.
    let subsequent = ws.run_auto_push(&["-m", "after death"]);
    fs::write(ws.root.path().join("leave"), "").unwrap();
    wait_for(&ws.root.path().join("left"));
    assert!(
        subsequent.status.success(),
        "{}",
        combined_output(&subsequent)
    );
    assert_eq!(ws.remote_commit_count(), 2);
    assert_eq!(ws.last_remote_message().trim(), "after death");
}
