mod common;
use common::*;
use serde_json::json;

fn ai_repo(body: &str) -> PipelineWorkspace {
    let ws = PipelineWorkspace::new();
    ws.script("fake-ai", body);
    ws.write("base.txt", "staged diff must remain private");
    ws.write_default_pipeline_config("../fake-ai '{{ diff }}'");
    ws
}

#[test]
fn fallback_handles_failures_in_a_saved_pipeline() {
    for body in [
        "echo \"You've hit your weekly limit · resets 3pm (America/Winnipeg)\"",
        "printf '  '",
        "echo 'rate limit exceeded'; exit 1",
        "echo 'failed' >&2; exit 17",
        "exec ./non-existent-ai",
    ] {
        let ws = ai_repo(body);
        let out = ws.run(
            &[
                "--fallback-message",
                "chore(release): v{{ release_version }}",
                "--var",
                "release_version=1.0.458",
            ],
            true,
        );
        assert!(combined_output(&out).to_lowercase().contains("fallback"));
        assert_eq!(
            ws.last_remote_message().trim_end(),
            "chore(release): v1.0.458"
        );
        assert_eq!(ws.remote_commit_count(), 2);
        assert_eq!(ws.result()["fallback_used"], true);
        assert!(ws.result()["fallback_reason"].is_string());
    }
}

#[test]
fn missing_argv_ai_and_configured_fallback() {
    let ws = ai_repo("exit 1");
    ws.write_config(&json!({
        "generate":{"provider":{"command":"missing-auto-push-ai-test","args":["{{ diff }}"]},
                    "fallback_message":"chore: offline"}
    }));
    ws.run(&[], true);
    assert_eq!(ws.last_remote_message().trim_end(), "chore: offline");
    assert_eq!(ws.remote_commit_count(), 2);
}

#[test]
fn failure_never_logs_prompt_or_diff_or_commits() {
    let ws = ai_repo(
        "echo \"$1\"; echo \"$1\" >&2; echo 'https://user:secret123@host/repo' >&2; exit 13",
    );
    let before = ws.head();
    let out = ws.run(&[], false);
    let text = combined_output(&out);
    assert!(!text.contains("staged diff must remain private"), "{text}");
    assert!(!text.contains("secret123"), "{text}");
    assert!(text.contains("fake-ai") && text.contains("13"), "{text}");
    assert_eq!(ws.head(), before);
    assert_eq!(ws.remote_commit_count(), 1);
    assert_eq!(ws.result()["failed_step"], "generate");
}

#[test]
fn successful_ai_is_unchanged_and_has_step_timings() {
    let ws = ai_repo("printf 'feat: working AI\\n\\nbody\\n'");
    ws.run(&["--fallback-message", "unused", "--verify-pushed"], true);
    assert_eq!(
        ws.last_remote_message().trim_end(),
        "feat: working AI\n\nbody"
    );
    let report = ws.result();
    assert_eq!(report["fallback_used"], false);
    for name in ["generate", "push"] {
        assert!(
            report["steps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == name
                    && s["duration_ms"].is_number()
                    && s["status"] == "success")
        );
    }
}

#[test]
fn templates_and_manual_messages_skip_ai_and_are_not_shell_code() {
    for manual in [false, true] {
        let ws = ai_repo("touch ../started; exit 2");
        let mut args = vec![
            "--message-template",
            "release: {{ release_version }}",
            "--var",
            "release_version=it's $(touch ../bad)",
        ];
        if manual {
            args.extend(["-m", "Manual ' $(touch ../bad)"]);
        }
        ws.run(&args, true);
        assert_eq!(
            ws.last_remote_message().trim_end(),
            if manual {
                "Manual ' $(touch ../bad)"
            } else {
                "release: it's $(touch ../bad)"
            }
        );
        assert!(!ws.root.path().join("started").exists());
        assert!(!ws.root.path().join("bad").exists());
    }
}

