//! Pseudo‑terminal helper.
//!
//! Adapted from the `ghostling_rs` example in libghostty‑rs. We `forkpty`
//! a child shell, put the master fd into non‑blocking mode and expose
//! `read`/`write`/`resize` plus the underlying fd for `poll(2)`.

#![allow(unsafe_code)]

use std::{
    ffi::OsString,
    io::Write,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use libghostty_vt::Terminal;
use nix::{
    errno::Errno,
    fcntl::{self, FdFlag, OFlag},
    poll::{PollFd, PollFlags, PollTimeout, poll},
    pty::{ForkptyResult, Winsize},
    sys::{signal, wait},
    unistd::Pid,
};
use serde::{Deserialize, Serialize};

/// Maximum bytes drained from the PTY per scheduler iteration so a flood
/// (e.g. `yes` or stress output) cannot starve frame deadlines or `Wait` timeouts.
const MAX_DRAIN_BYTES_PER_TICK: usize = 256 * 1024;

/// Master side of the pseudo-terminal.
pub struct Pty(OwnedFd);

#[derive(Clone, Copy, Debug)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
    pub px_w: u16,
    pub px_h: u16,
}

impl PtySize {
    fn to_winsize(self) -> Winsize {
        Winsize {
            ws_col: self.cols,
            ws_row: self.rows,
            ws_xpixel: self.px_w,
            ws_ypixel: self.px_h,
        }
    }
}

#[derive(Debug)]
pub enum PtyError {
    EndOfStream,
    Other(Errno),
}

impl std::fmt::Display for PtyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PtyError::EndOfStream => write!(f, "pty closed"),
            PtyError::Other(e) => write!(f, "pty error: {e}"),
        }
    }
}
impl std::error::Error for PtyError {}

