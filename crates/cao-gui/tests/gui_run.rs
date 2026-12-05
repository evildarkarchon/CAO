//! The window's presentation of real Optimization Runs (#510, #554, #587, #643,
//! #645), driven headlessly through [`cao_gui::App`] with an injected
//! [`OptimizationRunService`] over scripted Run Toolsets.
//!
//! Each scenario inspects the real `MainWindow` properties (`status_text`,
//! `progress_text`, `progress`, `progress_indeterminate`, `running`,
//! `cancelling`), the Log tab's run-detail rows, and `FakeDesktop` outcome
//! message boxes. Slint's event-loop test backend initializes once per process,
//! so one test walks through the scenarios in sequence.

mod common;

use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use cao_archive_rules::{ArchiveRules, Game};
use cao_core::CompletedMutation;
use cao_core::execution::{AssetExecutionFailure, AssetExecutionResult, MutationState};
use cao_core::run::OptimizationRunService;
use cao_core::test_support::{
    CountingInlineScheduler, FakeArchiveReader, FakeArchiveWriter, FakeVolumeProbe,
    ScriptedToolset, ToolsetConfiguration, entry, write_archive,
};
use cao_gui::MessageLevel;
use cao_gui::ui::{BsaTab, MainWindow, TexturesTab};
use common::*;
use slint::ComponentHandle;

/// An SSE app directory with tutorials off and a Mod Root named `mod_name`.
fn sse_app(app_name: &str, mod_name: &str) -> (PathBuf, PathBuf) {
    let app_dir = app_dir(app_name);
    edit_ini(&app_dir, "common.ini", "profile", "SSE");
    edit_ini(&app_dir, "common.ini", "showTutorial", "false");
    let mod_root = app_dir.join(mod_name);
    std::fs::create_dir_all(&mod_root).unwrap();
    (app_dir, mod_root)
}

/// Writes `count` loose Textures, `textures/asset-0.dds` onwards, into `root`:
/// beneath a directory, since files directly in a Mod Root are never packed.
fn write_textures(root: &Path, count: usize) {
    std::fs::create_dir_all(root.join("textures")).unwrap();
    for index in 0..count {
        std::fs::write(root.join(format!("textures/asset-{index}.dds")), b"texture").unwrap();
    }
}

/// A scripted Run Toolset running core's real Archive extraction and Archive
/// Finalization over `reader` and `writer`.
fn real_archive_work(reader: FakeArchiveReader, writer: FakeArchiveWriter) -> ScriptedToolset {
    ScriptedToolset {
        reader: Arc::new(reader),
        writer: Arc::new(writer),
        ..ScriptedToolset::default()
    }
}

/// Builds an Optimization Run Service backed by `CountingInlineScheduler` over
/// `toolset` for non-interactive runs.
fn inline_service(toolset: ScriptedToolset) -> OptimizationRunService {
    OptimizationRunService::with_scheduler(
        Arc::new(CountingInlineScheduler::default()),
        Some(Arc::new(ToolsetConfiguration::sse(Arc::new(toolset)))),
    )
}

/// Builds an Optimization Run Service backed by the standard worker-thread
/// scheduler over `toolset`, for scenarios that interact with the window
/// mid-run.
fn threaded_service(toolset: ScriptedToolset) -> OptimizationRunService {
    OptimizationRunService::new(Some(Arc::new(ToolsetConfiguration::sse(Arc::new(toolset)))))
}

/// Configures the window's Mod Root, execution mode, and requested work groups.
fn configure_window(
    ui: &MainWindow,
    mod_root: &Path,
    dry_run: bool,
    extract: bool,
    create: bool,
    textures: bool,
) {
    ui.set_user_path(mod_root.display().to_string().into());
    ui.set_dry_run(dry_run);
    let bsa = ui.global::<BsaTab>();
    bsa.set_extract(extract);
    bsa.set_create(create);
    let textures_tab = ui.global::<TexturesTab>();
    textures_tab.set_process(textures);
    textures_tab.set_necessary(textures);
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

/// Extracts the canonical Mod Root reported in the terminal Run Evidence rows.
fn resolved_mod_root(details: &[String]) -> PathBuf {
    let row = details
        .iter()
        .find_map(|row| row.strip_prefix("Mod Root: "))
        .unwrap_or_else(|| panic!("no Mod Root row in {details:?}"));
    PathBuf::from(row)
}

/// Opens `path` for reading, sharing only reads: while the handle lives, the
/// file cannot be deleted, though other handles may still read it.
fn hold_against_deletion(path: &Path) -> File {
    // `FILE_SHARE_READ`.
    const SHARE_READ: u32 = 0x1;
    OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ)
        .open(path)
        .unwrap()
}

