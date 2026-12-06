//! Optimization Run lifecycle, Run Event dispatch, and MainWindow presentation
//! sync.
//!
//! [`RunController`] is the single owner of the GUI's Optimization Run state:
//! the injected [`OptimizationRunService`], the explicit four-state run/close
//! lifecycle, ordered presentation state and Run Evidence rows, thread-local
//! event dispatch back to the UI thread, and synchronization of [`MainWindow`].
//!
//! A run's Run Events are emitted on its Run Worker and posted onto Slint's
//! event loop via `slint::Weak::upgrade_in_event_loop`; events posted after the
//! event loop ends or the window is gone are dropped.

mod evidence;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Weak;

use cao_core::run::{
    OptimizationRunService, RunEvent, RunEventDispatcher, RunEventPayload, RunHandle, RunId,
    RunOutcome, RunProgress, RunRequest, StartError,
};
use cao_gui_ui::MainWindow;
use cao_optimizers::run_request::run_request;
use slint::{ComponentHandle, SharedString};

use super::App;
use crate::desktop::MessageLevel;
use crate::log_tab;

thread_local! {
    /// Active Optimization Runs mapped to their owning window on the UI thread.
    /// Run Events arrive from the Run Worker and carry only `Send` values, so
    /// dispatch addresses its window by Run ID.
    static RUN_WINDOWS: RefCell<HashMap<RunId, Weak<App>>> = RefCell::default();
}

/// The message box payload for a completed Optimization Run's Run Outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OutcomeNotice {
    pub(super) level: MessageLevel,
    pub(super) text: String,
}

/// Action [`App`] takes after [`RunController::on_event`] finishes processing a
/// Run Event and synchronizing the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RunCompletion {
    /// Run continues, or the event was ignored / did not end an active run.
    None,
    /// A normal run reached its terminal result and unlocked the UI: save the
    /// window and display the Run Outcome dialog.
    Finished(OutcomeNotice),
    /// A run that was delaying a window close reached its terminal result and
    /// entered `AwaitingCloseDecision`: save the window and close (or prompt on
    /// save failure).
    CloseWindow,
}

/// The explicit run and close-deferral lifecycle.
enum Lifecycle {
    /// No Optimization Run is active and no close decision is pending.
    Idle,
    /// An Optimization Run is in flight; controls are locked.
    Running { handle: RunHandle, cancelling: bool },
    /// A close request arrived while a run was active: cancellation has been
    /// requested and closing waits for Safety Cleanup and terminal delivery.
    ClosingAfterRun { handle: RunHandle },
    /// The run that delayed a close has ended and its Run Handle has been
    /// joined and dropped, while the close save or prompt decides whether the
    /// window closes or stays open. Controls remain visually locked and
    /// re-entrant close requests are ignored until the user chooses.
    AwaitingCloseDecision,
}

/// Ordered presentation state of the latest Optimization Run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Presentation {
    /// The Run ID this presentation is bound to; events of other runs are ignored.
    run_id: RunId,
    /// The sequence number of the last accepted Run Event; newer events must exceed it.
    sequence: u64,
    /// Current Run Phase or terminal Run Outcome label.
    label: String,
    /// Current phase-local Run Progress, if determinate.
    progress: Option<RunProgress>,
    /// Run Evidence rows shown below the Application Log in the Log tab.
    details: Vec<String>,
    /// Terminal Run Outcome once delivered.
    outcome: Option<RunOutcome>,
}

impl Presentation {
    fn for_run(run_id: RunId) -> Self {
        Self {
            run_id,
            sequence: 0,
            label: "Preparing".to_owned(),
            progress: None,
            details: Vec::new(),
            outcome: None,
        }
    }

    fn text(&self) -> String {
        evidence::progress_text(&self.label, self.progress)
    }

    fn fraction(&self) -> f32 {
        evidence::progress_fraction(self.progress)
    }

    fn outcome_notice(&self) -> OutcomeNotice {
        let level = match self.outcome {
            Some(RunOutcome::Succeeded) | None => MessageLevel::Info,
            Some(RunOutcome::CompletedWithFailures | RunOutcome::Cancelled) => {
                MessageLevel::Warning
            }
            Some(RunOutcome::Failed) => MessageLevel::Error,
        };
        OutcomeNotice {
            level,
            text: self.text(),
        }
    }
}

/// Result of calling [`ControllerState::request_close`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseDecision {
    /// No run or pending close decision blocks closing now.
    Allow,
    /// Closing is deferred or already awaiting a close decision.
    Defer { ui_changed: bool },
}

