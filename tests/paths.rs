mod common;
use common::*;
use serde_json::json;
use std::fs;

fn workspace() -> PipelineWorkspace {
    let ws = PipelineWorkspace::new();
    ws.write_default_pipeline_config("echo 'chore: bump'");
    ws
}

#[test]
fn partial_commit_keeps_unrelated_index_and_worktree_and_excludes_them_from_ai() {
    let ws = workspace();
    ws.write("base.txt", "unrelated staged");
    ws.git(&["add", "base.txt"]);
    ws.write("base.txt", "unrelated unstaged");
    ws.write("unstaged", "untracked data");
    ws.write("package.json", "version 2");
    let index = ws.git(&["ls-files", "--stage", "--", "base.txt"]);
    ws.write_default_pipeline_config("printf %s '{{ diff }}' > ../seen; echo release");
    ws.run(&["--path", "package.json"], true);
    assert_eq!(
        ws.git(&["diff", "--name-only", "HEAD^", "HEAD"]),
        "package.json"
    );
    assert_eq!(ws.git(&["ls-files", "--stage", "--", "base.txt"]), index);
    assert_eq!(ws.git(&["show", ":base.txt"]), "unrelated staged");
    assert_eq!(
        fs::read_to_string(ws.repo().join("base.txt")).unwrap(),
        "unrelated unstaged"
    );
    assert_eq!(
        fs::read_to_string(ws.repo().join("unstaged")).unwrap(),
        "untracked data"
    );
    let seen = fs::read_to_string(ws.root.path().join("seen")).unwrap();
    assert!(
        seen.contains("version 2") && !seen.contains("unrelated"),
        "{seen}"
    );
    assert_eq!(ws.remote_head(), ws.head());
}

#[test]
fn restricted_commit_supports_dash_space_and_deletion_even_if_already_staged() {
    for staged in [false, true] {
        let ws = workspace();
        ws.write("-version", "new");
        ws.write("two words.txt", "more");
        ws.write("other", "untouched");
        fs::remove_file(ws.repo().join("base.txt")).unwrap();
        if staged {
            ws.git(&["add", "-A", "--", "base.txt"]);
        }
        ws.run(
            &[
                "--path",
                "-version",
                "--path",
                "two words.txt",
                "--path",
                "base.txt",
            ],
            true,
        );
        assert_eq!(
            ws.git(&["ls-tree", "-r", "--name-only", "HEAD"]),
            "-version\ntwo words.txt"
        );
        assert_eq!(ws.git(&["status", "--porcelain"]), "?? other");
    }
}

#[test]
fn include_exclude_honors_patterns_and_preserves_unrelated_staged_deletion() {
    let ws = workspace();
    let mut config = ws.config();
    config["include"] = json!(["*.json"]);
    config["exclude"] = json!(["external*.json"]);
    ws.write_config(&config);
    ws.write("version.json", "update");
    ws.write("external.json", "excluded");
    ws.write("note.txt", "note");
    ws.git(&["rm", "base.txt"]);
    ws.run(&[], true);
    assert_eq!(
        ws.git(&["diff", "--name-only", "HEAD^", "HEAD"]),
        "version.json"
    );
    assert_eq!(ws.git(&["diff", "--cached", "--name-only"]), "base.txt");
    assert!(!ws.repo().join("base.txt").exists());
    assert_eq!(ws.git(&["show", "HEAD:base.txt"]), "base");
}

#[test]
fn upstream_change_to_unrelated_dirty_file_stops_pull_safely() {
    let ws = workspace();
    let other = ws.other_client("base.txt", "new upstream version");
    git_in(&other, &["push", "origin", "main"]);
    let before = ws.head();
    ws.write("base.txt", "staged data");
    ws.git(&["add", "base.txt"]);
    ws.write("base.txt", "unstaged data");
    ws.write("package.json", "v1");
    ws.run(&["--path", "package.json"], false);
    assert_eq!(ws.result()["failed_step"], "pull");
    assert_eq!(ws.head(), before);
    assert_eq!(ws.git(&["show", ":base.txt"]), "staged data");
    assert_eq!(
        fs::read_to_string(ws.repo().join("base.txt")).unwrap(),
        "unstaged data"
    );
    assert_eq!(
        fs::read_to_string(ws.repo().join("package.json")).unwrap(),
        "v1"
    );
    assert!(ws.git(&["stash", "list"]).is_empty());
}

#[test]
fn new_secret_is_never_staged_or_sent_to_ai_and_examples_are_allowed() {
    let ws = workspace();
    ws.write_default_pipeline_config("touch ../ai; echo message");
    ws.write(".env", "token=MATTER_MUST_NOT_APPEAR");
    ws.write("ordinary.txt", "normal");
    let head = ws.head();
    let out = ws.run(&[], false);
    let text = combined_output(&out);
    assert!(text.contains(".env"), "{text}");
    assert!(!text.contains("MATTER_MUST_NOT_APPEAR"));
    assert!(!ws.result().to_string().contains("MATTER_MUST_NOT_APPEAR"));
    assert!(!ws.root.path().join("ai").exists());
    assert_eq!(ws.head(), head);
    assert!(ws.git(&["diff", "--cached", "--name-only"]).is_empty());
    ws.write(".env.example", "TOKEN=");
    ws.run(&["--exclude", ".env"], true);
    assert_eq!(
        ws.git(&["diff", "--name-only", "HEAD^", "HEAD"]),
        ".env.example\nordinary.txt"
    );
}