impl Pty {
    /// Spawn `shell` (or the user's default) in a fresh pseudo-terminal,
    /// applying `env` and an initial window `size`.
    pub fn spawn(
        shell: Option<&str>,
        env: &[(String, String)],
        size: PtySize,
        mimic_vhs: bool,
    ) -> Result<(Self, Child)> {
        let _timer = crate::telemetry::ScopeTimer::new("pty_spawn");
        let mut shell_cmd = Vec::new();
        let mut extra_envs = Vec::new();

        if mimic_vhs {
            let shell_name = match shell {
                Some(raw) if !raw.trim().is_empty() => {
                    let raw = raw.trim();
                    let parts = parse_shell_command(raw)?;
                    if parts.len() != 1 {
                        bail!("shell command has more than one word: `{raw}`");
                    }
                    parts[0].clone()
                }
                _ => "bash".to_string(),
            };

            let (cmd_args, extra_env) = match shell_name.as_str() {
                "bash" => (
                    vec!["bash".to_string(), "--noprofile".to_string(), "--norc".to_string(), "--login".to_string(), "+o".to_string(), "history".to_string()],
                    vec![("PS1".to_string(), "\\[\\e[38;2;90;86;224m\\]> \\[\\e[0m\\]".to_string()), ("BASH_SILENCE_DEPRECATION_WARNING".to_string(), "1".to_string())]
                ),
                "zsh" => (
                    vec!["zsh".to_string(), "--histnostore".to_string(), "--no-rcs".to_string()],
                    vec![("PROMPT".to_string(), "%F{#5B56E0}> %F{reset_color}".to_string())]
                ),
                "fish" => (
                    vec![
                        "fish".to_string(),
                        "--login".to_string(),
                        "--no-config".to_string(),
                        "--private".to_string(),
                        "-C".to_string(), "function fish_greeting; end".to_string(),
                        "-C".to_string(), "function fish_prompt; set_color 5B56E0; echo -n \"> \"; set_color normal; end".to_string()
                    ],
                    vec![]
                ),
                "powershell" => (
                    vec![
                        "powershell".to_string(),
                        "-NoLogo".to_string(),
                        "-NoExit".to_string(),
                        "-NoProfile".to_string(),
                        "-Command".to_string(),
                        "Set-PSReadLineOption -HistorySaveStyle SaveNothing; function prompt { Write-Host '>' -NoNewLine -ForegroundColor Blue; return ' ' }".to_string()
                    ],
                    vec![]
                ),
                "pwsh" => (
                    vec![
                        "pwsh".to_string(),
                        "-Login".to_string(),
                        "-NoLogo".to_string(),
                        "-NoExit".to_string(),
                        "-NoProfile".to_string(),
                        "-Command".to_string(),
                        "Set-PSReadLineOption -HistorySaveStyle SaveNothing; Function prompt { Write-Host -ForegroundColor Blue -NoNewLine '>'; return ' ' }".to_string()
                    ],
                    vec![]
                ),
                "cmd" => (
                    vec!["cmd.exe".to_string(), "/k".to_string(), "prompt=^> ".to_string()],
                    vec![]
                ),
                "nu" => (
                    vec!["nu".to_string(), "--execute".to_string(), "$env.PROMPT_COMMAND = {'\x1b[;38;2;91;86;224m>\x1b[m '}; $env.PROMPT_COMMAND_RIGHT = {''}".to_string()],
                    vec![]
                ),
                "osh" => (
                    vec!["osh".to_string(), "--norc".to_string()],
                    vec![("PS1".to_string(), "\\[\\e[38;2;90;86;224m\\]> \\[\\e[0m\\]".to_string())]
                ),
                "xonsh" => (
                    vec!["xonsh".to_string(), "--no-rc".to_string(), "-D".to_string(), "PROMPT=\x1b[;38;2;91;86;224m>\x1b[m ".to_string()],
                    vec![]
                ),
                other => bail!("invalid shell: {other}"),
            };
            shell_cmd = cmd_args;
            extra_envs = extra_env;
        } else {
            match shell {
                Some(raw) if !raw.trim().is_empty() => {
                    let parts = parse_shell_command(raw)?;
                    if parts.is_empty() {
                        let shell_path = default_shell_path();
                        shell_cmd.push(shell_path.to_string_lossy().to_string());
                    } else {
                        shell_cmd = parts;
                    }
                }
                _ => {
                    let shell_path = default_shell_path();
                    shell_cmd.push(shell_path.to_string_lossy().to_string());
                }
            }
        }

        // Prepare the child Command completely BEFORE forkpty() so the forked
        // child avoids post-fork heap allocation and `getenv` lock contention.
        let program = &shell_cmd[0];
        let mut cmd = Command::new(program);
        if shell_cmd.len() > 1 {
            cmd.args(&shell_cmd[1..]);
        }
        cmd.arg0(command_arg0(program));
        cmd.env("TERM", "xterm-256color");

        #[cfg(target_os = "macos")]
        cmd.env("BASH_SILENCE_DEPRECATION_WARNING", "1");

        let is_utf8_locale = |val: &str| -> bool {
            let val_lower = val.to_ascii_lowercase();
            val_lower.contains("utf-8") || val_lower.contains("utf8")
        };

        let get_effective_env = |name: &str| -> Option<String> {
            env.iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
                .or_else(|| std::env::var(name).ok())
                .filter(|v| !v.is_empty())
        };

        let explicit_locale_in_tape = env
            .iter()
            .any(|(k, _)| matches!(k.as_str(), "LC_ALL" | "LC_CTYPE" | "LANG"));

        let has_utf8 = if let Some(lc_all) = get_effective_env("LC_ALL") {
            is_utf8_locale(&lc_all)
        } else if let Some(lc_ctype) = get_effective_env("LC_CTYPE") {
            is_utf8_locale(&lc_ctype)
        } else if let Some(lang) = get_effective_env("LANG") {
            is_utf8_locale(&lang)
        } else {
            false
        };

        if !has_utf8 && !explicit_locale_in_tape {
            #[cfg(target_os = "macos")]
            let fallback_locale = "en_US.UTF-8";
            #[cfg(not(target_os = "macos"))]
            let fallback_locale = "C.UTF-8";

            cmd.env("LANG", fallback_locale);
            if std::env::var_os("LC_ALL").is_some_and(|v| !v.is_empty()) {
                cmd.env("LC_ALL", fallback_locale);
            }
        }

        for (k, v) in &extra_envs {
            cmd.env(k, v);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }

        // Create a CLOEXEC pipe to detect execvp failures synchronously without
        // a 15ms sleep or prematurely waitpid-reaping fast-exiting commands.
        let (exec_err_rd, exec_err_wr) =
            nix::unistd::pipe().context("creating exec status pipe")?;
        fcntl::fcntl(&exec_err_rd, fcntl::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl::fcntl(&exec_err_wr, fcntl::F_SETFD(FdFlag::FD_CLOEXEC))?;

        let ws = size.to_winsize();
        match unsafe { nix::pty::forkpty(&ws, None) }.context("forkpty failed")? {
            ForkptyResult::Child => {
                drop(exec_err_rd);
                let err = cmd.exec();
                let code = err.raw_os_error().unwrap_or(127).to_ne_bytes();
                let _ = nix::unistd::write(&exec_err_wr, &code);
                drop(exec_err_wr);
                unsafe { nix::libc::_exit(127) };
            }
            ForkptyResult::Parent { child, master: fd } => {
                drop(exec_err_wr);

                let mut err_buf = [0u8; 4];
                let read_len = loop {
                    match nix::unistd::read(&exec_err_rd, &mut err_buf) {
                        Ok(n) => break n,
                        Err(Errno::EINTR) => continue,
                        Err(_) => break 0,
                    }
                };
                drop(exec_err_rd);

                if read_len == 4 {
                    let raw_errno = i32::from_ne_bytes(err_buf);
                    let mut child_guard = Child::Active(child);
                    child_guard.kill_and_reap();
                    let io_err = std::io::Error::from_raw_os_error(raw_errno);
                    bail!(
                        "shell program `{program}` failed to launch ({io_err}; command not found or exited with 127)"
                    );
                }

                // Non‑blocking so reads return EAGAIN when the kernel buffer
                // drains rather than blocking the scheduler loop.
                let raw_flags = fcntl::fcntl(&fd, fcntl::F_GETFL)?;
                let flags = OFlag::from_bits_retain(raw_flags) | OFlag::O_NONBLOCK;
                fcntl::fcntl(&fd, fcntl::F_SETFL(flags))?;

                Ok((Self(fd), Child::Active(child)))
            }
        }
    }

    pub fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }

