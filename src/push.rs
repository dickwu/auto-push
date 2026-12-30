//! Push policy and proof against the actual push destination. A stale
//! remote-tracking ref is never evidence of delivery.
use crate::config::PushPolicy;
use crate::git::{self, Upstream};
use crate::report::Report;
use crate::{process, sanitize};
use anyhow::{Context, Result, bail};
use std::process::{Command, Output};
use std::time::Duration;

const ATTEMPTS: usize = 3;

fn git_output(args: &[&str]) -> Result<Output> {
    process::run(
        Command::new("git").args(args).env("LC_ALL", "C"),
        None,
        false,
    )
}

pub fn resolve_base(value: &str) -> Result<String> {
    if !(4..=64).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("expected-base must be a commit SHA");
    }
    git::run_git(&["rev-parse", "--verify", &format!("{value}^{{commit}}")])
        .context("expected-base does not identify a local commit")
}

fn ancestor(older: &str, newer: &str) -> Result<bool> {
    let out = git_output(&["merge-base", "--is-ancestor", older, newer])?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("git merge-base could not verify commit ancestry"),
    }
}

/// Fetch by remote name normally. If pushurl differs, inspect that endpoint
/// instead. Keep credentials out of diagnostics and recovery records.
fn destination(target: &Upstream) -> Result<String> {
    let urls = git::run_git(&["remote", "get-url", "--push", "--all", &target.remote])?;
    if urls.lines().count() != 1 {
        bail!("expected one push URL for the upstream");
    }
    if urls == git::remote_url(&target.remote) {
        Ok(target.remote.clone())
    } else {
        Ok(urls)
    }
}

pub fn validate_destination(target: &Upstream) -> Result<()> {
    destination(target).map(|_| ())
}

fn retry_network(attempt: usize, cause: &str, operation: &str) -> bool {
    if cause != "network_error" || attempt >= ATTEMPTS {
        return false;
    }
    eprintln!("[push] git {operation}: transient network failure; retrying");
    std::thread::sleep(Duration::from_millis(200 * attempt as u64));
    true
}

fn fetch_tip(target: &Upstream) -> Result<Option<String>> {
    let dest = destination(target)?;
    let reference = format!("refs/heads/{}", target.branch);
    for attempt in 1..=ATTEMPTS {
        let out = git_output(&[
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--",
            &dest,
            &reference,
        ])?;
        if out.status.success() {
            return git::run_git(&["rev-parse", "--verify", "FETCH_HEAD^{commit}"]).map(Some);
        }
        let reason = String::from_utf8_lossy(&out.stderr);
        if reason.contains("couldn't find remote ref") {
            return Ok(None);
        }
        sanitize::print_failure(&out);
        let cause = classify(&reason);
        if !retry_network(attempt, cause, "fetch") {
            bail!("git fetch failed ({}, {cause})", out.status);
        }
    }
    bail!("fetch attempts exhausted")
}

fn moved(base: &str, tip: Option<&str>, report: &mut Report) -> Result<()> {
    report.error_code = Some("remote_moved");
    if let Some(tip) = tip {
        report.incoming_commits = git::run_git(&["rev-list", &format!("{base}..{tip}")])?
            .lines()
            .map(str::to_owned)
            .collect();
    }
    bail!(
        "remote_moved: upstream changed beyond expected base {base}. Incoming commits: {}",
        if report.incoming_commits.is_empty() {
            "(branch missing)".into()
        } else {
            report.incoming_commits.join(", ")
        }
    );
}

pub fn check_base(target: &Upstream, base: &str, report: &mut Report) -> Result<()> {
    let tip = fetch_tip(target)?;
    if let Some(ref sha) = tip
        && (sha == base || ancestor(sha, base)?)
    {
        return Ok(());
    }
    moved(base, tip.as_deref(), report)
}

fn contains(tip: Option<&str>, expected: &str, report: &mut Report) -> Result<bool> {
    let verification = match tip {
        Some(sha) if sha == expected => "exact",
        Some(sha) if ancestor(expected, sha)? => "advanced",
        _ => "missing",
    };
    report.verification = Some(verification);
    report.remote_contains = Some(verification != "missing");
    Ok(verification != "missing")
}