#[test]
fn optimization_run_presentation_matches_run_evidence() {
    i_slint_backend_testing::init_integration_test_with_mock_time();
    run_outcome_classifications_show_status_counts_and_message_boxes();
    terminal_evidence_rows_show_collisions_failures_and_retained_mutations();
    dry_run_lists_planned_archive_creation_with_deduplicated_dummy_plugins();
    dry_run_lists_planned_archive_extraction();
    dry_run_capacity_shortages_show_as_warning_rows();
    streamed_run_failure_is_listed_once();
}

/// All four Run Outcome classifications (Succeeded, Completed With Failures,
/// Cancelled via clicking Cancel mid-run, and Failed via a panicking Archive
/// writer), verifying status/progress text, progress fraction, message-box
/// level and text, and that cancellation is only intent before terminal
/// delivery.
fn run_outcome_classifications_show_status_counts_and_message_boxes() {
    // 1. Succeeded: 3 loose Textures packed into 1 output Archive.
    {
        let (app_dir, mod_root) = sse_app("gui_run_succeeded", "mod");
        write_textures(&mod_root, 3);
        let service = inline_service(real_archive_work(
            FakeArchiveReader::default(),
            FakeArchiveWriter::default(),
        ));
        let (app, desktop) = open_with_service(&app_dir, service);
        let ui = app.window();
        configure_window(ui, &mod_root, false, false, true, true);

        click(ui, "Run");
        pump();

        let expected = "Done - 1 / 1 attempts (1 succeeded, 0 failed)";
        assert!(!ui.get_running() && !ui.get_cancelling());
        assert!(!ui.get_progress_indeterminate());
        assert!((ui.get_progress() - 1.0).abs() < 1e-6);
        assert_eq!(ui.get_status_text(), expected);
        assert_eq!(ui.get_progress_text(), expected);
        assert_eq!(
            last_message(&desktop),
            Some((
                MessageLevel::Info,
                "Optimization Run".to_owned(),
                expected.to_owned(),
            ))
        );
        drop(app);
        pump();
    }

    // 2. Completed With Failures: third Texture fails safely; Archive
    //    Finalization still packs 1 output Archive.
    {
        let (app_dir, mod_root) = sse_app("gui_run_completed_with_failures", "mod");
        write_textures(&mod_root, 3);
        let toolset = real_archive_work(FakeArchiveReader::default(), FakeArchiveWriter::default())
            .with_assets(|asset, _, _| {
                Ok(if asset.execution_path().ends_with("asset-2.dds") {
                    AssetExecutionResult::failed(
                        AssetExecutionFailure::SaveFailed,
                        "third attempt failed",
                    )
                } else {
                    AssetExecutionResult::success(CompletedMutation::None)
                })
            });
        let (app, desktop) = open_with_service(&app_dir, inline_service(toolset));
        let ui = app.window();
        configure_window(ui, &mod_root, false, false, true, true);

        click(ui, "Run");
        pump();

        let expected = "Completed With Failures - 1 / 1 attempts (1 succeeded, 0 failed)";
        assert!(!ui.get_running() && !ui.get_cancelling());
        assert!(!ui.get_progress_indeterminate());
        assert!((ui.get_progress() - 1.0).abs() < 1e-6);
        assert_eq!(ui.get_status_text(), expected);
        assert_eq!(ui.get_progress_text(), expected);
        assert_eq!(
            last_message(&desktop),
            Some((
                MessageLevel::Warning,
                "Optimization Run".to_owned(),
                expected.to_owned(),
            ))
        );
        drop(app);
        pump();
    }

    // 3. Cancelled: 8 loose Textures paused inside attempt 3; clicking Cancel
    //    records intent without inventing an outcome, and once released the
    //    run stops after attempt 3 (final work phase: Processing Assets).
    {
        let (app_dir, mod_root) = sse_app("gui_run_cancelled", "mod");
        write_textures(&mod_root, 8);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(Some(release_rx));
        let attempts = AtomicUsize::new(0);
        let toolset = real_archive_work(FakeArchiveReader::default(), FakeArchiveWriter::default())
            .with_assets(move |_, _, _| {
                if attempts.fetch_add(1, Ordering::SeqCst) == 2 {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release_rx.lock().unwrap().take() {
                        let _ = rx.recv();
                    }
                }
                Ok(AssetExecutionResult::success(CompletedMutation::None))
            });
        let (app, desktop) = open_with_service(&app_dir, threaded_service(toolset));
        // Bind `release_tx` after `app` so a panic unwind drops the sender and
        // unblocks the Run Worker before `app`'s service joins it.
        let release_tx = release_tx;
        let ui = app.window();
        configure_window(ui, &mod_root, false, false, true, true);

        click(ui, "Run");
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker paused in attempt 3");
        pump();

        assert!(ui.get_running() && !ui.get_cancelling());
        assert!(!ui.get_progress_indeterminate());
        assert_eq!(
            ui.get_status_text(),
            "Processing Assets - 2 / 8 attempts (2 succeeded, 0 failed)"
        );
        assert!((ui.get_progress() - (2.0 / 8.0)).abs() < 1e-6);

        // Cancellation is only intent until the terminal result arrives.
        click(ui, "Cancel");
        assert!(ui.get_running() && ui.get_cancelling());
        assert!(!enabled(ui, "Cancel"));
        let cancelling_text =
            "Cancelling - Processing Assets - 2 / 8 attempts (2 succeeded, 0 failed)";
        assert_eq!(ui.get_status_text(), cancelling_text);
        assert_eq!(ui.get_progress_text(), cancelling_text);
        assert!(
            desktop.message_titles().is_empty(),
            "no outcome message box before terminal delivery"
        );

        let _ = release_tx.send(());
        run_event_loop_until(|| !ui.get_running());

        let expected = "Cancelled - 3 / 8 attempts (3 succeeded, 0 failed)";
        assert!(!ui.get_running() && !ui.get_cancelling());
        assert!(!ui.get_progress_indeterminate());
        assert!((ui.get_progress() - (3.0 / 8.0)).abs() < 1e-6);
        assert_eq!(ui.get_status_text(), expected);
        assert_eq!(ui.get_progress_text(), expected);
        assert_eq!(
            last_message(&desktop),
            Some((
                MessageLevel::Warning,
                "Optimization Run".to_owned(),
                expected.to_owned(),
            ))
        );
        let details = detail_rows(ui);
        assert!(
            details.contains(&"Cancellation Observed: yes".to_owned()),
            "{details:?}"
        );
        assert!(
            details.contains(&"Final Phase: Processing Assets".to_owned()),
            "{details:?}"
        );
        drop(app);
        pump();
    }

    // 4. Failed: Archive Finalization plans 3 single-Texture outputs and the
    //    Archive writer panics on the second, stopping the third (2 / 3).
    {
        let (app_dir, mod_root) = sse_app("gui_run_failed", "mod");
        write_textures(&mod_root, 3);
        let writes = AtomicUsize::new(0);
        let writer = FakeArchiveWriter {
            after_write: Some(Box::new(move |_| {
                if writes.fetch_add(1, Ordering::SeqCst) == 1 {
                    panic!("the writer is gone");
                }
            })),
            ..FakeArchiveWriter::default()
        };
        let mut toolset = real_archive_work(FakeArchiveReader::default(), writer);
        // Room for one seven-byte Texture per Archive.
        toolset.archive_rules = ArchiveRules::for_profile(Game::Sse, Some(10));
        let (app, desktop) = open_with_service(&app_dir, inline_service(toolset));
        let ui = app.window();
        configure_window(ui, &mod_root, false, false, true, true);

        click(ui, "Run");
        pump();

        let expected = "Failed - 2 / 3 attempts (1 succeeded, 1 failed)";
        assert!(!ui.get_running() && !ui.get_cancelling());
        assert!(!ui.get_progress_indeterminate());
        assert!((ui.get_progress() - (2.0 / 3.0)).abs() < 1e-6);
        assert_eq!(ui.get_status_text(), expected);
        assert_eq!(ui.get_progress_text(), expected);
        assert_eq!(
            last_message(&desktop),
            Some((
                MessageLevel::Error,
                "Optimization Run".to_owned(),
                expected.to_owned(),
            ))
        );
        drop(app);
        pump();
    }
}