    pub fn try_clone(&self) -> Result<Self> {
        let fd = self
            .0
            .try_clone()
            .context("failed to clone PTY master fd")?;
        Ok(Self(fd))
    }

    /// Drain currently available PTY output into the terminal's VT parser
    /// (up to `MAX_DRAIN_BYTES_PER_TICK` so continuous floods cannot starve
    /// frame deadlines or scheduled events).
    pub fn drain_into(&self, term: &mut Terminal<'_>) -> Result<(), PtyError> {
        self.drain_into_with_tap(term, None)
    }

    /// Like [`Self::drain_into`], optionally teeing every raw byte read from
    /// the PTY master into `raw_tap`.
    pub fn drain_into_with_tap(
        &self,
        term: &mut Terminal<'_>,
        mut raw_tap: Option<&mut dyn Write>,
    ) -> Result<(), PtyError> {
        let mut buf = [0u8; 8192];
        let mut drained = 0usize;
        while drained < MAX_DRAIN_BYTES_PER_TICK {
            match nix::unistd::read(&self.0, &mut buf) {
                Ok(0) => return Err(PtyError::EndOfStream),
                Ok(n) => {
                    let chunk = &buf[..n];
                    term.vt_write(chunk);
                    if let Some(tap) = raw_tap.as_mut() {
                        let _ = tap.write_all(chunk);
                    }
                    drained += n;
                }
                Err(Errno::EAGAIN) => return Ok(()),
                Err(Errno::EINTR) => continue,
                Err(Errno::EIO) => return Err(PtyError::EndOfStream),
                Err(e) => return Err(PtyError::Other(e)),
            }
        }
        Ok(())
    }