pub fn verify(target: &Upstream, sha: &str, report: &mut Report) -> Result<()> {
    let tip = fetch_tip(target)?;
    if !contains(tip.as_deref(), sha, report)? {
        bail!("verification failed: upstream does not contain {sha}");
    }
    println!(
        "[push] Verified {} on {}/{}",
        report.verification.unwrap_or_default(),
        target.remote,
        target.branch
    );
    Ok(())
}

fn classify(output: &str) -> &'static str {
    let message = output.to_ascii_lowercase();
    let has = |patterns: &[&str]| patterns.iter().any(|s| message.contains(s));
    if has(&[
        "protected branch",
        "protected-branch",
        "protected branch hook",
        "gh006",
        "gh013",
        "branch policy",
    ]) {
        "protected_branch"
    } else if has(&[
        "hook declined",
        "hook rejected",
        "hook failed",
        "pre-receive",
        "pre-push",
        "remote rejected",
        "update hook",
    ]) {
        "hook_rejected"
    } else if has(&[
        "authentication",
        "permission denied",
        "not authorized",
        "access denied",
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "http 403",
        "http 401",
        "error: 403",
        "error: 401",
        "403 forbidden",
        "401 unauthorized",
        "not allowed to push",
    ]) {
        "authentication_failed"
    } else if has(&[
        "non-fast-forward",
        "fetch first",
        "tip of your current branch is behind",
        "stale info",
    ]) {
        "non_fast_forward"
    } else if has(&[
        "connection reset",
        "connection refused",
        "connection timed out",
        "timed out",
        "timeout",
        "temporary failure",
        "could not resolve",
        "failed to connect",
        "network is unreachable",
        "network error",
        "remote end hung up",
        "unexpected disconnect",
        "connection closed",
        "early eof",
        "broken pipe",
        "http 5",
        "error: 5",
        "returned error: 5",
    ]) {
        "network_error"
    } else {
        "push_failed"
    }
}