/// Full terminal Run Evidence rows from a failed Apply run: Archive Collision
/// (`loose-asset-wins=yes` with `a_winner.bsa` outranking `z_shadowed.bsa`
/// under default Archive Precedence), extraction and finalization
/// `SourceCleanupFailed` Archive Failures, Asset Failure fields, Committed
/// Mutations Retained for Archive Extraction and Asset Processing, and
/// `Cancellation Observed: no`.
fn terminal_evidence_rows_show_collisions_failures_and_retained_mutations() {
    let (app_dir, mod_root) = sse_app("gui_run_evidence", "evidence");
    for name in ["a_winner", "z_shadowed"] {
        write_archive(
            &mod_root.join(format!("{name}.bsa")),
            &[
                entry("textures/a.dds", name.as_bytes()),
                entry(&format!("{name}.txt"), name.as_bytes()),
            ],
        );
    }
    std::fs::create_dir_all(mod_root.join("textures")).unwrap();
    let loose = mod_root.join("textures/a.dds");
    std::fs::write(&loose, b"loose").unwrap();
    let held = Arc::new(Mutex::new(Some(hold_against_deletion(&loose))));

    let reader = FakeArchiveReader {
        on_extract: Some(Box::new(|archive, _| {
            if archive.ends_with("z_shadowed.bsa") {
                panic!("merge interrupted");
            }
        })),
        ..FakeArchiveReader::default()
    };
    let writer = FakeArchiveWriter {
        after_write: Some(Box::new({
            let held = Arc::clone(&held);
            move |_| {
                held.lock().unwrap().as_ref().unwrap().try_lock().unwrap();
            }
        })),
        ..FakeArchiveWriter::default()
    };
    let toolset = real_archive_work(reader, writer).with_assets(|asset, _, _| {
        Ok(
            AssetExecutionResult::failed(AssetExecutionFailure::SaveFailed, "asset save failed")
                .with_mutation(MutationState::Committed)
                .with_path(asset.execution_path())
                .with_operation("save_texture")
                .with_service_detail("backend detail"),
        )
    });

    let (app, desktop) = open_with_service(&app_dir, inline_service(toolset));
    let ui = app.window();
    configure_window(ui, &mod_root, false, true, true, true);

    click(ui, "Run");
    pump();

    // Release the held handle before assertions so cleanup cannot fail on
    // future runs even if an assertion panics.
    drop(held.lock().unwrap().take());

    let expected_status = "Failed - 1 / 1 attempts (0 succeeded, 1 failed)";
    assert!(!ui.get_running() && !ui.get_cancelling());
    assert!(!ui.get_progress_indeterminate());
    assert!((ui.get_progress() - 1.0).abs() < 1e-6);
    assert_eq!(ui.get_status_text(), expected_status);
    assert_eq!(ui.get_progress_text(), expected_status);
    assert_eq!(
        last_message(&desktop),
        Some((
            MessageLevel::Error,
            "Optimization Run".to_owned(),
            expected_status.to_owned(),
        ))
    );

    let details = detail_rows(ui);
    let joined = details.join("\n");
    let root = resolved_mod_root(&details);
    let shown = |path: &str| root.join(path).display().to_string();

    let finalization_prefix = format!("Archive Failure: {} | ", shown("evidence - Textures.bsa"));
    assert!(
        details
            .iter()
            .any(|row| row.starts_with(&finalization_prefix)
                && row.len() > finalization_prefix.len()),
        "Archive Finalization SourceCleanupFailed row missing from\n{joined}"
    );
    for expected in [
        format!(
            "Archive Failure: {} | merge interrupted",
            shown("z_shadowed.bsa")
        ),
        format!(
            "Asset Failure: {0} | save_texture | asset save failed | {0} | backend detail",
            root.join("textures").join("a.dds").display()
        ),
        format!(
            "Archive Collision: {} | textures/a.dds | winner={} | loose-asset-wins=yes | shadowed={}",
            root.display(),
            shown("a_winner.bsa"),
            shown("z_shadowed.bsa")
        ),
        format!(
            "Committed Mutations Retained: {} | Archive Extraction | committed=1 | partial-or-unknown=0",
            root.display()
        ),
        format!(
            "Committed Mutations Retained: {} | Asset Processing | committed=1 | partial-or-unknown=0",
            root.display()
        ),
        "Cancellation Observed: no".to_owned(),
    ] {
        assert!(
            details.contains(&expected),
            "{expected} missing from\n{joined}"
        );
    }

    drop(app);
    pump();
}

