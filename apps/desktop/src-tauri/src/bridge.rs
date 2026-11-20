//! `TauriUi`: the engine's [`Ui`] for the desktop app.
//!
//! - every engine [`Event`] is emitted as `gitpilot://event` `{opId, event}`;
//! - a confirmation is emitted as `gitpilot://confirm` `{id, opId, confirmation,
//!   timeoutSecs}` and the worker thread blocks until the web view answers with the
//!   `confirm_answer` command (no answer within the timeout = "no" = cancel);
//! - child processes stream their output line by line as `ChildOutput` events;
//!   `gh auth login --web` runs without a terminal: the one-time code is emitted as
//!   `gitpilot://auth` and the device page is opened in the browser.
//!
//! The bridge is generic over [`EventSink`] so it can be unit-tested without a window.

use std::collections::HashMap;
use std::io;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use gitpilot_core::editor;
use gitpilot_core::ui::{ChildCommand, ChildPurpose, Confirmation, Event, Ui};
use serde::Serialize;
use serde_json::{Value, json};

pub const EVENT_CHANNEL: &str = "gitpilot://event";
pub const CONFIRM_CHANNEL: &str = "gitpilot://confirm";
pub const CONFIRM_CLOSED_CHANNEL: &str = "gitpilot://confirm-closed";
pub const AUTH_CHANNEL: &str = "gitpilot://auth";

/// GitHub's device-login page (opened for `gh auth login --web`; never taken from output).
pub const DEVICE_LOGIN_URL: &str = "https://github.com/login/device";

/// How long a confirmation waits for the user before it counts as "no".
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Where events go (the Tauri `AppHandle` in the app, a recorder in tests).
pub trait EventSink: Send + Sync + 'static {
    fn emit_json(&self, channel: &str, payload: Value);
}

impl<R: tauri::Runtime> EventSink for tauri::AppHandle<R> {
    fn emit_json(&self, channel: &str, payload: Value) {
        use tauri::Emitter;
        // A closed window is not an engine error.
        let _ = self.emit(channel, payload);
    }
}

/// Payload of [`EVENT_CHANNEL`].
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventEnvelope<'a> {
    pub op_id: &'a str,
    pub event: &'a Event,
}

/// Open confirmations waiting for the web view.
#[derive(Debug, Default)]
pub struct Confirmations {
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::Sender<bool>>>,
}

impl Confirmations {
    fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<u64, mpsc::Sender<bool>>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Emit the question and block the calling (worker) thread until it is answered.
    pub fn ask(
        &self,
        sink: &dyn EventSink,
        op_id: &str,
        confirmation: &Confirmation,
        timeout: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> bool {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::channel();
        self.pending().insert(id, tx);
        sink.emit_json(
            CONFIRM_CHANNEL,
            json!({
                "id": id,
                "opId": op_id,
                "confirmation": confirmation,
                "timeoutSecs": timeout.as_secs(),
            }),
        );
        let deadline = std::time::Instant::now() + timeout;
        let answer = loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break Err("timeout");
            }
            match rx.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok(accepted) => break Ok(accepted),
                Err(mpsc::RecvTimeoutError::Disconnected) => break Err("closed"),
                Err(mpsc::RecvTimeoutError::Timeout) if cancelled() => break Err("cancelled"),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        self.pending().remove(&id);
        match answer {
            Ok(accepted) => accepted,
            Err(reason) => {
                // Timed out, cancelled or closing: treat as "no" and close the modal.
                sink.emit_json(
                    CONFIRM_CLOSED_CHANNEL,
                    json!({ "id": id, "reason": reason }),
                );
                false
            }
        }
    }

    /// Answer from the web view. Returns false when no such question is open.
    pub fn answer(&self, id: u64, accepted: bool) -> bool {
        match self.pending().remove(&id) {
            Some(tx) => tx.send(accepted).is_ok(),
            None => false,
        }
    }

    pub fn open_count(&self) -> usize {
        self.pending().len()
    }
}

