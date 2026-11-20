//! The boundary between the engine and a front end (CLI, desktop app, tests).
//!
//! Core operations never print, prompt or exit. They take `&dyn Ui` and:
//! - report progress, notes and warnings through [`Ui::event`],
//! - ask every yes/no question through [`Ui::confirm`],
//! - run child processes whose output the user should see (git commit/push, `gh auth
//!   login`, `gh run watch`, local CI builds) through [`Ui::run_child`].

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard, mpsc};

use serde::Serialize;

use crate::pipeline::PinStatus;
use crate::scan::{Finding, ScannerRun};
use crate::types::{Target, Visibility};

/// Long-running phases, for spinners / progress lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    /// `git add -A` plus the sensitive-filename review.
    Stage,
    /// Built-in secret scan of staged files.
    SecretScanStaged,
    Commit,
    Fetch,
    /// gitleaks scan of the commits about to be pushed.
    SecretScanHistory,
    Push,
    CreateRepository,
    /// One scanner run of `gitpilot scan` (label = "category/tool").
    Scanner,
    /// One step of the local CI plan (label = "Name: command").
    LocalCi,
    /// Writing a new project's template / GitPilot files (`project new`).
    Scaffold,
    /// An official project generator such as create-next-app (streamed, cancellable).
    Generator,
    /// Creating the `gitpilot/setup` branch for an import pull request.
    Branch,
    /// `gh pr create`.
    PullRequest,
    /// `gh pr merge`.
    Merge,
    /// SSH to a connected server (test, runner install, deploy key).
    Server,
    /// GitHub-side environment setup (environment, secrets, variables).
    Environment,
    /// Merge or rebase of a base branch into the current branch (and continue / abort).
    Update,
    /// Docker Desktop: build, start, stop a project on this PC.
    Docker,
    /// `git rm --cached` + `.gitignore` rules (Stop tracking).
    Untrack,
}

/// Where a secret-gate scan looked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretScope {
    StagedFiles,
    UnpushedCommits,
}

/// One step of a local CI plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CiStepPlan {
    pub name: String,
    pub command: String,
}

/// Everything the engine reports while it works. Serializable so an app can forward it
/// to a web view unchanged.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    StepStarted {
        kind: StepKind,
        label: String,
    },
    StepFinished {
        kind: StepKind,
        label: String,
        ok: bool,
    },
    /// Normal progress text (CLI: stdout).
    Info {
        message: String,
    },
    /// Important note that is not a warning (CLI: stderr, no prefix).
    Notice {
        message: String,
    },
    /// Something the user should look at (CLI: stderr, "WARNING: " prefix).
    Warning {
        message: String,
    },
    /// Files in the index after staging. Empty = nothing new to commit.
    StagedFiles {
        files: Vec<String>,
    },
    /// GitPilot removed the files it staged again (cancel or failed gate).
    Unstaged,
    /// Secret-gate findings (all of them; `blocking` = how many are HIGH or above).
    SecretFindings {
        scope: SecretScope,
        findings: Vec<Finding>,
        blocking: usize,
    },
    /// One scanner finished (or was skipped / failed).
    ScannerStatus {
        run: ScannerRun,
    },
    /// Action pin state after `pipeline init` / `pipeline pin` resolution.
    ActionPins {
        pins: Vec<PinStatus>,
    },
    /// Shown before the publish confirmation.
    PublishPlan {
        account: String,
        repository: String,
        source: PathBuf,
        visibility: Visibility,
    },
    /// Shown before the deploy confirmation.
    DeployPlan {
        repository: String,
        target: Target,
        git_ref: String,
    },
    /// Shown before the local CI confirmation.
    LocalCiPlan {
        project: String,
        static_site: bool,
        steps: Vec<CiStepPlan>,
    },
    /// An import pull request was opened (`project import`).
    PullRequestOpened {
        number: u64,
        url: String,
    },
    /// A line of output from a child process run by the default (captured) `run_child`.
    ChildOutput {
        program: String,
        line: String,
        stderr: bool,
    },
}