/// Dry Run planned Archive creation (#643): shows `Archive Finalization -
/// Planned (Dry Run)` with indeterminate progress while planning, lists each
/// planned output Archive, deduplicates a shared Dummy Plugin across Standard
/// and Textures Archives, includes the estimate note, and creates no files.
fn dry_run_lists_planned_archive_creation_with_deduplicated_dummy_plugins() {
    let (app_dir, mod_root) = sse_app("gui_run_dry_run_plan", "dry-run-plan");
    std::fs::create_dir_all(mod_root.join("meshes")).unwrap();
    std::fs::write(mod_root.join("meshes/a.nif"), b"standard").unwrap();
    write_textures(&mod_root, 2);

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(Some(release_rx));
    let probe = FakeVolumeProbe::default().with_capacity(move |_| {
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = release_rx.lock().unwrap().take() {
            let _ = rx.recv();
        }
        None
    });

    let mut toolset = real_archive_work(FakeArchiveReader::default(), FakeArchiveWriter::default());
    // Room for one small file per Archive so the two Textures split while the
    // Standard Archive and first Textures Archive share `dry-run-plan.esp`.
    toolset.archive_rules = ArchiveRules::for_profile(Game::Sse, Some(10));
    toolset.volume_probe = Arc::new(probe);

    let (app, desktop) = open_with_service(&app_dir, threaded_service(toolset));
    // Bind `release_tx` after `app` so a panic unwind drops the sender and
    // unblocks the Run Worker before `app`'s service joins it.
    let release_tx = release_tx;
    let ui = app.window();
    configure_window(ui, &mod_root, true, false, true, true);

    click(ui, "Run");
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("worker paused after recording planned Archive Finalization");
    pump();

    assert!(ui.get_running());
    assert_eq!(
        ui.get_status_text(),
        "Archive Finalization - Planned (Dry Run)"
    );
    assert_eq!(
        ui.get_progress_text(),
        "Archive Finalization - Planned (Dry Run)"
    );
    assert!(ui.get_progress_indeterminate());
    assert_eq!(ui.get_progress(), 0.0);

    let _ = release_tx.send(());
    run_event_loop_until(|| !ui.get_running());

    assert!(!ui.get_running() && !ui.get_cancelling());
    assert!(!ui.get_progress_indeterminate());
    assert_eq!(ui.get_progress(), 0.0);
    assert_eq!(ui.get_status_text(), "Done");
    assert_eq!(ui.get_progress_text(), "Done");
    assert_eq!(
        last_message(&desktop),
        Some((
            MessageLevel::Info,
            "Optimization Run".to_owned(),
            "Done".to_owned(),
        ))
    );

    let details = detail_rows(ui);
    let joined = details.join("\n");
    let root = resolved_mod_root(&details);
    let shown = |name: &str| root.join(name).display().to_string();
    for expected in [
        format!(
            "Planned Archive: {} | {} | Standard | files=1 | size=8 B | delete-sources=yes",
            shown("dry-run-plan.bsa"),
            root.display()
        ),
        format!(
            "Planned Archive: {} | {} | Textures | files=1 | size=7 B | delete-sources=yes",
            shown("dry-run-plan - Textures.bsa"),
            root.display()
        ),
        format!(
            "Planned Archive: {} | {} | Textures | files=1 | size=7 B | delete-sources=yes",
            shown("dry-run-plan0 - Textures.bsa"),
            root.display()
        ),
        "Planned Archive Creation: an estimate from the Mod Roots as they are now; an Apply \
         run plans after Archive extraction and Loose Asset optimization, so its Archives \
         can differ"
            .to_owned(),
    ] {
        assert!(
            details.contains(&expected),
            "{expected} missing from\n{joined}"
        );
    }
    let shared_plugin = format!("Planned Dummy Plugin: {}", shown("dry-run-plan.esp"));
    let second_plugin = format!("Planned Dummy Plugin: {}", shown("dry-run-plan0.esp"));
    assert_eq!(
        details.iter().filter(|row| **row == shared_plugin).count(),
        1,
        "shared Dummy Plugin must be listed once:\n{joined}"
    );
    assert_eq!(
        details.iter().filter(|row| **row == second_plugin).count(),
        1,
        "second Dummy Plugin must be listed once:\n{joined}"
    );

    assert!(!mod_root.join("dry-run-plan.esp").exists());
    assert!(!mod_root.join("dry-run-plan.bsa").exists());
    assert!(!mod_root.join("dry-run-plan - Textures.bsa").exists());
    assert!(!mod_root.join("dry-run-plan0 - Textures.bsa").exists());

    drop(app);
    pump();
}