#[test]
fn pre_staged_key_also_blocks_commit_and_failure_does_not_unstage_it() {
    let ws = workspace();
    ws.write("private.key", "sensitive key contents");
    ws.git(&["add", "private.key"]);
    let out = ws.run(&["-m", "local"], false);
    assert_eq!(ws.git(&["diff", "--cached", "--name-only"]), "private.key");
    assert!(!combined_output(&out).contains("sensitive key contents"));
    assert_eq!(ws.remote_commit_count(), 1);
}

#[test]
fn already_tracked_environment_file_can_be_updated() {
    let ws = workspace();
    ws.write(".env", "old");
    ws.git(&["add", ".env"]);
    ws.git(&["commit", "-m", "tracked fixture"]);
    ws.git(&["push"]);
    ws.write(".env", "edited");
    ws.run(&["-m", "existing file"], true);
    assert_eq!(ws.git(&["show", "HEAD:.env"]), "edited");
}

#[test]
fn no_changes_can_push_existing_commits_without_an_empty_commit_or_ai() {
    let ws = workspace();
    ws.write("already", "local work");
    ws.git(&["add", "already"]);
    ws.git(&["commit", "-m", "existing local work"]);
    let before = ws.head();
    ws.write_default_pipeline_config("touch ../unwanted; exit 1");
    ws.write("base.txt", "unrelated");
    ws.git(&["add", "base.txt"]);
    ws.run(
        &[
            "--path",
            "package.json",
            "--allow-no-changes",
            "--verify-pushed",
        ],
        true,
    );
    assert_eq!(ws.result()["status"], "no_changes");
    assert_eq!(ws.result()["commit_created"], false);
    assert_eq!(ws.result()["remote_contains"], true);
    assert_eq!(ws.head(), before);
    assert_eq!(ws.remote_head(), before);
    assert_eq!(ws.git(&["diff", "--cached", "--name-only"]), "base.txt");
    assert!(!ws.root.path().join("unwanted").exists());
    ws.run(&["--path", "package.json", "-m", "require bump"], false);
    assert_eq!(ws.head(), before);
}

#[test]
fn rejects_custom_stage_and_commit_before_any_step_or_index_mutation() {
    for (name, custom) in [
        ("stage", "git add -A && touch ../side-effect"),
        ("commit", "./custom-commit"),
    ] {
        let ws = workspace();
        ws.write("base.txt", "dirty");
        let mut config = ws.config();
        let steps = config["pipeline"].as_array_mut().unwrap();
        let step = steps.iter_mut().find(|step| step["name"] == name).unwrap();
        step["run"] = json!(custom);
        steps.insert(0, json!({"name":"before","run":"touch ../unexpected"}));
        ws.write_config(&config);
        let index = fs::read(ws.repo().join(".git/index")).unwrap();
        let before = ws.head();
        let out = ws.run(&["--path", "base.txt"], false);
        assert!(combined_output(&out).contains("path restrictions"));
        assert_eq!(ws.head(), before);
        assert_eq!(fs::read(ws.repo().join(".git/index")).unwrap(), index);
        assert!(!ws.root.path().join("unexpected").exists());
        assert!(!ws.root.path().join("side-effect").exists());
    }
}

#[test]
fn unchanged_markers_are_allowed_and_new_staged_markers_are_blocked() {
    let ws = workspace();
    ws.write(
        "historic.txt",
        "<<<<<<< legacy\nsame\n=======\nother\n>>>>>>> old\n",
    );
    ws.git(&["add", "historic.txt"]);
    ws.git(&["commit", "-m", "historical markers"]);
    ws.git(&["push"]);
    ws.write(
        "historic.txt",
        "<<<<<<< legacy\nsame\n=======\nother\n>>>>>>> old\nnew line\n",
    );
    ws.run(&["-m", "only appending a line"], true);
    let before = ws.head();
    ws.write(
        "added.txt",
        "<<<<<<< new\nours\n=======\ntheirs\n>>>>>>> upstream\n",
    );
    ws.git(&["add", "added.txt"]);
    let out = ws.run(&["-m", "must fail"], false);
    assert!(combined_output(&out).contains("conflict marker"));
    assert_eq!(ws.head(), before);
    assert_eq!(ws.remote_head(), before);
}

#[test]
fn refuses_commit_when_selected_worktree_changed_during_generation() {
    let ws = workspace();
    ws.write("base.txt", "version 2");
    ws.write_default_pipeline_config("echo unexpected > base.txt; echo 'chore: bump'");
    ws.run(&["--path", "base.txt"], false);
    assert_eq!(ws.result()["failed_step"], "commit");
    assert_eq!(ws.git(&["show", ":base.txt"]), "version 2");
    assert_eq!(ws.remote_commit_count(), 1);
}