/// Result of feeding one Run Event into [`ControllerState::consume_event`].
enum EventEffect {
    /// Foreign Run ID or stale/duplicate sequence number.
    Ignored,
    /// Presentation updated; no run terminated.
    Updated,
    /// Active run completed normally; caller unregisters/drops `handle`, syncs
    /// the unlocked UI, saves, and shows `outcome`.
    Finished {
        handle: RunHandle,
        outcome: OutcomeNotice,
    },
    /// Active run with a deferred close completed; caller unregisters/drops
    /// `handle`, syncs the still-locked UI, and initiates the deferred close.
    CloseWindow { handle: RunHandle },
}

/// Combined lifecycle and presentation state held inside [`RunController`].
struct ControllerState {
    lifecycle: Lifecycle,
    presentation: Presentation,
}

impl Default for ControllerState {
    fn default() -> Self {
        Self {
            lifecycle: Lifecycle::Idle,
            presentation: Presentation::default(),
        }
    }
}

impl ControllerState {
    /// Whether an Optimization Run is currently in flight (`Running` or
    /// `ClosingAfterRun`).
    fn is_active(&self) -> bool {
        matches!(
            self.lifecycle,
            Lifecycle::Running { .. } | Lifecycle::ClosingAfterRun { .. }
        )
    }

    /// Whether a new Optimization Run may start (only in `Idle`).
    fn can_start(&self) -> bool {
        matches!(self.lifecycle, Lifecycle::Idle)
    }

    /// Whether UI controls are locked (`MainWindow.running`). Stays `true`
    /// during `AwaitingCloseDecision` so controls remain locked until the
    /// window closes or the user chooses to keep it open.
    fn is_ui_running(&self) -> bool {
        !matches!(self.lifecycle, Lifecycle::Idle)
    }

    /// Whether the Cancel button is disabled (`MainWindow.cancelling`).
    fn is_ui_cancelling(&self) -> bool {
        matches!(
            self.lifecycle,
            Lifecycle::Running {
                cancelling: true,
                ..
            } | Lifecycle::ClosingAfterRun { .. }
                | Lifecycle::AwaitingCloseDecision
        )
    }

    /// Whether an active run is currently cancelling (controls phase label
    /// prefixing for incoming phase transitions).
    fn is_active_cancelling(&self) -> bool {
        matches!(
            self.lifecycle,
            Lifecycle::Running {
                cancelling: true,
                ..
            } | Lifecycle::ClosingAfterRun { .. }
        )
    }

    /// Whether the progress bar should render as indeterminate: an active run
    /// in a phase without determinate Run Progress.
    fn is_indeterminate(&self) -> bool {
        self.is_active() && self.presentation.progress.is_none()
    }

    /// The active run's Run ID, if a `RunHandle` is currently held.
    fn active_run_id(&self) -> Option<&str> {
        match &self.lifecycle {
            Lifecycle::Running { handle, .. } | Lifecycle::ClosingAfterRun { handle } => {
                Some(handle.run_id())
            }
            Lifecycle::Idle | Lifecycle::AwaitingCloseDecision => None,
        }
    }

    /// Transitions `Idle -> Running` and resets presentation for `handle`.
    fn begin(&mut self, handle: RunHandle) {
        debug_assert!(matches!(self.lifecycle, Lifecycle::Idle));
        let run_id = handle.run_id().to_owned();
        self.presentation = Presentation::for_run(run_id);
        self.lifecycle = Lifecycle::Running {
            handle,
            cancelling: false,
        };
    }

    /// Requests cancellation of an active `Running` run. Idempotent; returns
    /// `true` when the state changed and UI needs re-syncing.
    fn cancel(&mut self) -> bool {
        match &mut self.lifecycle {
            Lifecycle::Running { handle, cancelling } if !*cancelling => {
                handle.request_cancellation();
                *cancelling = true;
                evidence::mark_cancelling(&mut self.presentation.label);
                true
            }
            Lifecycle::Running { .. }
            | Lifecycle::ClosingAfterRun { .. }
            | Lifecycle::AwaitingCloseDecision
            | Lifecycle::Idle => false,
        }
    }

    /// Handles a window close request against the lifecycle state machine.
    fn request_close(&mut self) -> CloseDecision {
        match std::mem::replace(&mut self.lifecycle, Lifecycle::Idle) {
            Lifecycle::Idle => CloseDecision::Allow,
            Lifecycle::Running { handle, cancelling } => {
                if !cancelling {
                    handle.request_cancellation();
                    evidence::mark_cancelling(&mut self.presentation.label);
                }
                self.lifecycle = Lifecycle::ClosingAfterRun { handle };
                CloseDecision::Defer {
                    ui_changed: !cancelling,
                }
            }
            Lifecycle::ClosingAfterRun { handle } => {
                self.lifecycle = Lifecycle::ClosingAfterRun { handle };
                CloseDecision::Defer { ui_changed: false }
            }
            Lifecycle::AwaitingCloseDecision => {
                self.lifecycle = Lifecycle::AwaitingCloseDecision;
                CloseDecision::Defer { ui_changed: false }
            }
        }
    }