    /// Write `data` to the PTY master, polling briefly on `EAGAIN` so bursts
    /// exceeding macOS's 1024-byte `TTYHOG` queue aren't silently truncated.
    pub fn write(&self, mut data: &[u8]) {
        while !data.is_empty() {
            match nix::unistd::write(&self.0, data) {
                Ok(0) => break,
                Ok(n) => data = &data[n..],
                Err(Errno::EINTR) => continue,
                Err(Errno::EAGAIN) => {
                    let mut pfd = [PollFd::new(self.0.as_fd(), PollFlags::POLLOUT)];
                    match poll(&mut pfd, PollTimeout::from(50u16)) {
                        Ok(0) => break,
                        Ok(_) => continue,
                        Err(Errno::EINTR) => continue,
                        Err(_) => break,
                    }
                }
                Err(_) => break,
            }
        }
    }

    pub fn resize(&self, size: PtySize) {
        nix::ioctl_write_ptr_bad!(tiocswinsz, nix::libc::TIOCSWINSZ, Winsize);
        let ws = size.to_winsize();
        let _ = unsafe { tiocswinsz(self.0.as_raw_fd(), &ws) };
    }
}

fn default_shell_path() -> PathBuf {
    match std::env::var_os("SHELL") {
        Some(s) if !s.is_empty() => PathBuf::from(s),
        _ => match nix::unistd::User::from_uid(nix::unistd::getuid()) {
            Ok(Some(user)) => user.shell,
            _ => PathBuf::from("/bin/sh"),
        },
    }
}

fn command_arg0(program: impl AsRef<std::ffi::OsStr>) -> OsString {
    PathBuf::from(program.as_ref())
        .file_name()
        .map(|s| s.to_owned())
        .unwrap_or_else(|| program.as_ref().to_owned())
}

fn parse_shell_command(input: &str) -> Result<Vec<String>> {
    shell_words::split(input).with_context(|| format!("invalid shell command: `{input}`"))
}

/// Observed termination status of the spawned PTY child shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChildExitStatus {
    /// Child exited normally with an exit code.
    Exited { code: i32 },
    /// Child was terminated by a signal (e.g. `SIGSEGV = 11`).
    Signaled { signal: i32 },
    /// Child was still running when the tape finished and was terminated by `evp`.
    KilledByEvp,
}

/// Lifecycle wrapper that ensures we terminate the entire PTY process group and
/// reap the child on drop.
pub enum Child {
    Active(Pid),
    Reaped,
}

impl Child {
    /// Non-blocking check for whether the child has already terminated.
    /// If it has, reaps it (and sends `SIGKILL` to its process group so no
    /// background descendants survive) and returns its exit status.
    pub fn try_reap(&mut self) -> Option<ChildExitStatus> {
        let Child::Active(pid) = *self else {
            return None;
        };
        loop {
            match wait::waitpid(pid, Some(wait::WaitPidFlag::WNOHANG)) {
                Ok(wait::WaitStatus::Exited(_, code)) => {
                    std::mem::forget(std::mem::replace(self, Child::Reaped));
                    let _ = signal::killpg(pid, signal::Signal::SIGKILL);
                    return Some(ChildExitStatus::Exited { code });
                }
                Ok(wait::WaitStatus::Signaled(_, sig, _)) => {
                    std::mem::forget(std::mem::replace(self, Child::Reaped));
                    let _ = signal::killpg(pid, signal::Signal::SIGKILL);
                    return Some(ChildExitStatus::Signaled { signal: sig as i32 });
                }
                Ok(wait::WaitStatus::StillAlive) | Ok(_) => return None,
                Err(Errno::EINTR) => continue,
                Err(_) => {
                    std::mem::forget(std::mem::replace(self, Child::Reaped));
                    return None;
                }
            }
        }
    }