/// Cancel flags of running operations, by op id (the web view's Cancel button).
#[derive(Debug, Default)]
pub struct Cancels {
    flags: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl Cancels {
    fn flags(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<AtomicBool>>> {
        self.flags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn register(&self, op_id: &str, flag: Arc<AtomicBool>) {
        self.flags().insert(op_id.to_owned(), flag);
    }

    fn remove(&self, op_id: &str) {
        self.flags().remove(op_id);
    }

    /// Request cancellation. Returns false when no such operation is running.
    pub fn cancel(&self, op_id: &str) -> bool {
        match self.flags().get(op_id) {
            Some(flag) => {
                flag.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    pub fn running(&self) -> usize {
        self.flags().len()
    }
}

/// Facts parsed from `gh auth login --web` output.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct AuthPrompt {
    pub code: Option<String>,
    pub opens_browser: bool,
}

/// "! First copy your one-time code: ABCD-1234" / "Open this URL to continue in your
/// web browser: https://github.com/login/device" / "Press Enter to open github.com ...".
pub fn parse_auth_line(line: &str) -> AuthPrompt {
    static CODE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let code = CODE
        .get_or_init(|| regex::Regex::new(r"one-time code:\s*([A-Z0-9]{4}-[A-Z0-9]{4})").unwrap())
        .captures(line)
        .map(|c| c[1].to_owned());
    let lower = line.to_ascii_lowercase();
    AuthPrompt {
        code,
        opens_browser: lower.contains("github.com/login/device") || lower.contains("press enter"),
    }
}

/// The engine `Ui` of one app operation.
pub struct TauriUi<S: EventSink> {
    sink: Arc<S>,
    op_id: String,
    confirmations: Arc<Confirmations>,
    confirm_timeout: Duration,
    cancel: Arc<AtomicBool>,
    cancels: Option<Arc<Cancels>>,
    /// Opens URLs (the default browser in the app; recorded in tests).
    open_url: Box<dyn Fn(&str) + Send + Sync>,
}

impl<S: EventSink> TauriUi<S> {
    pub fn new(sink: Arc<S>, op_id: impl Into<String>, confirmations: Arc<Confirmations>) -> Self {
        Self {
            sink,
            op_id: op_id.into(),
            confirmations,
            confirm_timeout: CONFIRM_TIMEOUT,
            cancel: Arc::default(),
            cancels: None,
            open_url: Box::new(|url| {
                let _ = editor::open_url(url);
            }),
        }
    }

    /// Register this operation so `Cancels::cancel(op_id)` stops it (child processes
    /// are killed, an open confirmation counts as "no"). Unregistered on drop.
    pub fn cancellable(mut self, cancels: Arc<Cancels>) -> Self {
        cancels.register(&self.op_id, self.cancel.clone());
        self.cancels = Some(cancels);
        self
    }

    pub fn was_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn with_confirm_timeout(mut self, timeout: Duration) -> Self {
        self.confirm_timeout = timeout;
        self
    }

    pub fn with_url_opener(mut self, opener: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.open_url = Box::new(opener);
        self
    }

    fn child_line(&self, program: &str, line: String, stderr: bool) {
        self.event(Event::ChildOutput {
            program: program.to_owned(),
            line,
            stderr,
        });
    }
}

impl<S: EventSink> Drop for TauriUi<S> {
    fn drop(&mut self) {
        if let Some(cancels) = &self.cancels {
            cancels.remove(&self.op_id);
        }
    }
}

impl<S: EventSink> Ui for TauriUi<S> {
    fn event(&self, event: Event) {
        let payload = serde_json::to_value(EventEnvelope {
            op_id: &self.op_id,
            event: &event,
        })
        .unwrap_or_else(|e| json!({ "opId": self.op_id, "event": { "type": "warning", "message": e.to_string() } }));
        self.sink.emit_json(EVENT_CHANNEL, payload);
    }

    fn confirm(&self, confirmation: &Confirmation) -> bool {
        self.confirmations.ask(
            &*self.sink,
            &self.op_id,
            confirmation,
            self.confirm_timeout,
            &|| self.was_cancelled(),
        )
    }

    fn run_child(&self, command: &ChildCommand) -> io::Result<ExitStatus> {
        match command.purpose {
            // The app shows runs by polling `pipeline::runs`; there is no terminal to watch in.
            ChildPurpose::Watch => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "live watch is shown on the Actions screen",
            )),
            ChildPurpose::Auth => {
                let browser_opened = AtomicBool::new(false);
                // A newline answers gh's "Press Enter to open github.com in your browser"
                // when it believes it has a terminal; without one it never reads stdin.
                let stop = || self.was_cancelled();
                let mut on_line = |line: String, stderr: bool| {
                    let prompt = parse_auth_line(&line);
                    if let Some(code) = &prompt.code {
                        self.sink.emit_json(
                            AUTH_CHANNEL,
                            json!({ "opId": self.op_id, "code": code, "url": DEVICE_LOGIN_URL }),
                        );
                    }
                    if prompt.opens_browser && !browser_opened.swap(true, Ordering::Relaxed) {
                        (self.open_url)(DEVICE_LOGIN_URL);
                    }
                    self.child_line(&command.program, line, stderr);
                };
                command.run_streaming_until(Some(b"\n"), &mut on_line, &stop)
            }
            _ => command.run_streaming_until(
                command.stdin.as_deref(),
                &mut |line, stderr| self.child_line(&command.program, line, stderr),
                &|| self.was_cancelled(),
            ),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use gitpilot_core::ui::{ConfirmKind, StepKind};

    /// Records everything emitted.
    #[derive(Default)]
    pub struct RecordingSink {
        pub emitted: Mutex<Vec<(String, Value)>>,
    }

    impl RecordingSink {
        pub fn on(&self, channel: &str) -> Vec<Value> {
            self.emitted
                .lock()
                .unwrap()
                .iter()
                .filter(|(c, _)| c == channel)
                .map(|(_, v)| v.clone())
                .collect()
        }
    }

    impl EventSink for RecordingSink {
        fn emit_json(&self, channel: &str, payload: Value) {
            self.emitted
                .lock()
                .unwrap()
                .push((channel.to_owned(), payload));
        }
    }

    fn question() -> Confirmation {
        Confirmation {
            kind: ConfirmKind::CommitAndPush,
            prompt: "Commit these staged changes and push?".into(),
            default: false,
        }
    }

    #[test]
    fn events_are_forwarded_with_op_id_and_serde_tags() {
        let sink = Arc::new(RecordingSink::default());
        let ui = TauriUi::new(sink.clone(), "op-7", Arc::default());
        ui.event(Event::StepStarted {
            kind: StepKind::SecretScanStaged,
            label: "Secret scan of staged files".into(),
        });
        ui.event(Event::StagedFiles {
            files: vec!["README.md".into()],
        });
        let events = sink.on(EVENT_CHANNEL);
        assert_eq!(
            events[0],
            json!({"opId": "op-7", "event": {"type": "step_started", "kind": "secret_scan_staged", "label": "Secret scan of staged files"}})
        );
        assert_eq!(events[1]["event"]["type"], "staged_files");
        assert_eq!(events[1]["event"]["files"][0], "README.md");
    }

    #[test]
    fn confirm_blocks_the_worker_until_the_web_view_answers() {
        let sink = Arc::new(RecordingSink::default());
        let confirmations = Arc::new(Confirmations::default());
        let ui = TauriUi::new(sink.clone(), "op-1", confirmations.clone());
        let worker = std::thread::spawn(move || ui.confirm(&question()));
        // Wait for the question to reach the "web view".
        let id = loop {
            if let Some(q) = sink.on(CONFIRM_CHANNEL).first() {
                break q["id"].as_u64().unwrap();
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let q = &sink.on(CONFIRM_CHANNEL)[0];
        assert_eq!(q["opId"], "op-1");
        assert_eq!(q["confirmation"]["kind"], "commit_and_push");
        assert!(!worker.is_finished());
        assert!(!confirmations.answer(id + 100, true), "unknown id");
        assert!(confirmations.answer(id, true));
        assert!(worker.join().unwrap());
        assert_eq!(confirmations.open_count(), 0);
        assert!(!confirmations.answer(id, true), "answered only once");
    }

    #[test]
    fn unanswered_confirm_times_out_as_cancel() {
        let sink = Arc::new(RecordingSink::default());
        let confirmations = Arc::new(Confirmations::default());
        let ui = TauriUi::new(sink.clone(), "op-2", confirmations.clone())
            .with_confirm_timeout(Duration::from_millis(50));
        assert!(!ui.confirm(&question()));
        assert_eq!(confirmations.open_count(), 0);
        let closed = sink.on(CONFIRM_CLOSED_CHANNEL);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0]["reason"], "timeout");
        // A late answer is ignored.
        assert!(!confirmations.answer(closed[0]["id"].as_u64().unwrap(), true));
    }

    #[test]
    fn rejected_confirm_cancels_the_engine_operation() {
        let sink = Arc::new(RecordingSink::default());
        let confirmations = Arc::new(Confirmations::default());
        let ui = TauriUi::new(sink.clone(), "op-3", confirmations.clone());
        let worker = std::thread::spawn(move || {
            gitpilot_core::util::ask(&ui, ConfirmKind::LocalCi, "Run?", false)
        });
        let id = loop {
            if let Some(q) = sink.on(CONFIRM_CHANNEL).first() {
                break q["id"].as_u64().unwrap();
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        confirmations.answer(id, false);
        let err = worker.join().unwrap().unwrap_err();
        assert!(gitpilot_core::error::find::<gitpilot_core::Cancelled>(&err).is_some());
    }

    #[test]
    fn cancel_ends_a_waiting_confirmation_and_unregisters_on_drop() {
        let sink = Arc::new(RecordingSink::default());
        let cancels = Arc::new(Cancels::default());
        let ui = TauriUi::new(sink.clone(), "op-c", Arc::default()).cancellable(cancels.clone());
        assert_eq!(cancels.running(), 1);
        let worker = std::thread::spawn(move || {
            let answer = ui.confirm(&question());
            (answer, ui.was_cancelled())
        });
        while sink.on(CONFIRM_CHANNEL).is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cancels.cancel("op-c"));
        assert!(!cancels.cancel("other"));
        assert_eq!(worker.join().unwrap(), (false, true));
        assert_eq!(sink.on(CONFIRM_CLOSED_CHANNEL)[0]["reason"], "cancelled");
        assert_eq!(cancels.running(), 0, "dropped with the worker");
    }

    #[cfg(unix)]
    #[test]
    fn cancel_kills_a_waiting_gh_login() {
        let sink = Arc::new(RecordingSink::default());
        let cancels = Arc::new(Cancels::default());
        let ui = TauriUi::new(sink.clone(), "op-l", Arc::default())
            .cancellable(cancels.clone())
            .with_url_opener(|_| {});
        let started = std::time::Instant::now();
        let worker = std::thread::spawn(move || {
            ui.run_child(&ChildCommand::new(
                ChildPurpose::Auth,
                "sh",
                &[
                    "-c",
                    "echo '! First copy your one-time code: AAAA-1111'; exec sleep 30",
                ],
            ))
        });
        while sink.on(AUTH_CHANNEL).is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        cancels.cancel("op-l");
        let status = worker.join().unwrap().unwrap();
        assert!(!status.success());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn parses_gh_device_login_output() {
        let p = parse_auth_line("! First copy your one-time code: AB12-CD34");
        assert_eq!(p.code.as_deref(), Some("AB12-CD34"));
        assert!(!p.opens_browser);
        let p = parse_auth_line(
            "Open this URL to continue in your web browser: https://github.com/login/device",
        );
        assert!(p.opens_browser && p.code.is_none());
        assert!(
            parse_auth_line("- Press Enter to open github.com in your browser... ").opens_browser
        );
        assert_eq!(
            parse_auth_line("✓ Logged in as murshidl"),
            AuthPrompt::default()
        );
    }

    #[cfg(unix)]
    #[test]
    fn auth_children_stream_code_and_open_the_fixed_device_url_once() {
        let sink = Arc::new(RecordingSink::default());
        let opened = Arc::new(Mutex::new(Vec::<String>::new()));
        let record = opened.clone();
        let ui = TauriUi::new(sink.clone(), "op-auth", Arc::default())
            .with_url_opener(move |url| record.lock().unwrap().push(url.to_owned()));
        // Fake gh: prints the code, a URL line twice, then waits for Enter.
        let script = "echo '! First copy your one-time code: WXYZ-9876' >&2; \
                      echo 'Open this URL to continue in your web browser: https://github.com/login/device?evil=1' >&2; \
                      echo 'https://github.com/login/device' >&2; read x; echo done";
        let status = ui
            .run_child(&ChildCommand::new(
                ChildPurpose::Auth,
                "sh",
                &["-c", script],
            ))
            .unwrap();
        assert!(status.success(), "the newline answered the Enter prompt");
        let auth = sink.on(AUTH_CHANNEL);
        assert_eq!(auth.len(), 1);
        assert_eq!(auth[0]["code"], "WXYZ-9876");
        assert_eq!(*opened.lock().unwrap(), vec![DEVICE_LOGIN_URL.to_owned()]);
        let lines: Vec<String> = sink
            .on(EVENT_CHANNEL)
            .iter()
            .map(|e| e["event"]["line"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert!(lines.iter().any(|l| l == "done"), "{lines:?}");
    }

    #[test]
    fn watch_is_not_run_without_a_terminal() {
        let ui = TauriUi::new(Arc::new(RecordingSink::default()), "op", Arc::default());
        let err = ui
            .run_child(&ChildCommand::new(
                ChildPurpose::Watch,
                "gh",
                &["run", "watch"],
            ))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}