    /// Applies one ordered Run Event to the bound run.
    fn consume_event(&mut self, event: &RunEvent) -> EventEffect {
        if event.run_id != self.presentation.run_id || event.sequence <= self.presentation.sequence
        {
            return EventEffect::Ignored;
        }
        self.presentation.sequence = event.sequence;
        match &event.payload {
            RunEventPayload::Phase(record) => {
                self.presentation.label =
                    evidence::phase_label(record, self.is_active_cancelling());
                self.presentation.progress = record.progress();
                EventEffect::Updated
            }
            RunEventPayload::Diagnostic(diagnostic) => {
                self.presentation
                    .details
                    .push(evidence::diagnostic_row(diagnostic));
                EventEffect::Updated
            }
            RunEventPayload::Failure(failure) => {
                self.presentation
                    .details
                    .push(evidence::failure_row(failure));
                EventEffect::Updated
            }
            RunEventPayload::Terminal(result) => {
                self.presentation.outcome = Some(result.outcome());
                // Safety Cleanup has no attempt counts; display the final work
                // phase's counts instead.
                if let Some(record) = result.phase(result.final_phase()) {
                    self.presentation.progress = record.progress();
                }
                evidence::append_result_details(&mut self.presentation.details, result);
                self.presentation.label = evidence::outcome_label(result.outcome()).to_owned();

                match std::mem::replace(&mut self.lifecycle, Lifecycle::Idle) {
                    Lifecycle::Running { handle, .. } => EventEffect::Finished {
                        handle,
                        outcome: self.presentation.outcome_notice(),
                    },
                    Lifecycle::ClosingAfterRun { handle } => {
                        self.lifecycle = Lifecycle::AwaitingCloseDecision;
                        EventEffect::CloseWindow { handle }
                    }
                    Lifecycle::Idle => EventEffect::Updated,
                    Lifecycle::AwaitingCloseDecision => {
                        self.lifecycle = Lifecycle::AwaitingCloseDecision;
                        EventEffect::Updated
                    }
                }
            }
        }
    }

    /// Handles the user declining to close after a save failure ("Keep open").
    /// Transitions `AwaitingCloseDecision -> Idle` and returns the completed
    /// run's Run Outcome notice; returns `None` if no deferred close was
    /// awaiting a decision.
    fn decline_close(&mut self) -> Option<OutcomeNotice> {
        if matches!(self.lifecycle, Lifecycle::AwaitingCloseDecision) {
            self.lifecycle = Lifecycle::Idle;
            Some(self.presentation.outcome_notice())
        } else {
            None
        }
    }
}

/// Owns the window's Optimization Run Service, run/close lifecycle, ordered
/// presentation state, thread-local event dispatch, and MainWindow sync.
pub(super) struct RunController {
    /// The Optimization Run Service serving every run of this window.
    ///
    /// Declared before `state` so at shutdown it drops first: dropping it
    /// cancels and joins any run it retains (ADR-0001), and any `RunHandle`
    /// inside `state` then finds its run already joined and neither blocks nor
    /// panics.
    service: OptimizationRunService,
    state: RefCell<ControllerState>,
}

impl Drop for RunController {
    fn drop(&mut self) {
        if let Some(run_id) = self.state.get_mut().active_run_id() {
            let run_id = run_id.to_owned();
            // Thread-local storage may already be tearing down at thread exit.
            let _ = RUN_WINDOWS.try_with(|windows| {
                windows.borrow_mut().remove(&run_id);
            });
        }
    }
}

impl RunController {
    /// Creates an idle controller backed by `service`.
    pub(super) fn new(service: OptimizationRunService) -> Self {
        Self {
            service,
            state: RefCell::default(),
        }
    }

    /// Whether an Optimization Run is currently in flight (`Running` or
    /// `ClosingAfterRun`).
    pub(super) fn is_active(&self) -> bool {
        self.state.borrow().is_active()
    }

    /// Whether a new Optimization Run may start (only in `Idle`).
    pub(super) fn can_start(&self) -> bool {
        self.state.borrow().can_start()
    }

    /// Starts `request` on the controller's Optimization Run Service, registers
    /// `app` for UI-thread Run Event delivery, transitions to `Running`, and
    /// syncs `window`.
    pub(super) fn start(
        &self,
        request: RunRequest,
        app: Weak<App>,
        window: &MainWindow,
    ) -> Result<(), StartError> {
        if !self.can_start() {
            return Err(StartError::ActiveRun);
        }
        let dispatcher = run_dispatcher(window);
        let handle = self.service.start(request, Some(dispatcher))?;

        // Run Events are queued to this thread's event loop, so registering
        // before returning guarantees the Run ID is visible before delivery.
        let run_id = handle.run_id().to_owned();
        RUN_WINDOWS.with(|windows| windows.borrow_mut().insert(run_id, app));
        self.state.borrow_mut().begin(handle);
        self.sync_window(window);
        Ok(())
    }

