//! Saved pipelines from the GWD checkouts. The identical tool/admin and four
//! identical viewer/app files share fixtures. Never run the release scripts.
mod common;
use common::*;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

const DESKTOP: &str = include_str!("fixtures/gwd/tool.json");
const APP: &str = include_str!("fixtures/gwd/appointment_patient_viewer.json");
const STAFF: &str = include_str!("fixtures/gwd/staff-api.json");
const SYNC: &str = include_str!("fixtures/gwd/maxident-sync.json");
const LIBS: [&str; 8] = [
    "hr-components",
    "hr-core",
    "hr-tasks",
    "hr-time-management",
    "quick-start",
    "admin-shared",
    "admin-clock",
    "admin-time-off",
];

fn fixture(content: &str) -> PipelineWorkspace {
    let ws = PipelineWorkspace::new();
    ws.write(".auto-push.json", content);
    ws.script(
        "claude",
        r#"test "$1" = -p
printf '%s\n' "$2" > ../prompt
echo 'Updated the desktop app.'"#,
    );
    for name in ["npm", "cargo"] {
        ws.script(name, r#"echo "$@" >> ../checks"#);
    }
    ws
}

fn with_fakes(ws: &PipelineWorkspace) -> std::process::Command {
    let mut cmd = ws.command();
    cmd.env(
        "PATH",
        format!("{}:/usr/bin:/bin", ws.root.path().display()),
    );
    cmd
}

fn sibling(ws: &PipelineWorkspace, name: &str) -> PathBuf {
    let dir = ws.root.path().join(name);
    let bare = format!("{name}.git");
    git_in(ws.root.path(), &["clone", "--bare", "remote.git", &bare]);
    git_in(ws.root.path(), &["clone", &bare, name]);
    git_in(&dir, &["config", "user.name", "Library"]);
    git_in(&dir, &["config", "user.email", "library@example.com"]);
    dir
}

#[test]
fn plain_hub_rebases_and_admin_merges_before_the_version_commit() {
    for (app, rebase) in [("tool", true), ("admin", false)] {
        let ws = fixture(DESKTOP);
        ws.git(&["config", "pull.rebase", &rebase.to_string()]);
        ws.git(&["config", "push.recurseSubmodules", "on-demand"]);
        ws.write("package.json", r#"{"version":"1.0.0"}"#);
        ws.git(&["add", "package.json"]);
        ws.git(&["commit", "-m", "package"]);
        ws.git(&["push"]);
        let clean = sibling(&ws, "admin-clock");
        let lib_base = git_in(&clean, &["rev-parse", "HEAD"]);
        let other = ws.other_client("incoming", "from upstream");
        ws.write("feature", "local feature");
        ws.git(&["add", "feature"]);
        ws.git(&["commit", "-m", "local work"]);
        let local = ws.head();
        git_in(&other, &["push"]);
        let incoming = ws.remote_head();
        ws.write("package.json", r#"{"version":"1.0.1"}"#);
        // Both build.sh scripts call auto-push with no flags, then check a
        // clean tree, the remote SHA and the version in package.json.
        let out = with_fakes(&ws).output().unwrap();
        assert!(out.status.success(), "{app}: {}", combined_output(&out));
        assert_eq!(ws.remote_head(), ws.head());
        assert_eq!(ws.git(&["status", "--porcelain"]), "");
        assert_eq!(
            ws.git(&["show", "origin/main:package.json"]),
            r#"{"version":"1.0.1"}"#
        );
        assert_eq!(ws.last_remote_message().trim(), "Updated the desktop app.");
        assert!(
            fs::read_to_string(ws.root.path().join("prompt"))
                .unwrap()
                .contains("1.0.1")
        );
        let parents = ws.git(&["show", "-s", "--format=%P", "HEAD^"]);
        assert_eq!(
            parents,
            if rebase {
                incoming
            } else {
                format!("{local} {incoming}")
            }
        );
        assert_eq!(git_in(&clean, &["rev-parse", "HEAD"]), lib_base);
        assert_eq!(git_in(&clean, &["status", "--porcelain"]), "");
        assert_eq!(
            fs::read_to_string(ws.repo().join(".auto-push.json")).unwrap(),
            DESKTOP
        );
    }
}

#[test]
fn gwd_legacy_configs_push_release_branches_only_to_their_upstream() {
    // APP is shared by appointment_patient_viewer, patient_9_grid,
    // slate_viewer and surgical-timeout.
    for (content, checks) in [
        (DESKTOP, ""),
        (APP, ""),
        (include_str!("fixtures/gwd/front.json"), "test\nrun lint\n"),
        (
            include_str!("fixtures/gwd/rust-socket.json"),
            "test\nclippy -- -D warnings\nfmt -- --check\n",
        ),
        (SYNC, "test\nrun lint\n"),
    ] {
        let ws = fixture(content);
        ws.checkout_release_branch("rel-42");
        ws.write("base.txt", "bumped");
        let out = with_fakes(&ws).output().unwrap();
        assert!(out.status.success(), "{}", combined_output(&out));
        assert_eq!(ws.remote_branches(), ["main"]);
        assert_eq!(ws.remote_head(), ws.head());
        assert_eq!(
            fs::read_to_string(ws.root.path().join("checks")).unwrap_or_default(),
            checks
        );
        let text = combined_output(&out);
        assert!(
            text.contains("on_error") && text.contains("built-in"),
            "{text}"
        );
    }
}

#[test]
fn staff_api_runs_its_saved_retry_and_verifies_the_recovered_head() {
    for rebase in ["false", "true"] {
        let ws = fixture(STAFF);
        ws.git(&["config", "pull.rebase", rebase]);
        let remote = ws.race("push", "other-client.txt");
        ws.write("base.txt", "bump");
        let out = with_fakes(&ws)
            .args(["--verify-pushed", "--result-file"])
            .arg(ws.result_path())
            .output()
            .unwrap();
        let text = combined_output(&out);
        assert!(
            out.status.success() && text.contains("Running on_error") && text.contains("rejected"),
            "{text}"
        );
        assert_eq!(ws.result()["verification"], "exact");
        assert_eq!(ws.result()["commit_sha"], ws.head());
        assert_eq!(ws.remote_head(), ws.head());
        assert!(
            ws.git(&["show", "-s", "--format=%P", "HEAD"])
                .contains(&remote)
        );
    }
}

#[test]
fn maxident_retry_upgrade_explains_the_policy_before_a_race() {
    let ws = fixture(SYNC);
    let tip = ws.race("push", "other-client.txt");
    ws.write("base.txt", "release");
    let out = with_fakes(&ws).output().unwrap();
    let text = combined_output(&out);
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("on_error")
            && text.contains("pull")
            && text.contains("built-in")
            && text.contains("fail"),
        "{text}"
    );
    assert_eq!(ws.remote_head(), tip);
    assert_ne!(ws.head(), tip);
    assert_eq!(ws.git(&["show", "HEAD:base.txt"]), "release");
}

#[test]
fn older_sibling_pipeline_and_script_publish_all_eight_without_replacing_the_app_push() {
    for mode in ["plain", "policy", "base"] {
        let ws = fixture(DESKTOP);
        let base = ws.head();
        let mut commands = Vec::new();
        for name in LIBS {
            let dir = sibling(&ws, name);
            fs::write(dir.join("version"), name).unwrap();
            commands.push(format!(
                "cd ../{name} && git add -A && git commit -m 'publish {name}' && git push"
            ));
        }
        // Include an inline pipeline step and an opaque external script. The
        // latter changes its own cwd from one sibling checkout to the next.
        ws.script("publish-libraries", &commands[1..].join("\n"));
        ws.insert_step("stage", json!({"name":"first-lib","run":commands[0]}));
        ws.insert_step(
            "stage",
            json!({"name":"other-libs","run":"../publish-libraries"}),
        );
        ws.write("base.txt", "app");
        let mut cmd = with_fakes(&ws);
        match mode {
            "policy" => {
                cmd.args(["--push-policy", "fail"]);
            }
            "base" => {
                cmd.args(["--expected-base", &base]);
            }
            _ => {}
        }
        let out = cmd
            .args(["--verify-pushed", "--result-file"])
            .arg(ws.result_path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{mode}: {}", combined_output(&out));
        for name in LIBS {
            let remote = ws.root.path().join(format!("{name}.git"));
            assert_eq!(git_in(&remote, &["show", "main:version"]), name);
            assert_eq!(
                git_in(&remote, &["rev-parse", "main"]),
                git_in(&ws.root.path().join(name), &["rev-parse", "HEAD"])
            );
        }
        assert_eq!(ws.remote_head(), ws.head());
        assert_eq!(ws.remote_commit_count(), 2);
        assert_eq!(ws.result()["commit_sha"], ws.head());
        assert_eq!(ws.result()["verification"], "exact");
    }
}

#[test]
fn sibling_rejection_after_main_push_is_not_recovered_by_the_app_sha() {
    for args in [vec![], vec!["--push-policy", "fail"]] {
        let ws = fixture(DESKTOP);
        let lib = sibling(&ws, "lib");
        fs::write(lib.join("version"), "lib").unwrap();
        ws.script(
            "lib.git/hooks/pre-receive",
            "echo sibling-refused >&2; exit 1",
        );
        let mut config: Value = ws.config();
        config["pipeline"].as_array_mut().unwrap().push(json!({
            "name":"publish-lib","run":"cd ../lib && git add -A && git commit -m lib && git push origin main"
        }));
        ws.write_config(&config);
        ws.write("base.txt", "app");
        let out = with_fakes(&ws)
            .args(args)
            .arg("--result-file")
            .arg(ws.result_path())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{}", combined_output(&out));
        assert!(combined_output(&out).contains("sibling-refused"));
        assert_eq!(ws.result()["failed_step"], "publish-lib");
        assert_eq!(ws.result()["push_status"], "pushed");
        assert_eq!(ws.remote_head(), ws.head());
        assert!(!ws.repo().join(".git/auto-push-resume.json").exists());
    }
}
