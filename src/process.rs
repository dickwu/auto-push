//! Child supervision shared by pipeline commands and notifications (macOS/Linux).
use anyhow::{Context, Result, bail};
use std::io::Read;
use std::os::raw::c_int;
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn note_signal(_: c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

unsafe extern "C" {
    fn signal(sig: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn kill(pid: c_int, sig: c_int) -> c_int;
}

pub fn install_handlers() -> Result<()> {
    // SAFETY: the handler has static lifetime and only stores to a lock-free
    // atomic. All Git operations, logging and cleanup run on the main thread.
    for sig in [2, 15] {
        // SIGINT, SIGTERM
        if unsafe { signal(sig, note_signal) } == usize::MAX {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

pub fn check_interrupt() -> Result<()> {
    if interrupted() {
        bail!("interrupted by signal");
    }
    Ok(())
}

fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<std::io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

/// Never put the rendered command or its arguments in an error. Drain both
/// pipes concurrently, including while polling, so a large response cannot
/// block a child in write(2). A shell may exit before its descendants do.
pub fn run(command: &mut Command, timeout: Option<Duration>, interactive: bool) -> Result<Output> {
    check_interrupt()?;
    if interactive && timeout.is_none() {
        // Keep an interactive step in the terminal's foreground process group.
        let status = command
            .status()
            .context("could not start interactive command")?;
        check_interrupt()?;
        return Ok(Output {
            status,
            stdout: vec![],
            stderr: vec![],
        });
    }
    let start = Instant::now();
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not start command")?;
    let stdout = drain(child.stdout.take().context("stdout pipe unavailable")?);
    let stderr = drain(child.stderr.take().context("stderr pipe unavailable")?);
    loop {
        let status = child.try_wait()?;
        if let Some(status) = status
            && stdout.is_finished()
            && stderr.is_finished()
        {
            check_interrupt()?;
            return Ok(Output {
                status,
                stdout: stdout
                    .join()
                    .map_err(|_| anyhow::anyhow!("stdout reader failed"))??,
                stderr: stderr
                    .join()
                    .map_err(|_| anyhow::anyhow!("stderr reader failed"))??,
            });
        }
        if interrupted() || timeout.is_some_and(|limit| start.elapsed() >= limit) {
            // SAFETY: process_group(0) made this child its own group leader.
            // Negative pid signals exactly that group, including shell children.
            if let Ok(pid) = c_int::try_from(child.id())
                && pid > 1
            {
                unsafe { kill(-pid, 9) };
            }
            let _ = child.kill();
            let _ = child.wait();
            // A detached process might have inherited a pipe. Never wait for
            // the reader threads on this path.
            check_interrupt()?;
            bail!("timed out after {}s", timeout.unwrap_or_default().as_secs());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_pipes_are_drained_while_child_runs() {
        let out = run(
            Command::new("sh").args(["-c", "head -c 200000 /dev/zero >&2; echo done"]),
            Some(Duration::from_secs(5)),
            false,
        )
        .unwrap();
        assert_eq!(out.stderr.len(), 200000);
        assert_eq!(out.stdout, b"done\n");
    }

    #[test]
    fn timeout_also_covers_child_that_inherits_pipes() {
        let start = Instant::now();
        assert!(
            run(
                Command::new("sh").args(["-c", "sleep 12 &"]),
                Some(Duration::from_millis(150)),
                false
            )
            .is_err()
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