    /// Requests cancellation of the active run and syncs `window`. Idempotent.
    pub(super) fn cancel(&self, window: &MainWindow) {
        let changed = self.state.borrow_mut().cancel();
        if changed {
            self.sync_window(window);
        }
    }

    /// Queries whether the window may close now. During an active run, cancels
    /// the run, transitions to `ClosingAfterRun`, syncs `window`, and returns
    /// `false`. Returns `false` in `AwaitingCloseDecision` to avoid re-entrant
    /// close prompts.
    pub(super) fn request_close(&self, window: &MainWindow) -> bool {
        let decision = self.state.borrow_mut().request_close();
        match decision {
            CloseDecision::Allow => true,
            CloseDecision::Defer { ui_changed } => {
                if ui_changed {
                    self.sync_window(window);
                }
                false
            }
        }
    }

    /// Delivers one Run Event on the UI thread, updates presentation and
    /// lifecycle, joins and drops the Run Handle on terminal delivery, and
    /// syncs `window`.
    pub(super) fn on_event(&self, event: &RunEvent, window: &MainWindow) -> RunCompletion {
        let effect = self.state.borrow_mut().consume_event(event);
        match effect {
            EventEffect::Ignored => RunCompletion::None,
            EventEffect::Updated => {
                self.sync_window(window);
                RunCompletion::None
            }
            EventEffect::Finished { handle, outcome } => {
                finish_handle(handle);
                self.sync_window(window);
                RunCompletion::Finished(outcome)
            }
            EventEffect::CloseWindow { handle } => {
                finish_handle(handle);
                self.sync_window(window);
                RunCompletion::CloseWindow
            }
        }
    }

    /// Handles the user choosing "Keep open" on a close-save prompt: when a
    /// completed run was awaiting a close decision, transitions to `Idle`,
    /// unlocks `window`, and returns its Run Outcome notice.
    pub(super) fn decline_close(&self, window: &MainWindow) -> Option<OutcomeNotice> {
        let notice = self.state.borrow_mut().decline_close()?;
        self.sync_window(window);
        Some(notice)
    }

    /// Pushes lifecycle flags, progress, status text, and Run Evidence rows to
    /// `window`.
    fn sync_window(&self, window: &MainWindow) {
        let state = self.state.borrow();
        window.set_running(state.is_ui_running());
        window.set_cancelling(state.is_ui_cancelling());
        window.set_progress_indeterminate(state.is_indeterminate());
        window.set_progress(state.presentation.fraction());
        let text = SharedString::from(state.presentation.text());
        window.set_progress_text(text.clone());
        window.set_status_text(text);
        log_tab::show_details(window, &state.presentation.details);
    }
}

/// Unregisters a finished run from UI-thread dispatch and joins/drops its
/// [`RunHandle`].
fn finish_handle(handle: RunHandle) {
    RUN_WINDOWS.with(|windows| windows.borrow_mut().remove(handle.run_id()));
    // The Run Worker has dispatched its terminal event, so this join is brief.
    drop(handle);
}

/// Builds the Run Event dispatcher handed to the Run Worker: each event is
/// posted onto Slint's event loop on the UI thread.
fn run_dispatcher(window: &MainWindow) -> RunEventDispatcher {
    let window = window.as_weak();
    Box::new(move |event: RunEvent| {
        // Fails only once the event loop has ended or the window is gone;
        // nothing remains to render the event then, so it is dropped.
        let _ = window.upgrade_in_event_loop(move |_| deliver(event));
    })
}

/// Delivers one Run Event to its registered window on the UI thread.
fn deliver(event: RunEvent) {
    let app =
        RUN_WINDOWS.with(|windows| windows.borrow().get(&event.run_id).and_then(Weak::upgrade));
    if let Some(app) = app {
        app.on_run_event(&event);
    }
}

/// Formats a [`StartError`] for display to the user.
fn start_error_message(error: StartError) -> String {
    let reason = match error {
        StartError::MissingProfileIdentity => "no profile is selected",
        StartError::MissingModSelectionDirectory => "no mod folder is selected",
        StartError::ActiveRun => "another run is still active",
    };
    format!("The run could not start: {reason}.")
}

impl App {
    /// Handles the Run / Cancel button.
    pub(super) fn run_clicked(&self) {
        if self.runs.is_active() {
            self.runs.cancel(&self.window);
        } else if self.runs.can_start() {
            self.start_run();
        }
    }