/// What a confirmation is about, so an app can style it (e.g. red for PUBLIC/production).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmKind {
    /// Commit staged changes and push (`push`, wizard).
    CommitAndPush,
    /// Commit staged files, create the GitHub repository and push (`publish`).
    Publish,
    /// Separate deliberate confirmation for a PUBLIC repository (never skipped by --yes).
    PublicRepository,
    /// Add an origin remote (`repo link`, never skipped).
    LinkOrigin,
    /// Trigger a deployment workflow (never skipped).
    Deploy(Target),
    /// Execute project build scripts locally (`pipeline run`).
    LocalCi,
    /// Squash-merge GitPilot's setup pull request into the default branch (only offered
    /// when its checks are green; never skipped by `--yes`).
    MergePr,
    /// Trigger a deploy to a named environment (never skipped). Production-like names
    /// are shown in red by front ends.
    DeployEnvironment,
    /// Stop tracking files (`git rm --cached` + `.gitignore`) and commit that.
    StopTracking,
    /// Delete a local branch copy (merged on GitHub / deleted remotely).
    DeleteBranch,
    /// `git push --force-with-lease` of a rebased feature branch (never main/develop).
    ForcePush,
    /// Build and run the project with Docker on this PC (runs its build scripts).
    LocalDeploy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Confirmation {
    pub kind: ConfirmKind,
    pub prompt: String,
    /// Answer suggested to the user. Always `false` today.
    pub default: bool,
}

/// Why a child process is run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildPurpose {
    /// `gh auth login/switch/logout/setup-git`: may need a browser and the user's terminal.
    Auth,
    /// `gh run watch`: long-running live view.
    Watch,
    /// git operations whose output the user should see.
    Git,
    /// Other `gh` calls whose output is shown as-is (repo list/view/create/clone, runs).
    GitHub,
    /// Local CI build/test step or virtualenv creation.
    LocalCi,
    /// A project generator (create-next-app) run for `project new`.
    Generator,
    /// `ssh` to a connected server (runner installation, visible output).
    Server,
}

/// A child process the engine wants to run with user-visible output.
#[derive(Debug, Clone, Serialize)]
pub struct ChildCommand {
    pub purpose: ChildPurpose,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// True when the process may read from the user (login prompts, live watch).
    pub interactive: bool,
    /// Bytes written to the child's stdin, which is then closed (remote scripts for
    /// `ssh ... sh -s`, keys for `gh secret set`). Never serialized: it may hold a
    /// short-lived token or a private key, so it must not reach events or logs.
    #[serde(skip)]
    pub stdin: Option<StdinBytes>,
}

/// Child stdin bytes; `Debug` never shows them.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct StdinBytes(pub Vec<u8>);

impl std::fmt::Debug for StdinBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{} bytes redacted>", self.0.len())
    }
}

impl std::ops::Deref for StdinBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl ChildCommand {
    pub fn new(purpose: ChildPurpose, program: &str, args: &[&str]) -> Self {
        Self {
            purpose,
            program: program.to_owned(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            cwd: None,
            env: Vec::new(),
            interactive: matches!(purpose, ChildPurpose::Auth | ChildPurpose::Watch),
            stdin: None,
        }
    }

    /// Feed `bytes` to the child's stdin (see [`ChildCommand::stdin`]).
    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(StdinBytes(bytes.into()));
        self
    }