/// Dry Run planned Archive extraction: a Loose Asset shadows one of the
/// Archive's two entries, so the Planned Extraction row reports `entries=2`,
/// `winners=1`, a formatted capacity estimate, and `delete-backups=no`, without
/// extracting anything.
fn dry_run_lists_planned_archive_extraction() {
    let (app_dir, mod_root) = sse_app("gui_run_dry_run_extraction", "dry-run-extraction");
    write_archive(
        &mod_root.join("content.bsa"),
        &[
            entry("textures/a.dds", b"archived"),
            entry("textures/b.dds", b"archived"),
        ],
    );
    std::fs::create_dir_all(mod_root.join("textures")).unwrap();
    std::fs::write(mod_root.join("textures/a.dds"), b"loose").unwrap();

    let (app, desktop) = open_with_service(&app_dir, inline_service(ScriptedToolset::default()));
    let ui = app.window();
    configure_window(ui, &mod_root, true, true, false, false);

    click(ui, "Run");
    pump();

    assert!(!ui.get_running() && !ui.get_cancelling());
    assert!(!ui.get_progress_indeterminate());
    assert_eq!(ui.get_status_text(), "Done");
    assert_eq!(ui.get_progress_text(), "Done");
    assert_eq!(
        last_message(&desktop),
        Some((
            MessageLevel::Info,
            "Optimization Run".to_owned(),
            "Done".to_owned(),
        ))
    );

    let details = detail_rows(ui);
    let joined = details.join("\n");
    let root = resolved_mod_root(&details);
    let prefix = format!(
        "Planned Extraction: {} | {} | entries=2 | winners=1 | capacity=",
        root.join("content.bsa").display(),
        root.display()
    );
    let suffix = " | delete-backups=no";
    let planned_row = details
        .iter()
        .find(|row| row.starts_with(&prefix) && row.ends_with(suffix))
        .unwrap_or_else(|| panic!("Planned Extraction row missing from\n{joined}"));
    let capacity = &planned_row[prefix.len()..planned_row.len() - suffix.len()];
    assert!(!capacity.is_empty(), "empty capacity in {planned_row}");

    assert!(mod_root.join("content.bsa").exists());
    assert!(!mod_root.join("textures/b.dds").exists());

    drop(app);
    pump();
}