/// A release branch or tag may have been published by another client and
/// may not have a remote-tracking ref here. Check reachability from every
/// advertised tip on the push endpoint, including descendants of our SHA.
fn ensure_unpublished(target: &Upstream, sha: &str) -> Result<()> {
    if git::is_shallow()? {
        bail!("cannot prove a commit is unpublished in a shallow clone");
    }
    let dest = destination(target)?;
    let refs = git_output(&["ls-remote", "--refs", "--", &dest])?;
    if !refs.status.success() {
        bail!("could not check published upstream history");
    }
    let listing = String::from_utf8_lossy(&refs.stdout);
    let mut tips = Vec::new();
    for line in listing.lines() {
        let (oid, _) = line
            .split_once('\t')
            .context("invalid advertised Git ref")?;
        if oid.len() != sha.len() || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid remote object ID");
        }
        tips.push(oid);
    }
    if tips.is_empty() {
        bail!("cannot verify published history on an empty remote");
    }
    tips.sort_unstable();
    tips.dedup();
    for chunk in tips.chunks(128) {
        // The only possible first result is our commit. An empty set means
        // at least one upstream ref already reaches it.
        let mut query = vec!["rev-list", "-1", sha, "--not"];
        query.extend_from_slice(chunk);
        query.push("--");
        let mut check = git_output(&query)?;
        if !check.status.success() {
            // Obtain missing objects without changing any tracking refs.
            let mut fetch = vec![
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--refmap=",
                "--no-recurse-submodules",
                "--",
                &dest,
            ];
            fetch.extend_from_slice(chunk);
            if !git_output(&fetch)?.status.success() {
                bail!("could not fetch published history for rebase safety check");
            }
            check = git_output(&query)?;
        }
        if !check.status.success() || String::from_utf8_lossy(&check.stdout).trim() != sha {
            bail!("refusing to rebase a published or unverified commit");
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub struct RunCommit {
    pub parent: String,
    pub sha: String,
}

fn linear_history(base: &str, head: &str) -> Result<Vec<RunCommit>> {
    let range = format!("{base}..{head}");
    let revisions = git::run_git(&["rev-list", "--parents", "--reverse", &range])?;
    let mut parent = base;
    let mut commits = Vec::new();
    for line in revisions.lines() {
        let (sha, parents) = line.split_once(' ').context("missing commit parent")?;
        if parents != parent {
            bail!("refusing to rebase non-linear history");
        }
        commits.push(RunCommit {
            parent: parent.into(),
            sha: sha.into(),
        });
        parent = sha;
    }
    Ok(commits)
}

fn rebase_run(
    target: &Upstream,
    commits: &mut Vec<RunCommit>,
    expected: &str,
    tip: &str,
    report: &mut Report,
) -> Result<()> {
    let first = commits.first().context("no new commits to rebase")?;
    let parent = &first.parent;
    if git::head()? != expected
        || linear_history(parent, expected)? != *commits
        || !ancestor(parent, tip)?
        || !git::run_git(&[
            "for-each-ref",
            "--format=%(refname)",
            "--contains",
            &first.sha,
            "refs/remotes/",
        ])?
        .is_empty()
    {
        bail!("refusing to rebase anything other than this run's unpublished commits");
    }
    if !git::run_git(&["status", "--porcelain", "--untracked-files=no"])?.is_empty() {
        bail!("tracked changes remain; refusing to rebase a dirty index or worktree");
    }
    // A published descendant of any commit in this linear chain also
    // contains the first one, so one reachability check covers the range.
    ensure_unpublished(target, &first.sha)?;
    let out = git_output(&[
        "rebase",
        "--no-autostash",
        "--no-update-refs",
        "--reapply-cherry-picks",
        "--empty=keep",
        "--onto",
        tip,
        parent,
    ]);
    if !out.as_ref().is_ok_and(|result| result.status.success()) {
        if git::in_progress()?.contains(&"rebase") {
            git::run_worktree_step(&["rebase", "--abort"])
                .context("rebase failed; git rebase --abort also failed")?;
        }
        let out = out?;
        sanitize::print_failure(&out);
        report.error_code = Some("rebase_conflict");
        bail!(
            "git rebase failed ({}); unpublished commit preserved",
            out.status
        );
    }
    report.record_head(true)?;
    let rebased = linear_history(tip, "HEAD")?;
    if rebased.len() != commits.len() {
        bail!("unexpected history after rebasing the unpublished commits");
    }
    *commits = rebased;
    Ok(())
}

/// A failed client response can conceal a successful delivery. Verify first,
/// and don't even invoke a push hook if the upstream has unexpectedly moved.
pub fn resume(target: &Upstream, previous_tip: Option<&str>, report: &mut Report) -> Result<()> {
    let sha = report
        .commit_sha
        .clone()
        .context("missing recorded commit")?;
    let tip = fetch_tip(target)?;
    if contains(tip.as_deref(), &sha, report)? {
        return Ok(());
    }
    if let Some(base) = report.expected_base.clone() {
        let Some(current) = tip.as_deref() else {
            return moved(&base, None, report);
        };
        if !ancestor(current, &base)? {
            return moved(&base, Some(current), report);
        }
    }
    let diverged = match tip.as_deref() {
        Some(current) => !ancestor(current, &sha)?,
        None => previous_tip.is_some(),
    };
    if diverged || previous_tip.is_some() && previous_tip != tip.as_deref() {
        report.error_code = Some("resume_mismatch");
        bail!("cannot resume: unexpected upstream history");
    }
    push(target, PushPolicy::Fail, Vec::new(), true, report)
}

pub fn push(
    target: &Upstream,
    policy: PushPolicy,
    mut commits: Vec<RunCommit>,
    verify_pushed: bool,
    report: &mut Report,
) -> Result<()> {
    let refspec = format!("HEAD:refs/heads/{}", target.branch);
    // Reject multiple push destinations even when verification is optional.
    destination(target)?;
    for attempt in 1..=ATTEMPTS {
        process::check_interrupt()?;
        let sha = report
            .commit_sha
            .clone()
            .context("missing commit to push")?;
        if git::head()? != sha
            || report.local_branch.as_deref() != Some(git::current_branch()?.as_str())
        {
            bail!("branch or HEAD changed during the run");
        }
        if let Some(base) = report.expected_base.clone() {
            let tip = fetch_tip(target)?;
            if sha != base && contains(tip.as_deref(), &sha, report)? {
                return Ok(());
            }
            if let Some(tip) = tip.as_deref()
                && ancestor(tip, &base)?
            {
                if sha != base && git::run_git(&["show", "-s", "--format=%P", &sha])? != base {
                    bail!("refusing to push a commit not based on expected-base");
                }
            } else {
                return moved(&base, tip.as_deref(), report);
            }
        }

        println!(
            "[push] Attempt {attempt}/{ATTEMPTS} to {}/{}",
            target.remote, target.branch
        );
        report.verification = None;
        report.remote_contains = None;
        let out = git_output(&["push", "--porcelain", "--", &target.remote, &refspec])?;
        if out.status.success() {
            if verify_pushed {
                verify(target, &sha, report).inspect_err(|_| {
                    report.error_code = Some("verification_failed");
                })?;
            }
            return Ok(());
        }

        sanitize::print_failure(&out);
        eprintln!("[push] git push failed ({})", out.status);
        let mut cause = classify(&format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
        // A silent local pre-push hook leaves Git's generic failure line
        // without a porcelain rejection. Prefer any explicit transport or
        // server diagnostic over this local indication.
        if cause == "push_failed"
            && String::from_utf8_lossy(&out.stderr).contains("failed to push some refs")
            && let Ok(hook) = git::run_git(&["rev-parse", "--git-path", "hooks/pre-push"])
            && crate::config::command_exists(&hook)
        {
            cause = "hook_rejected";
        }
        // Even an error can mean the server applied the update and the
        // connection died while delivering its response.
        let fetched = fetch_tip(target);
        if let Ok(tip) = &fetched
            && contains(tip.as_deref(), &sha, report)?
        {
            println!("[push] Remote already contains {sha}; verified recovery");
            return Ok(());
        }
        let tip = fetched.as_ref().ok().and_then(|v| v.as_deref());
        if let Some(base) = report.expected_base.clone()
            && cause == "non_fast_forward"
        {
            return moved(&base, tip, report);
        }
        if retry_network(attempt, cause, "push") {
            continue;
        }
        if attempt < ATTEMPTS
            && cause == "non_fast_forward"
            && policy == PushPolicy::Rebase
            && report.expected_base.is_none()
            && !commits.is_empty()
            && let Some(tip) = tip
        {
            rebase_run(target, &mut commits, &sha, tip, report)?;
            continue;
        }
        report.error_code = Some(cause);
        bail!("git push failed ({}): {cause}", out.status);
    }
    bail!("push attempts exhausted")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_porcelain_and_transport_errors() {
        for (message, code) in [
            (
                "!\tHEAD:refs/heads/master\t[rejected] (non-fast-forward)",
                "non_fast_forward",
            ),
            ("[rejected] (fetch first)", "non_fast_forward"),
            ("fatal: could not resolve host", "network_error"),
            (
                "ssh: Could not resolve hostname example\nPlease make sure you have the correct access rights",
                "network_error",
            ),
            (
                "remote: not allowed to push to protected branches\n[remote rejected] (pre-receive hook declined)",
                "protected_branch",
            ),
            (
                "[remote rejected] (pre-receive hook declined)",
                "hook_rejected",
            ),
            ("Permission denied (publickey)", "authentication_failed"),
            ("fatal: Authentication failed", "authentication_failed"),
            ("other error", "push_failed"),
        ] {
            assert_eq!(classify(message), code);
        }
    }

    #[test]
    fn invalid_base_cannot_be_a_git_option_or_revision_expression() {
        for bad in ["HEAD", "-a", "ref^{commit}", "ab", "main..HEAD"] {
            assert!(resolve_base(bad).is_err());
        }
    }
}