    /// Saves the window, redirects the Application Log for the run, builds the
    /// Run Request with the loaded Profile's Profile Capabilities, and starts
    /// the Optimization Run. Any refusal is shown and leaves the window idle.
    fn start_run(&self) {
        // Persist options, profile settings, and the debug-log choice before
        // starting. The run reads `profile.ini` during Preparing, so refusing
        // to start when `profile.ini` could not be saved avoids running on
        // stale settings.
        if !self.save() {
            return;
        }
        // Capabilities of the `profile.ini` just saved, matching the enabled
        // tabs so the request holds back unsupported work. `None` when the
        // profile was unreadable, which Preparing then reports.
        let snapshot = self.profile_form.run_snapshot();

        // Ensure the profile session's Application Log file is open at the
        // run's debug-log choice; if a newly selected profile's stamped file
        // could not be opened earlier, retry here and refuse to start if it
        // still fails.
        if let Some(log) = self.log.get()
            && let Err(error) = log.redirect_for_run(snapshot.options.debug_log)
        {
            self.error(
                "Error",
                &format!("The log file for this run could not be opened: {error}"),
            );
            return;
        }

        let request = match run_request(
            &snapshot.profile,
            &snapshot.options,
            snapshot.capabilities.as_ref(),
        ) {
            Ok(request) => request,
            Err(error) => {
                self.error("Start Error", &error.to_string());
                return;
            }
        };
        if let Err(error) = self.runs.start(request, self.weak(), &self.window) {
            self.error("Start Error", &start_error_message(error));
        }
    }

    /// Consumes one Run Event on the UI thread and runs any terminal action.
    fn on_run_event(&self, event: &RunEvent) {
        match self.runs.on_event(event, &self.window) {
            RunCompletion::None => {}
            RunCompletion::Finished(outcome) => {
                self.save();
                self.show_outcome(&outcome);
            }
            RunCompletion::CloseWindow => {
                // The handle is already joined and `is_active()` is false, so
                // `close_window` saves all three files once (preserving edits
                // to unlocked controls made during the run) while UI controls
                // remain visually locked until the window closes or the user
                // declines.
                self.close_window();
            }
        }
    }

    /// Handles the user keeping the window open when a save fails on close
    /// (GUI-4). When a completed run was awaiting the close decision, unlocks
    /// the controls and shows its Run Outcome without saving a second time.
    pub(super) fn close_declined(&self) {
        if let Some(outcome) = self.runs.decline_close(&self.window) {
            self.show_outcome(&outcome);
        }
    }

    /// Queries whether the window may close immediately. During an active run,
    /// requests cancellation and defers the close until terminal delivery.
    pub(super) fn may_close(&self) -> bool {
        self.runs.request_close(&self.window)
    }