#[test]
fn prior_result_inside_worktree_is_excluded_from_staging_and_generation() {
    let ws = workspace();
    ws.write("result.json", "previous run metadata");
    ws.write("base.txt", "v2");
    ws.write_default_pipeline_config("printf %s '{{ diff }}' > ../seen; echo message");
    let out = ws.run_auto_push(&["--result-file", "result.json"]);
    assert!(out.status.success(), "{}", combined_output(&out));
    assert_eq!(
        ws.git(&["diff", "--name-only", "HEAD^", "HEAD"]),
        "base.txt"
    );
    assert!(
        !fs::read_to_string(ws.root.path().join("seen"))
            .unwrap()
            .contains("previous run metadata")
    );
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(ws.repo().join("result.json")).unwrap()).unwrap();
    assert_eq!(report["commit_sha"], ws.head());
}

#[test]
fn restricted_first_run_preserves_dirty_gitignore_and_noop_is_really_empty() {
    for restricted in [false, true] {
        let ws = PipelineWorkspace::new();
        let before = ws.head();
        if restricted {
            ws.write(".gitignore", "local only\n");
            ws.write("version", "new");
            ws.run(&["--path", "version", "-m", "bump"], true);
            assert_eq!(
                fs::read_to_string(ws.repo().join(".gitignore")).unwrap(),
                "local only\n"
            );
            assert_eq!(ws.git(&["diff", "--name-only", "HEAD^", "HEAD"]), "version");
        } else {
            ws.run(&["--allow-no-changes", "-m", "no changes"], true);
            assert_eq!(ws.result()["status"], "no_changes");
            assert_eq!(ws.remote_head(), before);
            assert_eq!(ws.head(), before);
        }
    }
}

#[test]
fn custom_pull_failure_preserves_existing_unrelated_state_in_restricted_mode() {
    let ws = workspace();
    ws.write("base.txt", "staged");
    ws.git(&["add", "base.txt"]);
    ws.write("base.txt", "worktree");
    ws.write("version", "next");
    let mut config = ws.config();
    config["pipeline"][1]["run"] = json!("exit 19");
    ws.write_config(&config);
    ws.run(&["--path", "version", "-m", "bump"], false);
    assert_eq!(ws.git(&["show", ":base.txt"]), "staged");
    assert_eq!(
        fs::read_to_string(ws.repo().join("base.txt")).unwrap(),
        "worktree"
    );
    assert_eq!(
        fs::read_to_string(ws.repo().join("version")).unwrap(),
        "next"
    );
}

#[test]
fn restricted_real_fast_forward_preserves_unrelated_index_and_worktree() {
    let ws = workspace();
    let other = ws.other_client("remote.txt", "upstream change");
    git_in(&other, &["push"]);
    let tip = ws.remote_head();
    ws.git(&["config", "pull.rebase", "true"]);
    ws.git(&["config", "rebase.autoStash", "true"]);
    ws.write("base.txt", "staged");
    ws.git(&["add", "base.txt"]);
    ws.write("base.txt", "unstaged");
    ws.write("version", "2");
    ws.run(&["--path", "version", "--verify-pushed"], true);
    assert_eq!(ws.git(&["rev-parse", "HEAD^"]), tip);
    assert_eq!(ws.git(&["show", "HEAD:remote.txt"]), "upstream change");
    assert_eq!(ws.git(&["show", "HEAD:base.txt"]), "base");
    assert_eq!(ws.git(&["show", ":base.txt"]), "staged");
    assert_eq!(
        fs::read_to_string(ws.repo().join("base.txt")).unwrap(),
        "unstaged"
    );
    assert_eq!(ws.git(&["diff", "--name-only", "HEAD^", "HEAD"]), "version");
    assert!(ws.git(&["stash", "list"]).is_empty());
    assert_eq!(ws.head(), ws.remote_head());
}

#[test]
fn auth_sources_and_markdown_heading_are_valid_but_credentials_need_explicit_opt_in() {
    let ws = workspace();
    for name in [
        "auth.test.ts",
        "auth.recordPin.test.ts",
        "auth.service.ts",
        "auth.vue",
        "auth.module.css",
        "auth.md",
        "credentials.test.rb",
    ] {
        ws.write(name, "Install\n=======\n");
    }
    ws.run(&["-m", "sources"], true);
    assert_eq!(
        ws.git(&["diff", "--name-only", "HEAD^", "HEAD"])
            .lines()
            .count(),
        7
    );
    ws.write("auth.toml", "dummy fixture");
    ws.write("test.p8", "dummy fixture");
    let before = ws.head();
    let out = ws.run(&["-m", "protected"], false);
    assert_eq!(ws.head(), before);
    assert!(combined_output(&out).contains("--allow-sensitive"));
    ws.run(&["--allow-sensitive", "-m", "test credentials"], true);
    assert_eq!(ws.git(&["show", "HEAD:auth.toml"]), "dummy fixture");
    assert_eq!(ws.git(&["show", "HEAD:test.p8"]), "dummy fixture");
}
