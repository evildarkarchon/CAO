//! Closing the window during an Optimization Run (#510, GUI-4):
//! - A mid-run close cancels the run, keeps the window open through Safety
//!   Cleanup until the terminal result arrives, saves unlocked control edits
//!   once, and hides the window with controls still locked and no outcome box.
//! - When saving fails during a deferred close (unwritable `common.ini`), the
//!   window stays open and asks "Close anyway" / "Keep open". Choosing "Keep
//!   open" unlocks controls and shows the Run Outcome without re-saving (no
//!   duplicate Save error box), allowing a subsequent run to start cleanly.
//!
//! Run Events reach the window through the event loop, so this file initializes
//! Slint's event-loop test backend once and runs its scenarios in sequence.

mod common;

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use cao_core::CompletedMutation;
use cao_core::execution::AssetExecutionResult;
use cao_core::run::OptimizationRunService;
use cao_core::test_support::{ScriptedToolset, ToolsetConfiguration};
use cao_gui::{App, MessageLevel};
use common::*;
use slint::ComponentHandle;
use slint::platform::WindowEvent;

/// One-shot pause gate for the first Asset attempt of an Optimization Run.
struct AttemptGate {
    entered: mpsc::Receiver<()>,
    release: Option<mpsc::Sender<()>>,
}

impl AttemptGate {
    /// Waits until the Run Worker pauses inside the first Asset attempt.
    fn wait_until_entered(&self) {
        self.entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the run never paused in Processing Assets");
    }