    /// Shows a message box reporting the Run Outcome over the main window.
    fn show_outcome(&self, outcome: &OutcomeNotice) {
        self.desktop.message(
            Some(self.window.window()),
            outcome.level,
            "Optimization Run",
            &outcome.text,
            Box::new(|| {}),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, MutexGuard};

    use cao_core::CompletedMutation;
    use cao_core::execution::AssetExecutionResult;
    use cao_core::routing::{ExecutionMode, RequestedWork};
    use cao_core::run::{
        CancellationToken, ModSelection, OptimizationRunResult, PhaseSkipReason, RunDiagnostic,
        RunDiagnosticCode, RunEvent, RunEventPayload, RunFailure, RunFailureCode, RunOutcome,
        RunPhase, RunPhaseRecord, RunProgress, RunRequest,
    };
    use cao_core::test_support::{
        DeferredScheduler, RecordingSink, ScriptedToolset, ToolsetConfiguration, execute_run,
    };

    use super::*;

    /// Serializes unit tests that start a run through `OptimizationRunService`,
    /// because only one Optimization Run may be active per process.
    fn serial() -> MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn event(run_id: &str, sequence: u64, payload: RunEventPayload) -> RunEvent {
        RunEvent {
            run_id: run_id.to_owned(),
            sequence,
            payload,
        }
    }

    fn executed(phase: RunPhase, progress: Option<RunProgress>) -> RunEventPayload {
        RunEventPayload::Phase(RunPhaseRecord::executed(phase, progress))
    }

    /// Starts a run backed by [`DeferredScheduler`] so its Run Worker never
    /// executes on a background thread while the test drives [`ControllerState`].
    fn start_deferred_handle() -> (OptimizationRunService, RunHandle) {
        let service =
            OptimizationRunService::with_scheduler(Arc::new(DeferredScheduler::default()), None);
        let request = RunRequest::new(
            "SSE",
            ExecutionMode::DryRun,
            ModSelection::SingleModRoot(PathBuf::from("C:\\deferred-mod-root")),
            Vec::new(),
        );
        let handle = service.start(request, None).unwrap();
        (service, handle)
    }

    /// Produces a real terminal [`OptimizationRunResult`] over a tiny scratch
    /// Mod Root, optionally triggering a genuine `TemporaryArtifactCleanupFailed`
    /// by holding a durable staged file open without delete sharing through
    /// Safety Cleanup.
    fn real_run_result(name: &str, trigger_cleanup_failure: bool) -> Arc<OptimizationRunResult> {
        let dir = std::env::temp_dir()
            .join("cao-gui-unit")
            .join("run_controller")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let locked_handle: Arc<Mutex<Option<std::fs::File>>> = Arc::default();
        let (request, toolset) = if trigger_cleanup_failure {
            let texture = dir.join("textures").join("a.dds");
            std::fs::create_dir_all(texture.parent().unwrap()).unwrap();
            std::fs::write(&texture, b"source").unwrap();
            let request = RunRequest::new(
                "SkyrimSE",
                ExecutionMode::Apply,
                ModSelection::SingleModRoot(dir.clone()),
                vec![RequestedWork::NativeTextureOptimization],
            );
            let toolset = ScriptedToolset::default().with_assets({
                let locked_handle = Arc::clone(&locked_handle);
                move |_, mod_root, artifacts| {
                    let receipt = artifacts
                        .capture_and_stage_file(mod_root, &mod_root.join("temporary.dds"))
                        .expect("the scenario's temporary is staged");
                    let path = receipt.path().unwrap().to_path_buf();
                    std::fs::write(&path, b"temporary").unwrap();
                    let handle = std::fs::OpenOptions::new()
                        .read(true)
                        .share_mode(0)
                        .open(&path)
                        .expect("holds the staged file open without delete sharing");
                    *locked_handle.lock().unwrap() = Some(handle);
                    Ok(AssetExecutionResult::success(CompletedMutation::None))
                }
            });
            (request, toolset)
        } else {
            let request = RunRequest::new(
                "SkyrimSE",
                ExecutionMode::DryRun,
                ModSelection::SingleModRoot(dir.clone()),
                Vec::new(),
            );
            (request, ScriptedToolset::default())
        };
        let provider = ToolsetConfiguration::sse(Arc::new(toolset));
        let result = Arc::new(execute_run(
            &request,
            Some(&RecordingSink::default()),
            Some(&provider),
            &CancellationToken::new(),
        ));
        locked_handle.lock().unwrap().take();
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    #[test]
    fn rejects_foreign_run_id_and_stale_or_duplicate_sequence() {
        let _serial = serial();
        let (_service, handle) = start_deferred_handle();
        let run_id = handle.run_id().to_owned();
        let mut state = ControllerState::default();
        state.begin(handle);
        assert_eq!(state.presentation.label, "Preparing");

        assert!(matches!(
            state.consume_event(&event(
                "foreign-run",
                9,
                executed(RunPhase::SafetyCleanup, None)
            )),
            EventEffect::Ignored
        ));
        assert!(matches!(
            state.consume_event(&event(
                &run_id,
                2,
                executed(RunPhase::ProcessingAssets, None)
            )),
            EventEffect::Updated
        ));
        assert!(matches!(
            state.consume_event(&event(&run_id, 1, executed(RunPhase::Preparing, None))),
            EventEffect::Ignored
        ));
        assert!(matches!(
            state.consume_event(&event(&run_id, 2, executed(RunPhase::Preparing, None))),
            EventEffect::Ignored
        ));
        assert_eq!(state.presentation.label, "Processing Assets");
    }

    #[test]
    fn skipped_planned_and_safety_cleanup_phase_labels_and_indeterminate_progress() {
        let _serial = serial();
        let (_service, handle) = start_deferred_handle();
        let run_id = handle.run_id().to_owned();
        let mut state = ControllerState::default();
        state.begin(handle);
        assert!(state.is_indeterminate());

        assert!(matches!(
            state.consume_event(&event(
                &run_id,
                1,
                executed(
                    RunPhase::ProcessingAssets,
                    Some(RunProgress::determinate(9, 2, 1)),
                ),
            )),
            EventEffect::Updated
        ));
        assert!(!state.is_indeterminate());
        assert_eq!(state.presentation.label, "Processing Assets");
        assert_eq!(
            state.presentation.text(),
            "Processing Assets - 3 / 9 attempts (2 succeeded, 1 failed)"
        );

        assert!(matches!(
            state.consume_event(&event(
                &run_id,
                2,
                RunEventPayload::Phase(RunPhaseRecord::skipped(
                    RunPhase::ArchiveFinalization,
                    PhaseSkipReason::NoRequestedWork,
                )),
            )),
            EventEffect::Updated
        ));
        assert!(state.presentation.progress.is_none());
        assert!(state.is_indeterminate());
        assert_eq!(
            state.presentation.label,
            "Archive Finalization - Skipped (No Requested Work)"
        );

        assert!(matches!(
            state.consume_event(&event(
                &run_id,
                3,
                RunEventPayload::Phase(RunPhaseRecord::skipped(
                    RunPhase::ExtractingArchives,
                    PhaseSkipReason::NoRequestedWork,
                )),
            )),
            EventEffect::Updated
        ));
        assert!(state.presentation.progress.is_none());
        assert_eq!(
            state.presentation.label,
            "Extracting Archives - Skipped (No Requested Work)"
        );

        for (seq, (phase, expected)) in [
            (
                RunPhase::ExtractingArchives,
                "Extracting Archives - Planned (Dry Run)",
            ),
            (
                RunPhase::ArchiveFinalization,
                "Archive Finalization - Planned (Dry Run)",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            assert!(matches!(
                state.consume_event(&event(
                    &run_id,
                    4 + seq as u64,
                    RunEventPayload::Phase(RunPhaseRecord::planned(phase)),
                )),
                EventEffect::Updated
            ));
            assert_eq!(state.presentation.label, expected);
            assert!(state.presentation.progress.is_none());
            assert!(state.is_indeterminate());
        }

        assert!(matches!(
            state.consume_event(&event(&run_id, 6, executed(RunPhase::SafetyCleanup, None))),
            EventEffect::Updated
        ));
        assert_eq!(state.presentation.label, "Safety Cleanup");
        assert_eq!(state.presentation.text(), "Safety Cleanup");
        assert!(state.presentation.progress.is_none());
        assert!(state.is_indeterminate());
        assert!(state.is_active());
        assert!(state.presentation.outcome.is_none());
    }

    #[test]
    fn failure_rows_preserve_unicode_paths() {
        let _serial = serial();
        let (_service, handle) = start_deferred_handle();
        let run_id = handle.run_id().to_owned();
        let mut state = ControllerState::default();
        state.begin(handle);

        let path = PathBuf::from("mods/\u{65e5}\u{672c}/file.bsa");
        assert!(matches!(
            state.consume_event(&event(
                &run_id,
                1,
                RunEventPayload::Failure(
                    RunFailure::new(
                        RunFailureCode::RunWorkEscaped,
                        RunPhase::ExtractingArchives,
                        "archive failure",
                    )
                    .with_path(&path),
                ),
            )),
            EventEffect::Updated
        ));
        assert_eq!(
            state.presentation.details,
            ["Failure: archive failure | mods/\u{65e5}\u{672c}/file.bsa"]
        );
    }

    #[test]
    fn cleanup_failure_row_and_late_diagnostic_keep_terminal_label() {
        let _serial = serial();
        let result = real_run_result("cleanup_and_late_diagnostic", true);
        assert_eq!(result.outcome(), RunOutcome::CompletedWithFailures);
        assert_eq!(result.cleanup_failures().len(), 1);
        let cleanup_failure = &result.cleanup_failures()[0];
        assert_eq!(
            cleanup_failure.code,
            RunFailureCode::TemporaryArtifactCleanupFailed
        );
        let expected_row = format!(
            "Cleanup Failure: {} | {}",
            cleanup_failure.detail,
            cleanup_failure.path.display()
        );

        let (_service, handle) = start_deferred_handle();
        let run_id = handle.run_id().to_owned();
        let mut state = ControllerState::default();
        state.begin(handle);

        let effect = state.consume_event(&event(&run_id, 1, RunEventPayload::Terminal(result)));
        match effect {
            EventEffect::Finished { handle, outcome } => {
                drop(handle);
                assert_eq!(outcome.level, MessageLevel::Warning);
                assert_eq!(
                    outcome.text,
                    "Completed With Failures - 0 / 0 attempts (0 succeeded, 0 failed)"
                );
            }
            _ => panic!("expected Finished effect"),
        }
        assert_eq!(state.presentation.label, "Completed With Failures");
        assert!(
            state.presentation.details.contains(&expected_row),
            "{:?}",
            state.presentation.details
        );

        // A late diagnostic after terminal appends its row without overwriting
        // the terminal label.
        let effect = state.consume_event(&event(
            &run_id,
            2,
            RunEventPayload::Diagnostic(RunDiagnostic::new(
                RunDiagnosticCode::ObserverFailed,
                RunPhase::SafetyCleanup,
                "late diagnostic",
            )),
        ));
        assert!(matches!(effect, EventEffect::Updated));
        assert_eq!(state.presentation.label, "Completed With Failures");
        assert!(
            state
                .presentation
                .details
                .last()
                .unwrap()
                .contains("late diagnostic")
        );
    }

    #[test]
    fn lifecycle_transitions_and_idempotent_cancel_and_close() {
        let _serial = serial();
        let result = real_run_result("lifecycle_transitions", false);

        let mut state = ControllerState::default();
        // Idle: unlocked, can start, may close, decline_close is a no-op.
        assert!(!state.is_active());
        assert!(state.can_start());
        assert!(!state.is_ui_running());
        assert!(!state.is_ui_cancelling());
        assert_eq!(state.request_close(), CloseDecision::Allow);
        assert!(!state.cancel());
        assert!(state.decline_close().is_none());

        // Idle -> Running.
        let (_service, handle) = start_deferred_handle();
        let run_id = handle.run_id().to_owned();
        state.begin(handle);
        assert!(state.is_active());
        assert!(!state.can_start());
        assert!(state.is_ui_running());
        assert!(!state.is_ui_cancelling());

        // Cancel is idempotent and prefixes "Cancelling - " once.
        assert!(state.cancel());
        assert!(!state.cancel());
        assert!(state.is_ui_cancelling());
        assert_eq!(state.presentation.label, "Cancelling - Preparing");

        // Running (already cancelling) -> ClosingAfterRun without double-prefixing.
        assert_eq!(
            state.request_close(),
            CloseDecision::Defer { ui_changed: false }
        );
        assert_eq!(state.presentation.label, "Cancelling - Preparing");
        // ClosingAfterRun close is idempotent.
        assert_eq!(
            state.request_close(),
            CloseDecision::Defer { ui_changed: false }
        );
        assert!(state.is_active());
        assert!(!state.can_start());

        // Incoming SafetyCleanup phase keeps the cancelling prefix and still defers close.
        assert!(matches!(
            state.consume_event(&event(&run_id, 1, executed(RunPhase::SafetyCleanup, None))),
            EventEffect::Updated
        ));
        assert_eq!(state.presentation.label, "Cancelling - Safety Cleanup");
        assert_eq!(
            state.request_close(),
            CloseDecision::Defer { ui_changed: false }
        );

        // ClosingAfterRun -> AwaitingCloseDecision on terminal event.
        match state.consume_event(&event(&run_id, 2, RunEventPayload::Terminal(result))) {
            EventEffect::CloseWindow { handle } => drop(handle),
            _ => panic!("expected CloseWindow effect"),
        }
        assert!(!state.is_active(), "RunHandle was joined and dropped");
        assert!(state.is_ui_running(), "controls stay visually locked");
        assert!(state.is_ui_cancelling());
        assert!(!state.is_indeterminate());
        assert!(!state.can_start());
        assert_eq!(
            state.request_close(),
            CloseDecision::Defer { ui_changed: false },
            "re-entrant close prompts are refused in AwaitingCloseDecision"
        );
        assert!(!state.cancel());

        // AwaitingCloseDecision -> Idle on "Keep open".
        let notice = state
            .decline_close()
            .expect("outcome notice returned on Keep open");
        assert_eq!(notice.level, MessageLevel::Info);
        assert_eq!(notice.text, "Done");
        assert!(!state.is_active());
        assert!(!state.is_ui_running());
        assert!(!state.is_ui_cancelling());
        assert!(state.can_start());
        assert_eq!(state.request_close(), CloseDecision::Allow);
        assert!(state.decline_close().is_none());
    }

    #[test]
    fn running_close_requests_cancellation_and_marks_ui_changed() {
        let _serial = serial();
        let (_service, handle) = start_deferred_handle();
        let mut state = ControllerState::default();
        state.begin(handle);

        assert_eq!(
            state.request_close(),
            CloseDecision::Defer { ui_changed: true }
        );
        assert!(state.is_active());
        assert!(state.is_ui_running());
        assert!(state.is_ui_cancelling());
        assert_eq!(state.presentation.label, "Cancelling - Preparing");
        // Subsequent cancel and close calls are idempotent.
        assert!(!state.cancel());
        assert_eq!(
            state.request_close(),
            CloseDecision::Defer { ui_changed: false }
        );
    }

    #[test]
    fn dropping_controller_clears_run_windows_registration() {
        let _serial = serial();
        let (service, handle) = start_deferred_handle();
        let run_id = handle.run_id().to_owned();
        let controller = RunController::new(service);
        RUN_WINDOWS.with(|windows| windows.borrow_mut().insert(run_id.clone(), Weak::new()));
        controller.state.borrow_mut().begin(handle);
        assert!(RUN_WINDOWS.with(|windows| windows.borrow().contains_key(&run_id)));

        drop(controller);

        assert!(!RUN_WINDOWS.with(|windows| windows.borrow().contains_key(&run_id)));
    }
}