    pub fn cwd(mut self, cwd: Option<&std::path::Path>) -> Self {
        self.cwd = cwd.map(std::path::Path::to_path_buf);
        self
    }

    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_owned(), value.to_owned()));
        self
    }

    /// A `std::process::Command` with program, args, cwd and env applied (stdio untouched).
    pub fn to_command(&self) -> Command {
        let mut command = crate::process::command(&self.program);
        command.args(&self.args);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        for (k, v) in &self.env {
            command.env(k, v);
        }
        command
    }

    /// Run attached to this process's terminal (what the CLI does). With
    /// [`ChildCommand::stdin`] set, stdin gets those bytes instead of the terminal.
    pub fn run_inherited(&self) -> std::io::Result<ExitStatus> {
        let Some(bytes) = &self.stdin else {
            return self
                .to_command()
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status();
        };
        let mut child = self
            .to_command()
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?;
        if let Some(mut pipe) = child.stdin.take() {
            let _ = pipe.write_all(bytes);
        }
        child.wait()
    }

    /// Run with captured output (stdin closed). Every line of stdout/stderr is passed to
    /// `sink(line, is_stderr)` while the process runs, in arrival order.
    pub fn run_captured(&self, sink: &mut dyn FnMut(String, bool)) -> std::io::Result<ExitStatus> {
        self.run_streaming(self.stdin.as_deref(), sink)
    }

    /// Like [`run_captured`](Self::run_captured), but when `stdin` is given it is written to
    /// the child's stdin, which is then closed (e.g. a newline for "Press Enter" prompts).
    /// Lines are delivered as soon as the child writes them, not after it exits.
    pub fn run_streaming(
        &self,
        stdin: Option<&[u8]>,
        sink: &mut dyn FnMut(String, bool),
    ) -> std::io::Result<ExitStatus> {
        self.run_streaming_until(stdin, sink, &|| false)
    }

    /// [`run_streaming`](Self::run_streaming) that kills the child as soon as `cancelled()`
    /// returns true (checked every 100 ms while it runs), e.g. a GUI "Cancel" button.
    pub fn run_streaming_until(
        &self,
        stdin: Option<&[u8]>,
        sink: &mut dyn FnMut(String, bool),
        cancelled: &dyn Fn() -> bool,
    ) -> std::io::Result<ExitStatus> {
        let mut child = self
            .to_command()
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
            // A child that never reads stdin may close it early; that is not an error here.
            let _ = pipe.write_all(bytes);
        }
        let (tx, rx) = mpsc::channel::<(String, bool)>();
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(forward_lines(out, false, tx.clone()));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(forward_lines(err, true, tx.clone()));
        }
        drop(tx);
        // Ends when both pipes are closed (child exited, was killed, or closed its outputs).
        let mut killed = false;
        loop {
            match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok((line, is_stderr)) => sink(line, is_stderr),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !killed && cancelled() {
                        killed = true;
                        let _ = child.kill();
                        // Grandchildren (e.g. under `cmd /C`) may keep the pipes open:
                        // do not wait for them; the reader threads end on their own.
                        while let Ok((line, is_stderr)) = rx.try_recv() {
                            sink(line, is_stderr);
                        }
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !killed {
            for reader in readers {
                let _ = reader.join();
            }
        }
        child.wait()
    }
}

/// Read `pipe` line by line on a helper thread and send each line (CR/LF trimmed,
/// invalid UTF-8 replaced) to `tx`.
fn forward_lines<R: Read + Send + 'static>(
    pipe: R,
    is_stderr: bool,
    tx: mpsc::Sender<(String, bool)>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    while matches!(buffer.last(), Some(b'\n' | b'\r')) {
                        buffer.pop();
                    }
                    let line = String::from_utf8_lossy(&buffer).into_owned();
                    if tx.send((line, is_stderr)).is_err() {
                        break;
                    }
                }
            }
        }
    })
}

/// Front-end callbacks used by every engine operation.
///
/// `Send + Sync` so a front end can run engine operations on worker threads (the desktop
/// app runs every long operation off its main thread).
pub trait Ui: Send + Sync {
    /// Progress, notes, warnings and structured intermediate results.
    fn event(&self, event: Event);

    /// Ask a yes/no question. Returning `false` cancels the operation.
    fn confirm(&self, confirmation: &Confirmation) -> bool;

    /// Run a child process whose output the user should see. The default captures its
    /// output (stdin closed) and forwards each line as [`Event::ChildOutput`] while the
    /// process runs; the CLI
    /// overrides this to inherit the terminal so `gh auth login` / `gh run watch` work.
    fn run_child(&self, command: &ChildCommand) -> std::io::Result<ExitStatus> {
        command.run_captured(&mut |line, stderr| {
            self.event(Event::ChildOutput {
                program: command.program.clone(),
                line,
                stderr,
            })
        })
    }
}