    /// Lets the paused Asset attempt return.
    fn release(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

/// Opens a headless window backed by a scripted Run Toolset whose first Asset
/// attempt notifies `gate` and blocks until released. Later attempts succeed
/// immediately so a subsequent run on the same Optimization Run Service does
/// not block.
///
/// Returning `(app, desktop, gate)` lets callers bind `gate` after `app`, so
/// on any panic unwind `gate` drops first and releases the Run Worker before
/// `app`'s Optimization Run Service joins it.
fn open_gated(app_dir: &Path) -> (Rc<App>, Rc<FakeDesktop>, AttemptGate) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(Some(release_rx));
    let toolset = ScriptedToolset::default().with_assets(move |_asset, _root, _artifacts| {
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = release_rx.lock().unwrap().take() {
            let _ = rx.recv();
        }
        Ok(AssetExecutionResult::success(CompletedMutation::None))
    });
    let service =
        OptimizationRunService::new(Some(Arc::new(ToolsetConfiguration::sse(Arc::new(toolset)))));
    let (app, desktop) = open_with_service(app_dir, service);
    (
        app,
        desktop,
        AttemptGate {
            entered: entered_rx,
            release: Some(release_tx),
        },
    )
}

/// An SSE app directory with tutorials off and a Mod Root holding two tiny
/// dummy Textures so cancellation after the first attempt stops short of the
/// second.
fn sse_app_with_textures(name: &str) -> (PathBuf, PathBuf) {
    let app_dir = app_dir(name);
    edit_ini(&app_dir, "common.ini", "profile", "SSE");
    edit_ini(&app_dir, "common.ini", "showTutorial", "false");
    let mods = app_dir.join("mod");
    std::fs::create_dir_all(mods.join("textures")).unwrap();
    for file in ["a.dds", "b.dds"] {
        std::fs::write(mods.join("textures").join(file), b"texture").unwrap();
    }
    (app_dir, mods)
}

/// Makes `profiles/common.ini` unwritable by replacing it with a directory.
fn block_common_ini(app_dir: &Path) {
    let common = app_dir.join("profiles").join("common.ini");
    std::fs::remove_file(&common).unwrap();
    std::fs::create_dir(&common).unwrap();
}

/// Removes the blocking directory at `profiles/common.ini` so saving can
/// recreate the file.
fn unblock_common_ini(app_dir: &Path) {
    let common = app_dir.join("profiles").join("common.ini");
    std::fs::remove_dir(&common).unwrap();
}

/// The last message box shown, as `(level, title, text)`.
fn last_message(desktop: &FakeDesktop) -> Option<(MessageLevel, String, String)> {
    desktop
        .shown
        .borrow()
        .iter()
        .rev()
        .find_map(|shown| match shown {
            Shown::Message { level, title, text } => Some((*level, title.clone(), text.clone())),
            _ => None,
        })
}

#[test]
fn closing_during_a_run_waits_for_cleanup_and_handles_save_outcomes() {
    i_slint_backend_testing::init_integration_test_with_mock_time();
    mid_run_close_cancels_saves_unlocked_edits_and_hides();
    mid_run_close_with_unwritable_common_ini_lets_user_keep_open_and_run_again();
}

fn mid_run_close_cancels_saves_unlocked_edits_and_hides() {
    let (app_dir, mods) = sse_app_with_textures("run_close_clean");
    let (app, desktop, mut gate) = open_gated(&app_dir);
    let ui = app.window();
    ui.set_user_path(mods.display().to_string().into());
    ui.set_dry_run(false);

    click(ui, "Run");
    assert!(ui.get_running());
    gate.wait_until_entered();
    pump();
    assert!(
        ui.get_status_text().starts_with("Processing Assets"),
        "{}",
        ui.get_status_text()
    );

    // Edit an unlocked control mid-run; the deferred close must persist it.
    click(ui, "Dry run");
    assert!(ui.get_dry_run(), "Dry run remains unlocked during a run");

    ui.window().dispatch_event(WindowEvent::CloseRequested);
    assert!(ui.window().is_visible(), "the window waits for the run");
    assert!(
        ui.get_running() && ui.get_cancelling(),
        "the run is cancelling"
    );
    assert!(!enabled(ui, "Cancel"));
    assert!(
        ui.get_status_text().starts_with("Cancelling - "),
        "{}",
        ui.get_status_text()
    );

    gate.release();
    run_event_loop_until(|| !ui.window().is_visible());

    // Terminal Run Evidence (published only after Safety Cleanup) was delivered
    // before the window hid, with controls still locked and no outcome box.
    let details = detail_rows(ui);
    assert!(
        details
            .iter()
            .any(|row| row == "Final Phase: Processing Assets"),
        "{details:?}"
    );
    assert!(
        details.contains(&"Cancellation Observed: yes".to_owned()),
        "{details:?}"
    );
    assert!(
        ui.get_status_text().starts_with("Cancelled - "),
        "{}",
        ui.get_status_text()
    );
    assert!(
        ui.get_running(),
        "controls stay locked until the closing window is gone"
    );
    assert!(
        desktop.message_titles().is_empty(),
        "{:?}",
        desktop.message_titles()
    );
    assert!(desktop.questions().is_empty(), "{:?}", desktop.questions());

    let options = cao_profiles::Profiles::new(&app_dir)
        .open("SSE")
        .load_options(&cao_profiles::Options::default())
        .unwrap();
    assert!(
        options.dry_run,
        "deferred close saved the unlocked Dry run edit into settings.ini"
    );

    drop(app);
    pump();
}

fn mid_run_close_with_unwritable_common_ini_lets_user_keep_open_and_run_again() {
    let (app_dir, mods) = sse_app_with_textures("run_close_declined");
    let (app, desktop, mut gate) = open_gated(&app_dir);
    let ui = app.window();
    ui.set_user_path(mods.display().to_string().into());
    ui.set_dry_run(false);

    click(ui, "Run");
    assert!(ui.get_running());
    gate.wait_until_entered();
    pump();

    // Block `common.ini` only after the run started so `start_run`'s own save
    // succeeded cleanly; the deferred close is what hits the write failure.
    block_common_ini(&app_dir);
    desktop.answer.set(false);
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    assert!(ui.window().is_visible(), "the window waits for the run");
    assert!(ui.get_running() && ui.get_cancelling());
    assert!(!enabled(ui, "Cancel"));
    assert!(
        ui.get_status_text().starts_with("Cancelling - "),
        "{}",
        ui.get_status_text()
    );

    gate.release();
    run_event_loop_until(|| !ui.get_running());

    assert!(
        ui.window().is_visible(),
        "Keep open leaves the window visible"
    );
    let questions = desktop.questions();
    assert_eq!(questions.len(), 1, "{questions:?}");
    assert!(
        questions[0].contains("The common settings could not be saved")
            && questions[0].contains("run_close_declined"),
        "{}",
        questions[0]
    );
    assert!(desktop.shown.borrow().iter().any(|shown| matches!(
        shown,
        Shown::Question { yes, no, .. } if yes == "Close anyway" && no == "Keep open"
    )));
    // Keeping the window open unlocks and reports the Run Outcome without
    // re-saving, so no duplicate "Save" error box appears.
    assert_eq!(desktop.message_titles(), ["Optimization Run"]);
    let (level, title, text) = last_message(&desktop).expect("Run Outcome box shown");
    assert_eq!(
        (level, title.as_str()),
        (MessageLevel::Warning, "Optimization Run")
    );
    assert!(text.starts_with("Cancelled - "), "{text}");
    assert!(!ui.get_running() && !ui.get_cancelling());
    assert!(has_control(ui, "Run") && enabled(ui, "Run"));

    // A subsequent Optimization Run can start cleanly and finish through
    // Archive Finalization (which prunes empty directories with 0 Archive
    // outputs when Archive creation is off).
    unblock_common_ini(&app_dir);
    click(ui, "Run");
    assert!(ui.get_running());
    run_event_loop_until(|| !ui.get_running());
    assert_eq!(
        ui.get_status_text(),
        "Done - 0 / 0 attempts (0 succeeded, 0 failed)"
    );
    assert!(
        detail_rows(ui)
            .iter()
            .any(|row| row == "Final Phase: Archive Finalization")
    );
    assert_eq!(
        desktop.message_titles(),
        ["Optimization Run", "Optimization Run"]
    );

    // Choosing "Close anyway" when `common.ini` is unwritable hides the window.
    block_common_ini(&app_dir);
    desktop.answer.set(true);
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    pump();
    assert!(!ui.window().is_visible(), "Close anyway hides the window");
    assert_eq!(desktop.questions().len(), 2);

    drop(app);
    pump();
}
