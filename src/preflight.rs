use crate::context::PreflightResult;
use crate::git;
use anyhow::{Result, bail};
use std::path::PathBuf;

pub fn check(read_only: bool) -> Result<PreflightResult> {
    git::ensure_git_repo()?;

    if !read_only && git::is_detached_head()? {
        bail!("detached HEAD -- checkout a branch first");
    }

    if !read_only && !git::has_remote()? {
        bail!(
            "no git remote configured.\n\
             Add one with: git remote add origin <url>"
        );
    }

    let branch =
        git::run_git(&["symbolic-ref", "--short", "HEAD"]).unwrap_or_else(|_| "HEAD".into());
    let remote = if read_only && !git::has_remote()? {
        "(no remote)".to_string()
    } else {
        git::default_remote()?
    };
    let upstream = git::upstream(&branch)?;
    let has_upstream = upstream.is_some();
    let is_shallow = git::is_shallow()?;
    let has_lfs = git::has_lfs()?;

    if is_shallow {
        eprintln!(
            "[preflight] Warning: shallow clone detected -- some operations may behave differently"
        );
    }

    if has_lfs && !read_only {
        let (_, _, success) = git::run_git_check(&["lfs", "version"])?;
        if !success {
            eprintln!("[preflight] Warning: LFS files detected but git-lfs not installed");
        }
    }

    // Check for leftover unmerged paths
    let conflicts = git::conflict_files()?;
    if !read_only && !conflicts.is_empty() {
        bail!(
            "unresolved conflicts from a previous merge.\n\
             Resolve them before running auto-push:\n{}",
            conflicts
                .iter()
                .map(|f| format!("  - {f}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    if !read_only && !git::in_progress()?.is_empty() {
        bail!("merge, rebase or other Git operation already in progress");
    }

    let has_submodules = git::has_gitmodules()?;
    let submodule_paths = if has_submodules && !read_only {
        git::submodule_paths()?
    } else {
        vec![]
    };

    let repo_root = PathBuf::from(git::repo_root()?);

    let info_parts: Vec<String> = [
        if has_submodules {
            Some(format!("{} submodule(s)", submodule_paths.len()))
        } else {
            None
        },
        if has_lfs {
            Some("LFS detected".to_string())
        } else {
            None
        },
        if is_shallow {
            Some("shallow clone".to_string())
        } else {
            None
        },
        if !has_upstream {
            Some("no upstream".to_string())
        } else {
            None
        },
    ]
    .into_iter()
    .flatten()
    .collect();

    let info = if info_parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", info_parts.join(", "))
    };

    // Name the branch the push will land on, not just the remote: a branch
    // whose upstream has another name (a release worktree `rel-1` tracking
    // `origin/main`) is exactly the case a reader needs to see.
    let target = match &upstream {
        Some(up) => format!("{}/{}", up.remote, up.branch),
        None => remote.clone(),
    };
    eprintln!("[preflight] {branch} -> {target}{info}");

    Ok(PreflightResult {
        repo_root,
        branch,
        remote,
        upstream,
        is_shallow,
        has_submodules,
        submodule_paths,
        has_lfs,
        has_upstream,
    })
}