/// A `Ui` that records everything and answers confirmations from a script.
/// Used by the engine's tests; also handy for front-end tests.
#[derive(Debug, Default)]
pub struct RecordingUi {
    pub events: Mutex<Vec<Event>>,
    pub confirmations: Mutex<Vec<Confirmation>>,
    pub children: Mutex<Vec<ChildCommand>>,
    /// Answers handed out in order; when exhausted, `default_answer` is used.
    pub answers: Mutex<Vec<bool>>,
    pub default_answer: bool,
}

/// Lock ignoring poisoning (a panicking test thread must not hide the recording).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl RecordingUi {
    /// Answers every confirmation with `answer`.
    pub fn answering(answer: bool) -> Self {
        Self {
            default_answer: answer,
            ..Self::default()
        }
    }

    pub fn events(&self) -> Vec<Event> {
        lock(&self.events).clone()
    }

    pub fn confirmations(&self) -> Vec<Confirmation> {
        lock(&self.confirmations).clone()
    }

    pub fn children(&self) -> Vec<ChildCommand> {
        lock(&self.children).clone()
    }

    pub fn warnings(&self) -> Vec<String> {
        lock(&self.events)
            .iter()
            .filter_map(|e| match e {
                Event::Warning { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn has(&self, predicate: impl Fn(&Event) -> bool) -> bool {
        lock(&self.events).iter().any(predicate)
    }
}

impl Ui for RecordingUi {
    fn event(&self, event: Event) {
        lock(&self.events).push(event);
    }

    fn confirm(&self, confirmation: &Confirmation) -> bool {
        lock(&self.confirmations).push(confirmation.clone());
        let mut answers = lock(&self.answers);
        if answers.is_empty() {
            self.default_answer
        } else {
            answers.remove(0)
        }
    }

    fn run_child(&self, command: &ChildCommand) -> std::io::Result<ExitStatus> {
        lock(&self.children).push(command.clone());
        command.run_captured(&mut |line, stderr| {
            self.event(Event::ChildOutput {
                program: command.program.clone(),
                line,
                stderr,
            })
        })
    }
}

/// Small helpers so engine code stays terse.
pub(crate) trait UiExt {
    fn info(&self, message: impl Into<String>);
    fn notice(&self, message: impl Into<String>);
    fn warn(&self, message: impl Into<String>);
    fn step_started(&self, kind: StepKind, label: impl Into<String>);
    fn step_finished(&self, kind: StepKind, label: impl Into<String>, ok: bool);
}

impl UiExt for dyn Ui + '_ {
    fn info(&self, message: impl Into<String>) {
        self.event(Event::Info {
            message: message.into(),
        });
    }
    fn notice(&self, message: impl Into<String>) {
        self.event(Event::Notice {
            message: message.into(),
        });
    }
    fn warn(&self, message: impl Into<String>) {
        self.event(Event::Warning {
            message: message.into(),
        });
    }
    fn step_started(&self, kind: StepKind, label: impl Into<String>) {
        self.event(Event::StepStarted {
            kind,
            label: label.into(),
        });
    }
    fn step_finished(&self, kind: StepKind, label: impl Into<String>, ok: bool) {
        self.event(Event::StepFinished {
            kind,
            label: label.into(),
            ok,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn assert_send_sync<T: Send + Sync + ?Sized>() {}

    #[test]
    fn ui_is_send_and_sync_and_usable_from_worker_threads() {
        assert_send_sync::<dyn Ui>();
        assert_send_sync::<RecordingUi>();
        let ui = RecordingUi::answering(true);
        let shared: &dyn Ui = &ui;
        std::thread::scope(|scope| {
            for i in 0..4 {
                scope.spawn(move || {
                    shared.event(Event::Info {
                        message: format!("worker {i}"),
                    });
                    assert!(shared.confirm(&Confirmation {
                        kind: ConfirmKind::LocalCi,
                        prompt: "Run?".into(),
                        default: false,
                    }));
                });
            }
        });
        assert_eq!(ui.events().len(), 4);
        assert_eq!(ui.confirmations().len(), 4);
    }

    /// Prints "first", "err1" (stderr), waits ~1-2 s, prints "second".
    fn slow_child() -> ChildCommand {
        if cfg!(windows) {
            ChildCommand::new(
                ChildPurpose::LocalCi,
                "cmd",
                &[
                    "/C",
                    "echo first& echo err1 1>&2& ping -n 3 127.0.0.1 >nul& echo second",
                ],
            )
        } else {
            ChildCommand::new(
                ChildPurpose::LocalCi,
                "sh",
                &["-c", "echo first; echo err1 >&2; sleep 1; echo second"],
            )
        }
    }

    #[test]
    fn run_child_streams_lines_while_the_process_runs() {
        let mut lines: Vec<(String, bool, Instant)> = Vec::new();
        let status = slow_child()
            .run_captured(&mut |line, stderr| lines.push((line, stderr, Instant::now())))
            .unwrap();
        assert!(status.success());
        let find = |text: &str| {
            lines
                .iter()
                .position(|(l, _, _)| l.trim() == text)
                .unwrap_or_else(|| panic!("missing {text:?} in {lines:?}"))
        };
        let (first, err, second) = (find("first"), find("err1"), find("second"));
        assert!(first < second, "stdout order kept: {lines:?}");
        assert!(!lines[first].1 && lines[err].1 && !lines[second].1);
        // Delivered before the child slept and exited, not all at once afterwards.
        let gap = lines[second].2.duration_since(lines[first].2);
        assert!(gap >= Duration::from_millis(500), "gap {gap:?}");
    }

    #[test]
    fn default_run_child_emits_child_output_events_in_order() {
        let ui = DefaultUi(RecordingUi::default());
        let status = ui.run_child(&slow_child()).unwrap();
        assert!(status.success());
        let stdout: Vec<String> =
            ui.0.events()
                .into_iter()
                .filter_map(|e| match e {
                    Event::ChildOutput {
                        line,
                        stderr: false,
                        ..
                    } => Some(line.trim().to_owned()),
                    _ => None,
                })
                .collect();
        assert_eq!(stdout, vec!["first", "second"]);
    }

    /// Uses the trait's default `run_child`.
    struct DefaultUi(RecordingUi);
    impl Ui for DefaultUi {
        fn event(&self, event: Event) {
            self.0.event(event);
        }
        fn confirm(&self, confirmation: &Confirmation) -> bool {
            self.0.confirm(confirmation)
        }
    }

    #[test]
    fn run_streaming_until_kills_a_cancelled_child() {
        let command = if cfg!(windows) {
            ChildCommand::new(
                ChildPurpose::Auth,
                "cmd",
                &["/C", "echo waiting& ping -n 30 127.0.0.1 >nul"],
            )
        } else {
            ChildCommand::new(
                ChildPurpose::Auth,
                "sh",
                &["-c", "echo waiting; exec sleep 30"],
            )
        };
        let start = Instant::now();
        let mut seen = Vec::new();
        let status = command
            .run_streaming_until(None, &mut |line, _| seen.push(line), &|| {
                start.elapsed() > Duration::from_millis(300)
            })
            .unwrap();
        assert!(!status.success());
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(seen.first().map(|l| l.trim()), Some("waiting"));
    }

    #[test]
    fn run_streaming_writes_stdin_then_closes_it() {
        let command = if cfg!(windows) {
            ChildCommand::new(ChildPurpose::Auth, "cmd", &["/C", "more"])
        } else {
            ChildCommand::new(ChildPurpose::Auth, "cat", &[])
        };
        let mut out = Vec::new();
        let status = command
            .run_streaming(Some(b"hello\n"), &mut |line, _| out.push(line))
            .unwrap();
        assert!(status.success());
        assert!(out.iter().any(|l| l.trim() == "hello"), "{out:?}");
    }
}