#[test]
fn timeout_terminates_ai_and_descendant() {
    let ws = ai_repo("echo $$ > ../parent; sleep 40 & echo $! > ../child; wait");
    std::fs::write(
        ws.home().join(".auto-push.json"),
        r#"{"generate":{"timeout_secs":1}}"#,
    )
    .unwrap();
    let start = std::time::Instant::now();
    ws.run(&["--fallback-message", "chore: timed out"], true);
    assert!(start.elapsed().as_secs() < 15);
    assert_eq!(ws.last_remote_message().trim_end(), "chore: timed out");
    assert_eq!(ws.remote_commit_count(), 2);
    for file in ["parent", "child"] {
        let pid = std::fs::read_to_string(ws.root.path().join(file)).unwrap();
        assert!(
            !isolated("kill")
                .args(["-0", pid.trim()])
                .output()
                .unwrap()
                .status
                .success(),
            "{file} still running"
        );
    }
}

#[test]
fn deterministic_template_uses_current_staged_count_and_earlier_captures() {
    let ws = ai_repo("touch ../should-not-run; exit 1");
    ws.insert_step(
        "generate",
        json!({"name":"version","run":"echo 1.0.2","capture":"release_version"}),
    );
    ws.run(
        &[
            "--message-template",
            "chore: {{ release_version }} ({{ staged_count }} files)",
        ],
        true,
    );
    assert_eq!(
        ws.last_remote_message().trim_end(),
        "chore: 1.0.2 (1 files)"
    );
    assert!(!ws.root.path().join("should-not-run").exists());
}

#[test]
fn no_fallback_rejects_zero_exit_quota_and_empty_output() {
    for body in [
        "echo 'Quota exceeded'",
        "echo 'You have hit your limit'",
        "printf ' '",
    ] {
        let ws = ai_repo(body);
        let sha = ws.head();
        ws.run(&[], false);
        assert_eq!(ws.head(), sha);
        assert_eq!(ws.result()["error_code"], "generation_failed");
        assert_eq!(ws.result()["fallback_used"], false);
    }
}

#[test]
fn missing_default_provider_never_commits_placeholder_text() {
    let ws = PipelineWorkspace::new();
    ws.write("base.txt", "changed");
    let out = ws.command().env("PATH", "/usr/bin:/bin").output().unwrap();
    assert!(!out.status.success(), "{}", combined_output(&out));
    assert_eq!(ws.head(), ws.remote_head());
}

#[test]
fn custom_commit_receives_hostile_template_as_an_argument_not_in_the_shell_script() {
    let ws = ai_repo("exit 9");
    let mut config = ws.config();
    config["pipeline"][5]["run"] = json!(
        "printf %s \"$1\" > ../argv; git commit --signoff -m 'release: {{ commit_message }}'"
    );
    ws.write_config(&config);
    let message = "it's $(touch ../unsafe) \"quoted\" $HOME";
    ws.run(
        &[
            "--message-template",
            "{{ version }}",
            "--var",
            &format!("version={message}"),
        ],
        true,
    );
    assert_eq!(
        std::fs::read_to_string(ws.root.path().join("argv")).unwrap(),
        message
    );
    assert!(
        ws.last_remote_message()
            .starts_with(&format!("release: {message}"))
    );
    assert!(!ws.root.path().join("unsafe").exists());
}

#[test]
fn renamed_custom_argv_generation_times_out_and_uses_fallback() {
    let ws = ai_repo("sleep 30");
    let mut config = ws.config();
    config["pipeline"][4] = json!({"name":"ask-provider","command":"../fake-ai","args":["{{ diff }}"],"capture":"commit_message"});
    config["generate"] = json!({"timeout_secs":1,"fallback_message":"chore: release {{ value }}"});
    ws.write_config(&config);
    let start = std::time::Instant::now();
    ws.run(&["--var", "value=2"], true);
    assert!(start.elapsed() < std::time::Duration::from_secs(15));
    assert_eq!(ws.last_remote_message().trim(), "chore: release 2");
    assert!(
        ws.result()["fallback_reason"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );
    assert_eq!(ws.result()["steps"][4]["status"], "fallback");
}
