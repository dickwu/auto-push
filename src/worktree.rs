//! Worktree-local state and the common stash stack.
use crate::git;
use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Never unlink a lock file. Doing so while held lets a new process create a
/// different inode and acquire an independent lock.
pub struct RunLock {
    local: LockFile,
    common: Option<LockFile>,
}

impl Drop for RunLock {
    fn drop(&mut self) {
        // Retire owner metadata while we still hold both locks. A short
        // check_busy probe never writes an owner and must not change the file.
        let _ = self.local.0.set_len(0);
        if let Some(common) = &self.common {
            let _ = common.0.set_len(0);
        }
    }
}

#[derive(Debug)]
struct LockFile(File);

impl Drop for LockFile {
    fn drop(&mut self) {
        // Release immediately even if a concurrent fork briefly inherited the
        // open file description. On process death the OS closes the descriptor.
        let _ = self.0.unlock();
    }
}

#[derive(Debug)]
pub struct Busy(Option<u32>);

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "locked: another auto-push is running")?;
        if let Some(pid) = self.0 {
            write!(f, " (last recorded PID {pid})")?;
        }
        Ok(())
    }
}
impl std::error::Error for Busy {}

fn try_lock(path: &Path, file: File) -> Result<LockFile> {
    match file.try_lock() {
        Ok(()) => Ok(LockFile(file)),
        Err(TryLockError::WouldBlock) => {
            let owner = std::fs::read_to_string(path)
                .ok()
                .and_then(|pid| pid.trim().parse::<u32>().ok());
            Err(Busy(owner).into())
        }
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Check an existing common lock before reading a possibly transient index,
/// branch or config. Creation and the authoritative acquisition stay after
/// validation so invalid invocations don't initialize any state.
pub fn check_busy() -> Result<()> {
    let path = git::common_dir()?.join("auto-push.lock");
    match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => {
            drop(try_lock(&path, file)?);
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn lock(dir: &Path) -> Result<LockFile> {
    let path = dir.join("auto-push.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)?;
    let mut held = try_lock(&path, file)?;
    held.0.set_len(0)?;
    writeln!(held.0, "{}", std::process::id())?;
    Ok(held)
}

impl RunLock {
    pub fn acquire(dir: &Path) -> Result<Self> {
        let common = git::common_dir()?;
        // Linked worktrees have separate indexes but a shared stash reflog.
        let common_lock = if common.canonicalize()? != dir.canonicalize()? {
            Some(lock(&common)?)
        } else {
            None
        };
        Ok(Self {
            local: lock(dir)?,
            common: common_lock,
        })
    }
}

fn stashes() -> Result<Vec<(String, String)>> {
    let output = git::run_git(&["stash", "list", "--format=%H%x09%gs"])?;
    Ok(output
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(oid, subject)| (oid.to_owned(), subject.to_owned()))
        .collect())
}

pub fn warn_stashes() -> Result<usize> {
    let mut count = 0;
    for (oid, subject) in stashes()? {
        if subject.contains("auto-push auto-stash") || subject.ends_with(": auto-push") {
            count += 1;
            eprintln!(
                "[preflight] Warning: previous auto-push stash {oid} retained. Inspect with git stash show {oid}"
            );
        }
    }
    Ok(count)
}

#[derive(Default)]
pub struct Stash {
    pub oid: Option<String>,
    restore_attempted: bool,
}

impl Stash {
    pub fn save(&mut self, include_untracked: bool) -> Result<()> {
        if self.oid.is_some() {
            bail!("an auto-push stash is already outstanding");
        }
        git::ensure_merged()?;
        if git::head_if_exists()?.is_none() {
            return Ok(());
        }
        let token = format!(
            "auto-push auto-stash {}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        // The command may leave a stash even if resetting the index fails.
        // Resolve by our unique token, never by assuming stash@{0} is ours.
        let mut args = vec!["stash", "push", "-m", &token];
        if include_untracked {
            args.push("--include-untracked");
        }
        let outcome = git::run_worktree_step(&args);
        let list = stashes();
        if let Ok(entries) = &list {
            self.oid = entries
                .iter()
                .find(|(_, subject)| subject.ends_with(&token))
                .map(|(oid, _)| oid.clone());
        } else {
            // The stash reflog may still be readable. Search all entries
            // by token, even if another client has since pushed a stash.
            if let Ok(log) = git::run_git(&["reflog", "show", "--format=%H%x09%gs", "refs/stash"]) {
                self.oid = log
                    .lines()
                    .filter_map(|line| line.split_once('\t'))
                    .find(|(_, subject)| subject.ends_with(&token))
                    .map(|(oid, _)| oid.to_owned());
            }
            list.context(
                "could not inspect the new stash; check git stash list before continuing",
            )?;
        }
        self.restore_attempted = false;
        outcome.context("could not stash changes")?;
        if let Some(oid) = &self.oid {
            println!("[stash] Saved changes as {oid}");
        }
        Ok(())
    }

    pub fn restore(&mut self) -> Result<()> {
        let Some(oid) = self.oid.as_deref() else {
            return Ok(());
        };
        if self.restore_attempted {
            bail!("stash restore already attempted");
        }
        self.restore_attempted = true;
        git::ensure_merged()?;
        if !git::in_progress()?.is_empty() {
            bail!("Git operation in progress; retaining auto-push stash");
        }
        git::run_worktree_step(&["stash", "apply", "--index", oid])
            .context("stash restore failed or conflicted")?;
        git::ensure_merged()?;
        // Git accepts an OID for apply but requires a reflog selector for
        // drop. Re-resolve under the common lock after the pull and apply.
        let index = stashes()?
            .iter()
            .position(|(current, _)| current == oid)
            .context("restored stash no longer present in reflog; nothing dropped")?;
        let selector = format!("stash@{{{index}}}");
        if git::run_git(&["rev-parse", "--verify", &selector])? != oid {
            bail!("stash stack changed during restore; nothing dropped");
        }
        git::run_worktree_step(&["stash", "drop", &selector])
            .context("restored stash could not be dropped")?;
        self.oid = None;
        Ok(())
    }

    /// On failure restore only once. In particular never re-apply on top of
    /// a partial/conflicting apply, or during a failed pull's merge/rebase.
    pub fn recover(&mut self) {
        if self.oid.is_some() && !self.restore_attempted {
            if let Err(err) = self.restore() {
                eprintln!("[stash] {err}");
            } else {
                eprintln!("[stash] Restored this run's changes");
            }
        }
        if let Some(oid) = &self.oid {
            eprintln!(
                "[stash] Retained {oid}. Inspect with git stash show {oid}. To recover in a clean worktree: git stash apply --index {oid}. If the index cannot be restored, try git stash apply {oid} in a clean worktree."
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_lock_refused_until_close() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock(dir.path()).unwrap();
        let err = lock(dir.path()).unwrap_err().to_string();
        assert!(err.contains("locked") && err.contains(&std::process::id().to_string()));
        // A parallel fork can retain a descriptor until exec closes it.
        let inherited = held.0.try_clone().unwrap();
        drop(held);
        lock(dir.path()).unwrap();
        drop(inherited);
    }

    #[test]
    fn restore_without_a_stash_is_a_noop() {
        let mut stash = Stash::default();
        stash.restore().unwrap();
        assert!(!stash.restore_attempted);
    }
}
