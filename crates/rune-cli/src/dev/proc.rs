//! Cross-platform child process management with clean process-tree teardown.
//!
//! `dx serve` runs a full-screen TUI (a build progress list), which puts the terminal into raw
//! mode on an alternate screen. Killing it with `TerminateProcess` (`taskkill /F`) skips its
//! `Drop`, so its own teardown never runs and the terminal is left unusable. Stopping therefore
//! asks the child to exit the way `ctrl+c` would, and always restores the terminal afterwards as
//! a backstop.

use std::io;
use std::io::Write;
use std::process::{Child, Command, ExitStatus};
use std::thread;
use std::time::Duration;

/// How long a child gets to shut down on its own before the process tree is killed.
const GRACEFUL_TIMEOUT: Duration = Duration::from_secs(3);
/// How often the graceful wait re-checks for exit.
const WAIT_POLL: Duration = Duration::from_millis(50);

/// Escape sequences that undo a full-screen TUI: leave the alternate screen, show the cursor,
/// reset attributes, and drop a pending bracketed-paste mode.
const TERMINAL_RESTORE: &[u8] = b"\x1b[?1049l\x1b[?25h\x1b[0m\x1b[?2004l";

/// Owns a spawned child process and guarantees it stops when dropped or explicitly terminated.
///
/// The child is spawned into its own process group on Windows. `GenerateConsoleCtrlEvent`
/// targets a process group id, and without a group of its own the id is not a group at all: the
/// event then reaches every process sharing this console, including the `rune dev` that raised
/// it. A separate group keeps the request scoped to `dx`.
pub struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        create_new_process_group(cmd);
        let child = cmd.spawn()?;
        Ok(Self { child: Some(child) })
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self.child.as_mut() {
            Some(c) => {
                let status = c.try_wait()?;
                if status.is_some() {
                    self.child = None;
                }
                Ok(status)
            }
            None => Ok(None),
        }
    }

    pub fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Ok(Some(_)) = child.try_wait() {
            restore_terminal();
            return;
        }

        // Ask for the shutdown `ctrl+c` performs, so the child tears its own TUI down.
        request_graceful_exit(&child);
        if wait_for_exit(&mut child, GRACEFUL_TIMEOUT) {
            restore_terminal();
            return;
        }

        // The hint went unheeded: the tree goes down and the terminal is restored by hand.
        terminate_tree(&mut child);
        child.wait().ok();
        restore_terminal();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Puts the child in its own process group so a ctrl+c sent to it stays scoped to it.
///
/// Windows only; elsewhere a child is its own process, and Unix signals take a pid.
fn create_new_process_group(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Writes the sequences that undo a full-screen TUI, ignoring a closed or missing terminal.
pub fn restore_terminal() {
    let mut out = io::stdout();
    drop(out.write_all(TERMINAL_RESTORE));
    drop(out.flush());
}

/// Asks `child` to exit exactly as if the user had pressed `ctrl+c`.
///
/// `dx serve` runs a full-screen TUI and only restores the terminal from its own shutdown path,
/// so the request has to be a real console control event rather than a terminated process. Unix
/// sends `SIGINT`; Windows raises `CTRL_C_EVENT` for the child's process group.
fn request_graceful_exit(child: &Child) {
    #[cfg(unix)]
    {
        drop(
            Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .stdout(io::sink())
                .stderr(io::sink())
                .status(),
        );
    }
    #[cfg(windows)]
    {
        // SAFETY: `GenerateConsoleCtrlEvent` takes a control code and a process-group id; both
        // are plain integers, and the call neither reads nor writes Rust memory.
        unsafe {
            windows_sys::Win32::System::Console::GenerateConsoleCtrlEvent(
                windows_sys::Win32::System::Console::CTRL_C_EVENT,
                child.id(),
            );
        }
    }
}

/// Waits up to `timeout` for `child` to exit, returning whether it did.
///
/// Polls a bounded number of times rather than reading a clock, so no time source is involved.
fn wait_for_exit(child: &mut Child, timeout: Duration) -> bool {
    let attempts = (timeout.as_millis() / WAIT_POLL.as_millis()).max(1);
    for _ in 0..attempts {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => return false,
        }
        thread::sleep(WAIT_POLL);
    }
    matches!(child.try_wait(), Ok(Some(_)))
}

fn terminate_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        let pid = child.id();
        Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok();
        child.kill().ok();
    }
    #[cfg(not(windows))]
    {
        child.kill().ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_sequence_leaves_alternate_screen_and_shows_cursor() {
        let text = std::str::from_utf8(TERMINAL_RESTORE).unwrap();
        assert!(text.contains("\x1b[?1049l"), "leaves the alternate screen");
        assert!(text.contains("\x1b[?25h"), "shows the cursor");
        assert!(text.contains("\x1b[0m"), "resets attributes");
        assert!(text.contains("\x1b[?2004l"), "drops bracketed paste");
    }

    #[test]
    fn stopping_an_exited_child_is_a_no_op() {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "exit 0"]);
            c
        } else {
            Command::new("true")
        };
        let Ok(mut guard) = ChildGuard::spawn(&mut cmd) else {
            return;
        };
        // Let it finish so `stop` takes the already-exited path.
        thread::sleep(Duration::from_millis(300));
        drop(guard.try_wait());
        guard.stop();
    }
}