/// Dry Run capacity shortages (#645): both extraction and Archive Finalization
/// creation capacity shortages appear as `Warning: ...` detail rows (not
/// failures) while the run still ends `Done` with its planned work listed.
fn dry_run_capacity_shortages_show_as_warning_rows() {
    // 1. Extraction capacity shortage.
    {
        let (app_dir, mod_root) = sse_app("gui_run_dry_run_extract_capacity", "extract-capacity");
        write_archive(
            &mod_root.join("content.bsa"),
            &[entry("textures/a.dds", b"archived")],
        );
        let toolset = ScriptedToolset {
            volume_probe: Arc::new(FakeVolumeProbe::default().with_capacity(|_| Some(0))),
            ..ScriptedToolset::default()
        };
        let (app, desktop) = open_with_service(&app_dir, inline_service(toolset));
        let ui = app.window();
        configure_window(ui, &mod_root, true, true, false, false);

        click(ui, "Run");
        pump();

        assert!(!ui.get_running());
        assert_eq!(ui.get_status_text(), "Done");
        assert_eq!(
            last_message(&desktop),
            Some((
                MessageLevel::Info,
                "Optimization Run".to_owned(),
                "Done".to_owned(),
            ))
        );
        let details = detail_rows(ui);
        let joined = details.join("\n");
        let root = resolved_mod_root(&details);
        let suffix = format!(" | {}", root.display());
        assert!(
            details
                .iter()
                .any(|row| row.starts_with("Warning: Capacity shortage:") && row.ends_with(&suffix)),
            "extraction capacity warning missing from\n{joined}"
        );
        assert!(
            details
                .iter()
                .any(|row| row.starts_with("Planned Extraction: ")),
            "Planned Extraction row missing from\n{joined}"
        );
        assert!(
            details.iter().all(|row| !row.starts_with("Failure: ")),
            "Dry Run shortage must not be a failure:\n{joined}"
        );
        drop(app);
        pump();
    }

    // 2. Archive Finalization creation capacity shortage.
    {
        let (app_dir, mod_root) = sse_app("gui_run_dry_run_create_capacity", "create-capacity");
        write_textures(&mod_root, 1);
        let toolset = ScriptedToolset {
            volume_probe: Arc::new(FakeVolumeProbe::default().with_capacity(|_| Some(0))),
            ..ScriptedToolset::default()
        };
        let (app, desktop) = open_with_service(&app_dir, inline_service(toolset));
        let ui = app.window();
        configure_window(ui, &mod_root, true, false, true, false);

        click(ui, "Run");
        pump();

        assert!(!ui.get_running());
        assert_eq!(ui.get_status_text(), "Done");
        assert_eq!(
            last_message(&desktop),
            Some((
                MessageLevel::Info,
                "Optimization Run".to_owned(),
                "Done".to_owned(),
            ))
        );
        let details = detail_rows(ui);
        let joined = details.join("\n");
        let root = resolved_mod_root(&details);
        let suffix = format!(" | {}", root.display());
        assert!(
            details
                .iter()
                .any(|row| row.starts_with("Warning: Capacity shortage:") && row.ends_with(&suffix)),
            "creation capacity warning missing from\n{joined}"
        );
        assert!(
            details
                .iter()
                .any(|row| row.starts_with("Planned Archive: ")),
            "Planned Archive row missing from\n{joined}"
        );
        assert!(
            details.iter().all(|row| !row.starts_with("Failure: ")),
            "Dry Run shortage must not be a failure:\n{joined}"
        );
        drop(app);
        pump();
    }
}

