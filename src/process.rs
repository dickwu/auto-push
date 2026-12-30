//! Child supervision shared by pipeline commands and notifications (macOS/Linux).
use anyhow::{Context, Result, bail};
use std::io::{IsTerminal, Read};
use std::os::raw::c_int;
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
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
    for sig in [1, 2, 15] {
        // SIGHUP, SIGINT, SIGTERM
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

/// Git may open /dev/tty even with stdin closed. A background process
/// group reading it would stop on SIGTTIN instead of reporting failure.
fn noninteractive(command: &mut Command) {
    command.env("GIT_TERMINAL_PROMPT", "0");
    // Preserve the caller's SSH program and identity options. A Git SSH
    // command is already a shell command, whereas GIT_SSH is a literal path.
    static SSH: OnceLock<String> = OnceLock::new();
    let ssh = SSH.get_or_init(|| {
        let configured = std::env::var("GIT_SSH_COMMAND")
            .ok()
            .or_else(|| crate::git::run_git(&["config", "--get", "core.sshCommand"]).ok())
            .unwrap_or_else(|| {
                if std::env::var_os("GIT_SSH").is_some() {
                    r#""$GIT_SSH""#.into()
                } else {
                    "ssh".into()
                }
            });
        // OpenSSH uses the first value of each option. Put BatchMode
        // before user options, while leaving the program itself intact.
        if let Some((program, options)) = configured.split_once(char::is_whitespace)
            && (program == "ssh" || program.ends_with("/ssh"))
        {
            format!("{program} -o BatchMode=yes {options}")
        } else {
            format!("{configured} -o BatchMode=yes")
        }
    });
    command.env("GIT_SSH_COMMAND", ssh);
}

/// Give Git and its hooks time to remove lock files before escalating.
/// Never signal the terminal's shared foreground group.
fn terminate(child: &mut std::process::Child, grouped: bool) {
    if let Ok(pid) = c_int::try_from(child.id())
        && pid > 1
    {
        let target = if grouped { -pid } else { pid };
        // SAFETY: a negative PID targets only the group created for this
        // child. A foreground child may already have been reaped.
        if !grouped && matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        unsafe { kill(target, 15) };
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            if matches!(child.try_wait(), Ok(Some(_))) {
                // SAFETY: signal zero checks for surviving group members.
                if !grouped || unsafe { kill(target, 0) } != 0 {
                    return;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        // SAFETY: the same private group or still-running individual child.
        unsafe { kill(target, 9) };
    } else {
        let _ = child.kill();
    }
    let _ = child.wait();
}

/// Never put the rendered command or its arguments in an error. Drain both
/// pipes concurrently, including while polling, so a large response cannot
/// block a child in write(2). A shell may exit before its descendants do.
pub fn run(command: &mut Command, timeout: Option<Duration>, interactive: bool) -> Result<Output> {
    check_interrupt()?;
    if interactive && timeout.is_none() {
        let mut child = command
            .spawn()
            .context("could not start interactive command")?;
        loop {
            if let Some(status) = child.try_wait()? {
                check_interrupt()?;
                return Ok(Output {
                    status,
                    stdout: vec![],
                    stderr: vec![],
                });
            }
            if interrupted() {
                terminate(&mut child, false);
                bail!("interrupted by signal");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    let grouped = timeout.is_some() || !std::io::stdin().is_terminal();
    if grouped {
        noninteractive(command);
        command.process_group(0).stdin(Stdio::null());
    }
    let start = Instant::now();
    let mut child = command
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
            terminate(&mut child, grouped);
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
    fn timeout_escalates_when_the_child_ignores_termination() {
        let start = Instant::now();
        let err = run(
            Command::new("sh").args(["-c", "trap '' TERM; exec sleep 15"]),
            Some(Duration::from_millis(150)),
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(5));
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