    /// Wait briefly for a child whose PTY slave just closed (`EndOfStream`) to
    /// finish transitioning to a zombie so we observe its true exit code /
    /// signal, falling back to [`Self::kill_and_reap`] if it does not exit
    /// within `grace`.
    pub fn reap_after_eof(&mut self, grace: Duration) -> ChildExitStatus {
        let deadline = Instant::now() + grace;
        loop {
            if let Some(status) = self.try_reap() {
                return status;
            }
            if Instant::now() >= deadline {
                return self.kill_and_reap();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn kill_and_reap(&mut self) -> ChildExitStatus {
        if let Child::Active(pid) = *self {
            // If the child already exited on its own before we kill it,
            // preserve that exit status instead of reporting `KilledByEvp`.
            if let Some(status) = self.try_reap() {
                return status;
            }
            // Replace `*self` with `Reaped` and forget the previous `Active`
            // value so overwriting `*self` does not recursively invoke `Drop`.
            std::mem::forget(std::mem::replace(self, Child::Reaped));
            // `forkpty` makes `pid` the session and process-group leader; kill
            // the process group first so child commands spawned by the shell
            // do not survive as orphans holding the slave PTY open.
            let _ = signal::killpg(pid, signal::Signal::SIGKILL);
            let _ = signal::kill(pid, signal::Signal::SIGKILL);
            loop {
                match wait::waitpid(pid, None) {
                    Ok(wait::WaitStatus::Exited(_, code)) => {
                        return ChildExitStatus::Exited { code };
                    }
                    Ok(wait::WaitStatus::Signaled(_, sig, _)) if sig != signal::Signal::SIGKILL => {
                        return ChildExitStatus::Signaled { signal: sig as i32 };
                    }
                    Ok(_) => return ChildExitStatus::KilledByEvp,
                    Err(Errno::EINTR) => continue,
                    Err(_) => return ChildExitStatus::KilledByEvp,
                }
            }
        }
        ChildExitStatus::KilledByEvp
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.kill_and_reap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_shell_command_handles_shell_forms() {
        assert_eq!(
            parse_shell_command("bash").unwrap(),
            vec!["bash".to_string()]
        );
        assert_eq!(
            parse_shell_command("/bin/bash").unwrap(),
            vec!["/bin/bash".to_string()]
        );
        assert_eq!(
            parse_shell_command("bash --norc").unwrap(),
            vec!["bash".to_string(), "--norc".to_string()]
        );
        assert_eq!(
            parse_shell_command("bash --rcfile somefile.rc").unwrap(),
            vec![
                "bash".to_string(),
                "--rcfile".to_string(),
                "somefile.rc".to_string()
            ]
        );
        assert_eq!(
            parse_shell_command("fish").unwrap(),
            vec!["fish".to_string()]
        );
        assert_eq!(parse_shell_command("sh").unwrap(), vec!["sh".to_string()]);
        assert_eq!(
            parse_shell_command("/bin/sh").unwrap(),
            vec!["/bin/sh".to_string()]
        );
    }

    #[test]
    fn test_pty_spawn_sets_utf8_locale_if_missing() {
        let (pty, _child) = Pty::spawn(
            Some("printenv LANG"),
            &[],
            PtySize {
                cols: 80,
                rows: 24,
                px_w: 640,
                px_h: 380,
            },
            false,
        )
        .unwrap();

        let mut buf = [0u8; 1024];
        let mut output = String::new();
        let mut attempts = 0;
        loop {
            match nix::unistd::read(pty.as_fd(), &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    output.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                Err(nix::errno::Errno::EAGAIN) => {
                    attempts += 1;
                    if attempts > 100 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }

        assert!(!output.is_empty());
        let val = output.trim();
        assert!(val.to_lowercase().contains("utf-8") || val.to_lowercase().contains("utf8"));
    }

    #[test]
    fn test_mimic_vhs_validation() {
        let size = PtySize {
            cols: 80,
            rows: 24,
            px_w: 640,
            px_h: 380,
        };

        let res = Pty::spawn(Some("bash --norc"), &[], size, true);
        match res {
            Err(e) => assert!(e.to_string().contains("more than one word")),
            _ => panic!("Expected error, got Ok"),
        }

        let res = Pty::spawn(Some("unknown_shell_xyz"), &[], size, true);
        match res {
            Err(e) => assert!(e.to_string().contains("invalid shell")),
            _ => panic!("Expected error, got Ok"),
        }

        let res = Pty::spawn(Some("bash"), &[], size, true);
        assert!(res.is_ok());
    }
}
