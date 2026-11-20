use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};

use crate::ui::{ChildCommand, ChildPurpose, Ui};

static NO_CONSOLE_WINDOW: AtomicBool = AtomicBool::new(false);

/// Called once by GUI front ends (the desktop app): on Windows every child process the
/// engine starts then gets `CREATE_NO_WINDOW`, so git/gh/docker do not flash console
/// windows. Off by default, so the CLI behaves exactly as before.
pub fn hide_console_windows(hide: bool) {
    NO_CONSOLE_WINDOW.store(hide, Ordering::Relaxed);
}

/// `Command::new(program)` plus the front end's console-window policy. Every process the
/// engine starts goes through here.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    if NO_CONSOLE_WINDOW.load(Ordering::Relaxed) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

pub fn ensure_installed(program: &str) -> Result<()> {
    let result = command(program).arg("--version").output();
    match result {
        Ok(output) if output.status.success() => Ok(()),
        _ => bail!(
            "Missing required tool: {program}. Install it and ensure it is in PATH (see README)."
        ),
    }
}

pub fn output(program: &str, args: &[&str], cwd: Option<&Path>) -> Result<Output> {
    let mut child = command(program);
    child.args(args);
    if let Some(path) = cwd {
        child.current_dir(path);
    }
    child
        .output()
        .with_context(|| format!("Could not start {program}. Is it installed and in PATH?"))
}

/// Like [`output`] with `stdin` written to the child (never part of argv).
pub fn output_with_stdin(program: &str, args: &[String], stdin: &[u8]) -> Result<Output> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = command(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Could not start {program}. Is it installed and in PATH?"))?;
    if let Some(mut pipe) = child.stdin.take() {
        let _ = pipe.write_all(stdin);
    }
    Ok(child.wait_with_output()?)
}

pub fn capture(program: &str, args: &[&str], cwd: Option<&Path>) -> Result<String> {
    let result = output(program, args, cwd)?;
    if !result.status.success() {
        bail!(
            "{program} exited with {}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&result.stdout).trim().to_owned())
}

pub fn succeeded(program: &str, args: &[&str], cwd: Option<&Path>) -> Result<bool> {
    Ok(output(program, args, cwd)?.status.success())
}

/// Run a child process whose output the user should see, through the front end's
/// [`Ui::run_child`] hook (the CLI inherits the terminal). Fails on a non-zero exit.
pub fn run(ui: &dyn Ui, command: &ChildCommand) -> Result<()> {
    let status = ui
        .run_child(command)
        .with_context(|| format!("Could not run {}", command.program))?;
    if !status.success() {
        bail!("{} failed with exit status {status}", command.program);
    }
    Ok(())
}

/// Shorthand for [`run`] with a fresh [`ChildCommand`].
pub fn interactive(
    ui: &dyn Ui,
    purpose: ChildPurpose,
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
) -> Result<()> {
    run(ui, &ChildCommand::new(purpose, program, args).cwd(cwd))
}