/// Streamed Run Failure deduplication: an unreadable Archive fails Discovering
/// Archives, and the `Failure: ...` row already streamed is not repeated when
/// the terminal result arrives.
fn streamed_run_failure_is_listed_once() {
    let (app_dir, mod_root) = sse_app("gui_run_streamed_failure", "streamed-failure");
    std::fs::write(mod_root.join("broken.bsa"), "not an archive").unwrap();

    let service = inline_service(real_archive_work(
        FakeArchiveReader::default(),
        FakeArchiveWriter::default(),
    ));
    let (app, desktop) = open_with_service(&app_dir, service);
    let ui = app.window();
    configure_window(ui, &mod_root, false, true, false, false);

    click(ui, "Run");
    pump();

    assert!(!ui.get_running() && !ui.get_cancelling());
    assert!(!ui.get_progress_indeterminate());
    assert_eq!(ui.get_status_text(), "Failed");
    assert_eq!(ui.get_progress_text(), "Failed");
    assert_eq!(
        last_message(&desktop),
        Some((
            MessageLevel::Error,
            "Optimization Run".to_owned(),
            "Failed".to_owned(),
        ))
    );

    let details = detail_rows(ui);
    let joined = details.join("\n");
    let root = resolved_mod_root(&details);
    assert!(
        details.contains(&"Final Phase: Discovering Archives".to_owned()),
        "{joined}"
    );
    let failures: Vec<&String> = details
        .iter()
        .filter(|row| row.starts_with("Failure: "))
        .collect();
    assert_eq!(
        failures.len(),
        1,
        "streamed Run Failure must appear once:\n{joined}"
    );
    assert!(
        failures[0].contains("Unrecognized Archive format.")
            && failures[0].ends_with(&format!(" | {}", root.join("broken.bsa").display())),
        "{}",
        failures[0]
    );

    drop(app);
    pump();
}
